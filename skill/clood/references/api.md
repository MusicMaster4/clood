# Clood Local Agent REST API Reference

Base URL: `http://127.0.0.1:19481` (loopback-only; port configurable in Clood desktop settings).

---

## `GET /api/v1/health`

Lightweight liveness probe.

```json
{
  "ok": true,
  "app": "clood",
  "version": "1.0.0",
  "model": "gpt-live-1.1"
}
```

---

## `GET /api/v1/status`

Checks Tailscale availability, phone WebSocket connection, OpenAI API key configuration, and whether a call is currently active.

```json
{
  "ok": true,
  "ready_to_call": true,
  "model": "gpt-live-1.1",
  "agent_name": "Clood",
  "voice": "marin",
  "orb_color": "#7c8cff",
  "tailscale": {
    "available": true,
    "ipv4": "100.113.41.57",
    "dns_name": "desktop.tail1234.ts.net",
    "tailnet_name": "tail1234.ts.net",
    "error": null
  },
  "phone_connected": true,
  "phone_device_name": "SM-S911B",
  "openai_configured": true,
  "active_call": null
}
```

---

## `POST /api/v1/calls`

Starts a voice call to the paired Android device.

### Request Body

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `context` | `string` | `""` | Distilled summary of conversation, code changes, and questions for the voice agent. |
| `opening_line` | `string?` | `null` | Optional first greeting / topic the voice agent opens with right after pickup. At most 600 characters (`400` otherwise); put anything longer in `context`. |
| `system_prompt` | `string?` | `null` | Optional extra behavioral rules appended to Clood's base system prompt. |
| `caller_name` | `string?` | config | Optional display name shown on the phone's incoming call screen. |
| `voice` | `string?` | config | Optional `gpt-live-1.1` voice override (e.g., `marin`, `cedar`, `alloy`, `ash`, `coral`, `vesper`). |
| `orb_color` | `string?` | config | Optional hex color override for the glowing sphere on this call (e.g., `#38e8d6`). |
| `ring_timeout_sec` | `number` | `45` | Seconds to ring before marking the call `missed` (10–180). |
| `max_duration_sec` | `number` | `900` | Maximum call duration in seconds (30–3600). |
| `allow_agent_hangup` | `boolean` | `true` | Lets the voice agent end the call itself: once it believes everything is clarified it asks the user whether it can hang up, says goodbye, and ends the call (`ended_by: "agent"`). |
| `interactive` | `boolean` | `false` | The calling agent stays reachable during the call: the voice agent gets a tool to send requests to it (delivered via `/events` below), and replies posted to `/messages` are spoken to the user. When `false`, the voice agent tells the user it cannot reach the calling agent mid-call and that requests will be handled after the call from the transcript. Interactive calls return immediately (`wait` defaults to `false`); follow them via `/events`. |
| `wait` | `boolean` | `true` (`false` if `interactive`) | If `true`, holds the HTTP response until the call ends and returns the full transcript. If `false`, returns `202 Accepted` immediately with `call_id`. |

### Response (`wait: true`)

```json
{
  "ok": true,
  "call_id": "call_8f3e92ab4c1d4c9ba201f3149d5b1023",
  "status": "completed",
  "duration_sec": 48,
  "transcript": [
    { "speaker": "agent", "text": "Hey, I finished the auth refactor...", "timestamp_ms": 1763918100120 },
    { "speaker": "user", "text": "Go ahead and run the migration now, skip SameSite for now.", "timestamp_ms": 1763918114500 }
  ],
  "transcript_text": "Clood: Hey, I finished the auth refactor...\nUser: Go ahead and run the migration now, skip SameSite for now.",
  "error": null,
  "ended_by": "agent"
}
```

`ended_by` is `"agent"` when the voice agent hung up by itself (after asking the user), `"user"` when the user hung up on the phone, and absent / `null` otherwise (timeouts, API hangups, failures).

`invalidated` (on call records and the wait/events responses) is `"redial_10m"` or `"cancel"` when the user ended the call with the phone's "redial in 10 minutes" or "cancel" action, and absent / `null` otherwise. In those cases the transcript is replaced by a directive addressed to the calling agent and `agent_messages` / `requests` are empty:
- `"redial_10m"` → status `completed`; do **not** continue the pending task — wait 10 minutes and call again.
- `"cancel"` → status `cancelled`; stop work and wait for the user's next written instruction.

