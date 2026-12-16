#!/usr/bin/env python3
"""
Zero-dependency CLI client for Clood's local Agent HTTP API (default: http://127.0.0.1:19481).

Examples:
  python clood_call.py status

  # Interactive call (recommended): returns when the voice agent relays a request,
  # when the listen timeout elapses (timed_out), or when the call ends (call_ended).
  python clood_call.py call --interactive --context-file brief.txt --opening "Quick update on the deploy."
  python clood_call.py reply call_1234abcd --request-id req_1 --text "Checking now, give me a minute." --progress
  python clood_call.py reply call_1234abcd --request-id req_1 --text "Yes, the file is complete."
  python clood_call.py listen call_1234abcd --timeout 540
  (listen timeout defaults to 100 s, override with --timeout or the CLOOD_LISTEN_TIMEOUT env var)

  # Blocking call: returns the transcript once the call is over.
  python clood_call.py call --context "Summary..." --opening "Quick update on the deploy."
  python clood_call.py call --context-file brief.txt --no-wait
  python clood_call.py wait call_1234abcd
  python clood_call.py get call_1234abcd
  python clood_call.py history --limit 10
  python clood_call.py hangup call_1234abcd
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Any, Callable


DEFAULT_BASE_URL = os.environ.get("CLOOD_API_URL", "http://127.0.0.1:19481").rstrip("/")

# Server-side long-poll window per events request (server clamps to 1-55 s).
EVENTS_POLL_SEC = 25
# Consecutive connection failures tolerated while listening before giving up.
LISTEN_TRANSIENT_RETRIES = 5
# Escalated retry schedule: initial attempt -> wait 5 min -> retry #2 -> wait 15 min -> retry #3 -> pause work
RETRY_DELAYS_SEC = [5 * 60, 15 * 60]
# POST /messages retries while the call's message queue is momentarily full (503).
REPLY_BUSY_RETRIES = 3
# Server-side cap on a message read aloud to the user.
MAX_MESSAGE_CHARS = 700


def _default_listen_timeout() -> int:
    # 100 s returns before the common 2-minute shell-tool limit: a killed command loses its
    # output, a `timed_out` return does not.
    try:
        return max(1, int(os.environ.get("CLOOD_LISTEN_TIMEOUT", "")))
    except ValueError:
        return 100


DEFAULT_LISTEN_TIMEOUT = _default_listen_timeout()


class InputError(Exception):
    """Unreadable --context-file / --text-file / stdin input; reported as a JSON error."""


def request_json(
    method: str,
    path: str,
    body: dict[str, Any] | None = None,
    timeout: float = 30.0,
    base_url: str = DEFAULT_BASE_URL,
) -> tuple[int, dict[str, Any]]:
    url = f"{base_url}{path}"
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"

    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8")
            return resp.status, json.loads(raw) if raw else {}
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8", errors="replace")
        try:
            payload = json.loads(raw)
        except json.JSONDecodeError:
            payload = {"ok": False, "error": raw or str(exc)}
        return exc.code, payload
    except urllib.error.URLError as exc:
        return 0, {
            "ok": False,
            "error": f"Cannot reach Clood at {base_url}. Is the Clood desktop app running? ({exc.reason})",
        }
    except (OSError, http.client.HTTPException) as exc:
        # Read timeouts, resets and dropped connections after the request was sent.
        return 0, {"ok": False, "error": f"Connection to Clood at {base_url} failed: {exc!r}"}


def emit(payload: dict[str, Any], code: int) -> int:
    print(json.dumps(payload, ensure_ascii=False, indent=2))
    if code == 0 or code >= 400 or payload.get("ok") is False:
        return 1
    return 0


def decode_text(raw: bytes, source: str) -> str:
    """Decode by BOM (UTF-8-sig, UTF-16 LE/BE), else strict UTF-8 — PowerShell writes all of these."""
    if raw.startswith(b"\xef\xbb\xbf"):
        encoding = "utf-8-sig"
    elif raw.startswith((b"\xff\xfe", b"\xfe\xff")):
        encoding = "utf-16"
    else:
        encoding = "utf-8"
    try:
        return raw.decode(encoding).lstrip("﻿")
    except UnicodeDecodeError as exc:
        raise InputError(
            f"Cannot decode {source} as {encoding} ({exc.reason} at byte {exc.start}). "
            "Save it as UTF-8 (with or without BOM) or UTF-16."
        ) from None


def read_text_arg(text: str | None, text_file: str | None) -> str:
    if text_file:
        try:
            with open(text_file, "rb") as fh:
                raw = fh.read()
        except OSError as exc:
            raise InputError(f"Cannot read {text_file}: {exc.strerror or exc}") from None
        return decode_text(raw, text_file).strip()
    if text:
        return text.lstrip("﻿").strip()
    if sys.stdin is not None and not sys.stdin.isatty():
        return decode_text(sys.stdin.buffer.read(), "stdin").strip()
    return ""


# ---------------------------------------------------------------------------
# Interactive bridge helpers (events long-poll + "next" hints)
# ---------------------------------------------------------------------------


def cli_prefix(args: argparse.Namespace) -> str:
    script = sys.argv[0] or "clood_call.py"
    if " " in script:
        script = f'"{script}"'
    prefix = f"python {script}"
    if args.url != DEFAULT_BASE_URL:
        prefix += f" --url {args.url}"
    return prefix


def listen_timeout(args: argparse.Namespace) -> int:
    return args.timeout if args.timeout is not None else DEFAULT_LISTEN_TIMEOUT


def timeout_flag(args: argparse.Namespace) -> str:
    """Carry an explicit --timeout into suggested follow-up commands."""
    return f" --timeout {args.timeout}" if getattr(args, "timeout", None) is not None else ""


def listen_cmd(args: argparse.Namespace, call_id: str) -> str:
    return f"{cli_prefix(args)} listen {call_id}{timeout_flag(args)}"


def reply_cmd(args: argparse.Namespace, call_id: str, request_id: str) -> str:
    return (
        f'{cli_prefix(args)} reply {call_id} --request-id {request_id} --text "<short spoken answer>"'
        f"{timeout_flag(args)}"
    )


def with_hint(data: dict[str, Any], call_id: str, hint: str) -> dict[str, Any]:
    """Return `data` with call_id and the `next` hint placed near the top of the JSON."""
    out: dict[str, Any] = {}
    if "ok" in data:
        out["ok"] = data["ok"]
    out["call_id"] = data.get("call_id") or call_id
    if "reply_delivered" in data:
        out["reply_delivered"] = data["reply_delivered"]
    out["next"] = hint
    for key, value in data.items():
        if key not in out:
            out[key] = value
    return out


def invalidation(data: dict[str, Any]) -> str | None:
    value = data.get("invalidated") or (data.get("call") or {}).get("invalidated")
    if value:
        return str(value)
    if data.get("status") == "cancelled":
        return "cancel"  # older servers / ringing call hung up: treat as a cancel
    return None


def ended_hint(data: dict[str, Any]) -> str:
    status = data.get("status")
    pending = [r for r in data.get("requests") or [] if not r.get("answered")]
    inval = invalidation(data)
    if inval == "redial_10m":
        return (
            "The user ended the call with 'redial in 10 minutes'. Do not act on anything from this call and do "
            "not continue the pending task: wait 10 minutes, then place the call again with your (updated) brief."
        )
    if inval:
        return (
            f"The call was cancelled (status: {status}). Stop work: do not continue the task or call again; "
            "wait for the user's next written instruction."
        )
    if status in ("declined", "missed"):
        return (
            f"The user did not take the call (status: {status}). Follow the escalated retry policy "
            "(retry after 5 min, then 15 min, then pause work)."
        )
    if status == "failed":
        return f"The call failed ({data.get('error')}). Report the cause and fall back to text."
    todo = ""
    if pending:
        ids = ", ".join(str(r.get("request_id")) for r in pending)
        todo = f", handle the request(s) the user made that were never answered ({ids})"
    return f"The call has ended (status: {status}). Read transcript_text{todo}, then continue the task."


def _ids(requests: list[dict[str, Any]]) -> str:
    return ", ".join(str(r.get("request_id")) for r in requests)


def not_spoken_note(requests: list[dict[str, Any]]) -> str:
    """'Your answer to req_1 was NOT spoken (reason).' for requests whose accepted answer never reached the call."""
    parts = []
    for r in requests:
        reason = r.get("delivery_error")
        parts.append(f"{r.get('request_id')}" + (f" ({reason})" if reason else ""))
    return f"Your earlier answer to {'; '.join(parts)} was accepted but NOT spoken to the user."


def is_length_error(text: Any) -> bool:
    lowered = str(text or "").lower()
    return any(word in lowered for word in ("char", "long", "length", "too large"))


def listen_hint(
    args: argparse.Namespace,
    call_id: str,
    data: dict[str, Any],
    after: int | None = None,
    dropped_ids: set[str] | frozenset[str] = frozenset(),
) -> str:
    """One-line next step. dropped_ids: requests this command answered (a reopened one = answer not spoken)."""
    prefix = cli_prefix(args)
    if data.get("ok") is False:
        if data.get("interactive_supported") is False:
            return (
                "The running Clood desktop app is too old for interactive calls: update it. Until then place calls "
                f"without --interactive, and follow this one with `{prefix} wait {call_id}`."
            )
        if "not found" in str(data.get("error", "")).lower():
            return f"Unknown call_id; check it with `{prefix} history`."
        return (
            f"Listening failed ({data.get('error')}). Check `{prefix} status`, then run "
            f"`{listen_cmd(args, call_id)}` again; unanswered requests are re-delivered."
        )
    pending = [r for r in data.get("requests") or [] if not r.get("answered")]
    reopened = [r for r in pending if r.get("reopened") or r.get("request_id") in dropped_ids]
    if data.get("call_ended"):
        if reopened and not invalidation(data):
            return (
                f"{not_spoken_note(reopened)} The call is over, so don't resend; give the user that answer in "
                f"writing if it still matters. {ended_hint(data)}"
            )
        return ended_hint(data)
    if data.get("ending"):
        lead = f"{not_spoken_note(reopened)} " if reopened else ""
        todo = f", then handle {_ids(pending)} afterwards (in writing if it still matters)" if pending else ""
        return (
            f"{lead}The voice agent is hanging up, so replies would no longer be spoken: don't reply. "
            f"Run `{listen_cmd(args, call_id)}` to get the final transcript{todo}."
        )
    if pending:
        parts = []
        if reopened:
            shorten = any(is_length_error(r.get("delivery_error")) for r in reopened)
            how = f"`{reply_cmd(args, call_id, str(reopened[0].get('request_id')) if len(reopened) == 1 else '<id>')}`"
            parts.append(
                f"{not_spoken_note(reopened)} The work is already done: resend the same answer"
                + (" shortened to a few spoken sentences (max 700 characters)" if shorten else "")
                + f" with {how}."
            )
        fresh = [r for r in pending if r not in reopened]
        if fresh:
            if len(fresh) == 1:
                how = f"`{reply_cmd(args, call_id, str(fresh[0].get('request_id')))}`"
            else:
                how = (
                    f"`{reply_cmd(args, call_id, '<id>')}` once for each of {_ids(fresh)} "
                    "(a reply without --request-id would count as the answer to all of them)"
                )
            parts.append(
                "The user is on the line waiting: do what they asked, then answer with "
                f"{how}. If the work takes over a minute, first send a short interim note with the same reply "
                "command plus --progress."
            )
        parts.append("reply keeps listening afterwards.")
        return " ".join(parts)
    again = listen_cmd(args, call_id)
    if after is not None:
        again += f" --after {data.get('next_after', after)}"
    if data.get("requests"):
        return f"No unanswered requests in this batch; run `{again}` to keep listening."
    return f"No request yet and the call is still live (status: {data.get('status')}); run `{again}` again."


def poll_events(
    args: argparse.Namespace, call_id: str, timeout_sec: int, after: int | None
) -> tuple[int, dict[str, Any]]:
    params: dict[str, Any] = {"timeout_sec": timeout_sec}
    if after is not None:
        params["after"] = after
    qs = urllib.parse.urlencode(params)
    code, data = request_json(
        "GET",
        f"/api/v1/calls/{urllib.parse.quote(call_id)}/events?{qs}",
        timeout=float(timeout_sec + 20),
        base_url=args.url,
    )
    if code == 404 and "call not found" not in str(data.get("error", "")).lower():
        # A Clood build without the bridge has no /events route at all (bare 404, no JSON body).
        data = {
            "ok": False,
            "interactive_supported": False,
            "error": "This Clood desktop app version has no interactive bridge (the /events endpoint is missing).",
        }
    return code, data


def listen_loop(
    args: argparse.Namespace, call_id: str, overall_timeout: int, after: int | None = None
) -> tuple[int, dict[str, Any]]:
    """Long-poll events until requests arrive, the call ends, or overall_timeout elapses."""
    deadline = time.monotonic() + max(1, overall_timeout)
    last: tuple[int, dict[str, Any]] | None = None
    failures = 0
    while True:
        remaining = deadline - time.monotonic()
        poll_sec = int(max(1, min(EVENTS_POLL_SEC, remaining)))
        started = time.monotonic()
        code, data = poll_events(args, call_id, poll_sec, after)

        if code == 0 or code >= 500:
            failures += 1
            out_of_time = time.monotonic() >= deadline
            if failures > LISTEN_TRANSIENT_RETRIES or (out_of_time and last is None):
                return code, data
            if out_of_time and last is not None:
                last[1]["timed_out"] = True
                return last
            print(
                f"[clood] events poll failed ({data.get('error')}); retry {failures}/{LISTEN_TRANSIENT_RETRIES}...",
                file=sys.stderr,
                flush=True,
            )
            time.sleep(min(2 * failures, 10))
            continue
        if code >= 400 or data.get("ok") is False:
            return code, data

        failures = 0
        if data.get("call_ended"):
            return code, data
        # While the voice agent is hanging up, replies can't be spoken: wait for the final payload
        # instead of handing back requests that can no longer be answered on the call.
        if data.get("requests") and not data.get("ending"):
            return code, data
        last = (code, data)
        if deadline - time.monotonic() < 1:
            data["timed_out"] = True
            return code, data
        if time.monotonic() - started < 0.5:
            time.sleep(0.5)  # server answered instantly with nothing new; don't spin


# ---------------------------------------------------------------------------
# Commands
# ---------------------------------------------------------------------------


def cmd_status(args: argparse.Namespace) -> int:
    code, data = request_json("GET", "/api/v1/status", timeout=10.0, base_url=args.url)
    return emit(data, code)


def run_with_retries(
    args: argparse.Namespace, attempt_fn: Callable[[], tuple[int, dict[str, Any]]], retry: bool
) -> int:
    """Run attempt_fn once, or on the 5 min / 15 min escalated schedule while it ends declined/missed."""
    if not retry:
        code, data = attempt_fn()
        return emit(data, code)

    attempt = 1
    while True:
        code, data = attempt_fn()
        status = data.get("status")
        if status not in ("declined", "missed"):
            data["attempts"] = attempt
            return emit(data, code)

        if attempt > len(RETRY_DELAYS_SEC):
            data["attempts"] = attempt
            data["action"] = "pause_work"
            data["note"] = "Call was declined/missed 3 times (0m, +5m, +15m). Pause work and wait for the user."
            if "next" in data:
                data["next"] = data["note"]
            print(json.dumps(data, ensure_ascii=False, indent=2))
            return 2

        wait_sec = RETRY_DELAYS_SEC[attempt - 1]
        print(
            f"[clood] Attempt {attempt} {status}; retrying in {wait_sec // 60} minutes...",
            file=sys.stderr,
            flush=True,
        )
        time.sleep(wait_sec)
        attempt += 1


def cmd_call(args: argparse.Namespace) -> int:
    context = read_text_arg(args.context, args.context_file)

    payload: dict[str, Any] = {
        "context": context,
        "ring_timeout_sec": args.ring_timeout,
        "max_duration_sec": args.max_duration,
        "wait": not args.no_wait and not args.interactive,
    }
    if args.interactive:
        payload["interactive"] = True
    if args.opening:
        payload["opening_line"] = args.opening
    if args.system_prompt:
        payload["system_prompt"] = args.system_prompt
    if args.caller_name:
        payload["caller_name"] = args.caller_name
    if args.voice:
        payload["voice"] = args.voice
    if args.orb_color:
        payload["orb_color"] = args.orb_color

    if args.interactive:

        # Don't ring the phone for a call this app version could not let us follow.
        probe_code, probe = poll_events(args, "__probe__", 1, None)
        if probe.get("interactive_supported") is False:
            probe["next"] = (
                "No call was placed. Update the Clood desktop app to use --interactive; "
                "until then place the call without --interactive (it returns the transcript when the call ends)."
            )
            return emit(probe, probe_code)

        def interactive_attempt() -> tuple[int, dict[str, Any]]:
            code, data = request_json("POST", "/api/v1/calls", body=payload, timeout=20.0, base_url=args.url)
            call_id = data.get("call_id")
            if code == 0 or code >= 400 or data.get("ok") is False or not call_id:
                return code, data
            if args.no_wait:
                hint = f"Interactive call placed; run `{listen_cmd(args, call_id)}` to follow it."
                return code, with_hint(data, call_id, hint)
            lcode, events = listen_loop(args, call_id, listen_timeout(args))
            return lcode, with_hint(events, call_id, listen_hint(args, call_id, events))

        return run_with_retries(args, interactive_attempt, retry=args.retry_backoff and not args.no_wait)

    http_timeout = float(args.ring_timeout + args.max_duration + 60) if not args.no_wait else 20.0

    def blocking_attempt() -> tuple[int, dict[str, Any]]:
        return request_json("POST", "/api/v1/calls", body=payload, timeout=http_timeout, base_url=args.url)

    return run_with_retries(args, blocking_attempt, retry=args.retry_backoff and not args.no_wait)


def cmd_listen(args: argparse.Namespace) -> int:
    code, data = listen_loop(args, args.call_id, listen_timeout(args), args.after)
    return emit(with_hint(data, args.call_id, listen_hint(args, args.call_id, data, args.after)), code)


def cmd_reply(args: argparse.Namespace) -> int:
    call_id = args.call_id
    prefix = cli_prefix(args)
    text = read_text_arg(args.text, args.text_file)
    if not text:
        return emit(
            {
                "ok": False,
                "call_id": call_id,
                "reply_delivered": False,
                "error": "No message text (use --text, --text-file or stdin).",
            },
            400,
        )

    body: dict[str, Any] = {"text": text}
    if args.request_id:
        body["in_reply_to"] = args.request_id
    if args.progress:
        body["progress"] = True
    for attempt in range(REPLY_BUSY_RETRIES + 1):
        code, sent = request_json(
            "POST",
            f"/api/v1/calls/{urllib.parse.quote(call_id)}/messages",
            body=body,
            timeout=15.0,
            base_url=args.url,
        )
        if code != 503 or attempt == REPLY_BUSY_RETRIES:
            break
        print("[clood] message queue busy (503); retrying in 1 s...", file=sys.stderr, flush=True)
        time.sleep(1.0)

    def failed(payload: dict[str, Any], status_code: int, hint: str) -> int:
        payload["reply_delivered"] = False
        return emit(with_hint(payload, call_id, hint), status_code)

    if code == 409:
        # Call not active. Find out why, and if it already ended hand back the final payload
        # so the transcript isn't lost.
        ecode, state = poll_events(args, call_id, 1, None)
        if ecode == 200 and state.get("call_ended"):
            state["reply"] = sent
            hint = "Your message was NOT delivered because the call already ended. " + ended_hint(state)
            return failed(state, ecode, hint)
        if ecode == 200 and state.get("status") == "ringing":
            hint = f"Not delivered: the call is not live yet (still ringing); run `{listen_cmd(args, call_id)}` and reply once a request arrives."
            return failed(sent, code, hint)
        hint = (
            "Your message was NOT delivered: the call is ending (the voice agent is hanging up). "
            f"Run `{listen_cmd(args, call_id)}` to get the final transcript."
        )
        return failed(sent, code, hint)

    if code == 400:
        error = str(sent.get("error", ""))
        if "unknown request" in error.lower():
            hint = f"Reply rejected ({error}). Run `{listen_cmd(args, call_id)}` to see the pending request ids."
        elif len(text) > MAX_MESSAGE_CHARS or "char" in error.lower() or "long" in error.lower():
            hint = (
                f"Reply rejected ({error}). Your text is {len(text)} characters; it is read aloud, so shorten it "
                f"to a few spoken sentences (max {MAX_MESSAGE_CHARS} characters) and send it again."
            )
        else:
            hint = f"Reply rejected ({error}). Fix the reply and send it again."
        return failed(sent, code, hint)

    if code == 0 or code >= 400 or sent.get("ok") is False:
        busy = " (message queue still full after retries)" if code == 503 else ""
        hint = f"Reply failed{busy} ({sent.get('error')}). Check `{prefix} status`, then retry the reply."
        return failed(sent, code, hint)

    if args.progress:
        rid = args.request_id or "<id>"
        out = {"ok": True, "call_id": call_id, "reply_delivered": True, "reply": sent}
        hint = (
            "Progress note sent (queued for the voice agent); the request stays pending. Do the work now, then "
            f"send the real answer with `{reply_cmd(args, call_id, rid)}` (which keeps listening)."
        )
        return emit(with_hint(out, call_id, hint), code)

    if args.no_listen:
        out = {"ok": True, "call_id": call_id, "reply_delivered": True, "reply": sent}
        hint = f"Accepted by Clood. Keep listening (`{listen_cmd(args, call_id)}`) until call_ended."
        return emit(with_hint(out, call_id, hint), code)

    lcode, data = listen_loop(args, call_id, listen_timeout(args))
    # reply_delivered = accepted and not reported back as undelivered while we listened: an answered
    # request that comes back unanswered means the message was dropped before it was spoken.
    answered_ids = {str(i) for i in sent.get("answered") or []}
    dropped = any(
        str(r.get("request_id")) in answered_ids and not r.get("answered") for r in data.get("requests") or []
    )
    data["reply_delivered"] = not dropped
    data["reply"] = sent
    hint = listen_hint(args, call_id, data, dropped_ids=answered_ids)
    return emit(with_hint(data, call_id, hint), lcode)


def cmd_wait(args: argparse.Namespace) -> int:
    qs = urllib.parse.urlencode({"timeout_sec": args.timeout})
    code, data = request_json(
        "GET",
        f"/api/v1/calls/{urllib.parse.quote(args.call_id)}/wait?{qs}",
        timeout=float(args.timeout + 30),
        base_url=args.url,
    )
    return emit(data, code)


def cmd_get(args: argparse.Namespace) -> int:
    code, data = request_json(
        "GET",
        f"/api/v1/calls/{urllib.parse.quote(args.call_id)}",
        timeout=15.0,
        base_url=args.url,
    )
    return emit(data, code)


def cmd_history(args: argparse.Namespace) -> int:
    qs = urllib.parse.urlencode({"limit": args.limit})
    code, data = request_json("GET", f"/api/v1/calls?{qs}", timeout=15.0, base_url=args.url)
    return emit(data, code)


def cmd_hangup(args: argparse.Namespace) -> int:
    code, data = request_json(
        "POST",
        f"/api/v1/calls/{urllib.parse.quote(args.call_id)}/hangup",
        body={},
        timeout=15.0,
        base_url=args.url,
    )
    return emit(data, code)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Clood local Agent API CLI")
    parser.add_argument("--url", default=DEFAULT_BASE_URL, help="Clood API base URL")
    sub = parser.add_subparsers(dest="command", required=True)

    p_status = sub.add_parser("status", help="Check Clood & Tailscale phone readiness")
    p_status.set_defaults(func=cmd_status)

    p_call = sub.add_parser("call", help="Place a call to the paired phone")
    p_call.add_argument("--context", help="Summarized context passed to the voice agent")
    p_call.add_argument("--context-file", help="Path to text file (UTF-8, UTF-8 BOM or UTF-16) with call context")
    p_call.add_argument("--opening", help="Optional first sentence / topic for the voice agent")
    p_call.add_argument("--system-prompt", help="Optional extra behavioral instructions")
    p_call.add_argument("--caller-name", help="Optional caller display name on phone screen")
    p_call.add_argument("--voice", help="Optional GPT Live 1.1 voice override (e.g. marin, ash)")
    p_call.add_argument("--orb-color", help="Optional hex orb color override (e.g. #38e8d6)")
    p_call.add_argument("--ring-timeout", type=int, default=45, help="Ring timeout in seconds")
    p_call.add_argument("--max-duration", type=int, default=900, help="Max call duration in seconds")
    p_call.add_argument("--no-wait", action="store_true", help="Return immediately without waiting for transcript")
    p_call.add_argument(
        "--interactive",
        action="store_true",
        help="Stay reachable during the call: listen for requests from the voice agent (answer them with `reply`)",
    )
    p_call.add_argument(
        "--timeout",
        type=int,
        help=f"With --interactive: max seconds to listen before returning timed_out, then run `listen` "
        f"(default {DEFAULT_LISTEN_TIMEOUT}; env CLOOD_LISTEN_TIMEOUT)",
    )
    p_call.add_argument(
        "--retry-backoff",
        action="store_true",
        help="On declined/missed: retry after 5m, then 15m, then exit 2 with action=pause_work",
    )
    p_call.set_defaults(func=cmd_call)

    p_listen = sub.add_parser(
        "listen", help="Block until the voice agent sends a request, the call ends, or --timeout elapses"
    )
    p_listen.add_argument("call_id", help="Call identifier")
    p_listen.add_argument(
        "--timeout",
        type=int,
        help=f"Max seconds to listen before returning timed_out (default {DEFAULT_LISTEN_TIMEOUT}; env CLOOD_LISTEN_TIMEOUT)",
    )
    p_listen.add_argument("--after", type=int, help="Return requests with seq > N (answered or not) instead of unanswered ones")
    p_listen.set_defaults(func=cmd_listen)

    p_reply = sub.add_parser("reply", help="Send a message into the live call, then keep listening")
    p_reply.add_argument("call_id", help="Call identifier")
    p_reply.add_argument("--text", help="Message for the voice agent to tell the user")
    p_reply.add_argument("--text-file", help="Path to text file (UTF-8, UTF-8 BOM or UTF-16) with the message")
    p_reply.add_argument(
        "--request-id",
        help="Request being answered (marks only it answered); omitted = answers all pending requests already delivered to you",
    )
    p_reply.add_argument(
        "--progress",
        action="store_true",
        help="Interim note ('still working on it'): answers nothing, request stays pending; returns without listening",
    )
    p_reply.add_argument("--no-listen", action="store_true", help="Return right after delivery instead of listening")
    p_reply.add_argument(
        "--timeout",
        type=int,
        help=f"Max seconds to listen after the reply (default {DEFAULT_LISTEN_TIMEOUT}; env CLOOD_LISTEN_TIMEOUT)",
    )
    p_reply.set_defaults(func=cmd_reply)

    p_wait = sub.add_parser("wait", help="Wait for an in-progress call to finish and return transcript")
    p_wait.add_argument("call_id", help="Call identifier returned by `call --no-wait`")
    p_wait.add_argument("--timeout", type=int, default=1800, help="Wait timeout in seconds")
    p_wait.set_defaults(func=cmd_wait)

    p_get = sub.add_parser("get", help="Fetch a call record and saved transcript")
    p_get.add_argument("call_id", help="Call identifier")
    p_get.set_defaults(func=cmd_get)

    p_hist = sub.add_parser("history", help="List recent calls and transcripts")
    p_hist.add_argument("--limit", type=int, default=10, help="Max number of records")
    p_hist.set_defaults(func=cmd_history)

    p_hang = sub.add_parser("hangup", help="End an active call")
    p_hang.add_argument("call_id", help="Call identifier")
    p_hang.set_defaults(func=cmd_hangup)

    return parser


def main() -> int:
    # Agent harnesses pipe UTF-8 both ways; Windows would otherwise use the ANSI code page
    # and garble accented transcripts and piped context/reply text.
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8")
        except (AttributeError, ValueError):
            pass
    parser = build_parser()
    args = parser.parse_args()
    try:
        return args.func(args)
    except InputError as exc:
        payload: dict[str, Any] = {"ok": False, "error": str(exc)}
        if getattr(args, "call_id", None):
            payload["call_id"] = args.call_id
        return emit(payload, 400)


if __name__ == "__main__":
    raise SystemExit(main())