`cancelled` without `invalidated` means a still-ringing call was hung up via `/hangup` or the PC UI; hanging up an answered call that way gives `completed`.

`warnings` (on call records and the wait/events responses; omitted when empty) is a list of plain-text notes about things that degraded the call without failing it — for example the voice agent's tools were rejected by OpenAI (it could not hang up or reach the calling agent, and told the user so), or OpenAI ended the session on its own. Read them before trusting that a request was relayed or that the call ended normally.

### Response (`wait: false`) — HTTP `202 Accepted`

```json
{
  "ok": true,
  "call_id": "call_8f3e92ab4c1d4c9ba201f3149d5b1023",
  "status": "ringing"
}
```

---

## `GET /api/v1/calls/{id}/wait?timeout_sec=1800`

Blocks until the specified call reaches a terminal state (`completed`, `declined`, `missed`, `failed`, `cancelled`) and returns the full saved transcript payload. Safe to call even if the call already ended.

---

## `GET /api/v1/calls/{id}/events?timeout_sec=25&after=<seq>`

Long-poll for requests from the voice agent during an interactive call.

| Query | Default | Description |
| --- | --- | --- |
| `timeout_sec` | `25` | How long to hold the request when there is nothing to deliver (clamped 1–55). |
| `after` | — | If set, return every request with `seq > after`, answered or not. If omitted, return every request **not answered yet** — so re-polling is idempotent: a request keeps being returned until it is answered. Reopened requests (see below) come back only through polls **without** `after`: a poll with `after=N` does not re-deliver a reopened request with `seq <= N`. |

Returns immediately when there are requests to deliver or the call is in a terminal state; otherwise returns after `timeout_sec` with `timed_out: true` and an empty `requests` list.

While the call is live (`status` is `ringing` or `active`):

```json
{
  "ok": true,
  "call_id": "call_8f3e92ab4c1d4c9ba201f3149d5b1023",
  "status": "active",
  "call_ended": false,
  "ending": false,
  "timed_out": false,
  "requests": [
    { "request_id": "req_1", "seq": 1, "text": "The user asks: is the recording in the new folder complete?", "timestamp_ms": 1763918100120, "answered": false, "reopened": false, "delivery_error": null }
  ],
  "next_after": 1,
  "transcript_text": "Clood: Hey, I finished the recording export...\nUser: Can you check the new folder has the whole thing?"
}
```

`transcript_text` is the conversation so far. `ending: true` means the voice agent has started hanging up: `/messages` would return `409`, so don't reply — poll again for the final payload. On each request (live and terminal), `reopened: true` means an answer to it was accepted earlier but never reached the call, and `delivery_error` (string, or `null` / absent) says why; the work is usually already done, so resend the answer (shortened if the reason is length) or, once the call is over, give it in writing. Once the call reached a terminal state, `call_ended` is `true`, `status` is one of `completed | declined | missed | failed | cancelled`, `requests` lists any requests that were never answered (so they can be handled after the call), and the payload adds the same fields as the wait endpoint: `duration_sec`, `transcript`, `transcript_text`, `error`, `ended_by`, `invalidated`, `call` (the finalized `CallRecord`).

`400` for a malformed query; `404 { "ok": false, "error": "Call not found" }` for an unknown id.

---

## `POST /api/v1/calls/{id}/messages`

Sends text into a live call; the voice agent relays it to the user. Works on any active call — on a non-interactive call it is simply spoken as a message from the calling agent.

```json
{ "text": "Yes, the recording is complete: 42 minutes, no gaps.", "in_reply_to": "req_1" }
```

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `text` | `string` | — | What the voice agent should tell the user. Required, non-empty, at most 700 characters (it is read aloud and must fit the voice model's limit). |
| `in_reply_to` | `string?` | `null` | Request this message answers; it is marked answered. Replying to an already-answered request is fine (`answered: []`). |
| `progress` | `boolean` | `false` | Interim note ("still working on it"): spoken to the user, but marks **no** request answered, so the request keeps being returned by `/events` (without `after`). `in_reply_to` may still be passed to say which request the note is about. |

A non-progress message **without** `in_reply_to` counts as the answer to **every** unanswered request that has already been **delivered** to the calling agent (returned by at least one `/events` poll); requests that arrived after your last poll stay pending. If none are pending, it is simply an unsolicited update. To answer one specific request, always pass `in_reply_to`.

```json
{ "ok": true, "message_id": "msg_1", "answered": ["req_1"] }
```

Answered requests are no longer returned by `/events` (without `after`). A `200` means the message was accepted, not yet that it reached the voice agent: if it turns out it could not be delivered (the call started hanging up or ended first, or OpenAI rejected it), its `agent_messages` entry gets `delivery: "failed"` and the requests it answered become unanswered again (`reopened: true`, with `delivery_error`) — so they come back through `/events` without `after`, live or in the final `requests` list. Edge case: if the call ends in the instant between injecting a message and its acknowledgement, the message is marked `failed` even though the user may have heard it — so a "failed" final answer at the very end of a call may in fact have been spoken.

Errors:

| Status | When |
| --- | --- |
| `400` | Empty `text`, `text` longer than 700 characters, unknown `in_reply_to` (`{ "ok": false, "error": "Unknown request id: req_9" }`), or a malformed body. |
| `404` | Call not found. |
| `409` | `{ "ok": false, "error": "Call is not active (status: …)" }` — the call is still `ringing`, already ended, or `ending` (the voice agent has started hanging up, so the message would not be spoken). |
| `503` | The call's message queue is momentarily full; retry shortly. |

---

## `GET /api/v1/calls/{id}`

Returns the current or saved `CallRecord` including its transcript.

Records (live and finalized) include `agent_messages`, the chronological log of requests and messages exchanged with the calling agent:

```json
"agent_messages": [
  { "direction": "to_agent", "id": "req_1", "text": "The user asks: is the recording in the new folder complete?", "timestamp_ms": 1763918100120, "in_reply_to": null, "answered": true, "progress": false },
  { "direction": "to_call", "id": "msg_1", "text": "Checking now, about a minute.", "timestamp_ms": 1763918104300, "in_reply_to": "req_1", "answered": false, "progress": true, "delivery": "delivered" },
  { "direction": "to_call", "id": "msg_2", "text": "Yes, the recording is complete: 42 minutes, no gaps.", "timestamp_ms": 1763918161870, "in_reply_to": "req_1", "answered": false, "progress": false, "delivery": "delivered" }
]
```

`direction` is `to_agent` for requests from the voice agent and `to_call` for messages sent into the call; `answered` is only meaningful for `to_agent` entries and `progress` only for `to_call` entries (`to_agent` entries always serialize `"progress": false`); `delivery` / `delivery_error` only exist on `to_call` entries. `delivery` is `pending` (queued), `delivered` (the voice model received it) or `failed` (never reached the call; `delivery_error` says why).

---

## `GET /api/v1/calls?limit=20`

Lists recent calls (newest first), including full saved transcripts.

---

## `POST /api/v1/calls/{id}/hangup`

Ends an active or ringing call programmatically and returns the finalized `CallRecord`.

---

## PowerShell One-Liner Example

```powershell
$body = @{
  context = "Summary of changes: updated billing webhook. Question: deploy to staging or prod?"
  opening_line = "Oi, terminei o webhook de cobrança. Quer subir pra staging ou direto pra produção?"
  wait = $true
} | ConvertTo-Json -Depth 4

$res = Invoke-RestMethod -Uri "http://127.0.0.1:19481/api/v1/calls" -Method Post -ContentType "application/json" -Body $body -TimeoutSec 1000
$res.transcript_text
```

## Interactive Call with curl

```bash
# Place the call without waiting
curl -s -X POST http://127.0.0.1:19481/api/v1/calls -H "Content-Type: application/json" \
  -d '{ "context": "...", "interactive": true, "wait": false }'

# Long-poll for requests (repeat until requests is non-empty or call_ended is true)
curl -s "http://127.0.0.1:19481/api/v1/calls/<call_id>/events?timeout_sec=25"

# Answer a request, then go back to polling
curl -s -X POST http://127.0.0.1:19481/api/v1/calls/<call_id>/messages -H "Content-Type: application/json" \
  -d '{ "text": "Yes, it is complete.", "in_reply_to": "req_1" }'
```

The bundled CLI wraps this loop: `clood_call.py call --interactive`, `listen <call_id>`, `reply <call_id> --request-id req_1 --text "..."`.
