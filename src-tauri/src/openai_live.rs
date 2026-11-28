use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue, Message};
use uuid::Uuid;

use crate::codec::{encode_wire_frame, pcm_le_bytes_to_samples, samples_to_pcm_le_bytes, AudioCodec};

const OPENAI_LIVE_WS_URL: &str = "wss://api.openai.com/v1/live/sessions";
const OPENAI_LIVE_MODEL: &str = "gpt-live-1.1";
const FRAME_SAMPLES_20MS: usize = 480; // 24 kHz * 20 ms
const FRAME_DURATION: Duration = Duration::from_millis(20);

/// Backend Responses model GPT Live delegates to. Its ONLY tool is `end_call`
/// (no web search / internet tools), which lets the voice agent hang up by itself.
const DELEGATION_MODEL: &str = "gpt-6-luna";
const END_CALL_TOOL: &str = "end_call";
/// Extra slack for the phone's playback / jitter buffer before hanging up.
const HANGUP_PLAYBACK_MARGIN: Duration = Duration::from_millis(1200);
/// How long the agent's voice must stay quiet before hanging up.
const HANGUP_QUIET_WINDOW: Duration = Duration::from_millis(1500);
/// Hard cap between the `end_call` tool call and the actual hangup.
const HANGUP_MAX_WAIT: Duration = Duration::from_secs(15);

const END_CALL_VOICE_INSTRUCTIONS: &str = "\n\nEnding the call: you can end (hang up) this call yourself by handing off an \"end the call\" request to your backend. When you believe everything in the call context has been covered and the user's answers or decisions are clear, briefly confirm what was decided and ask the user whether you can end the call (for example: \"I think that clears everything up. Can I hang up now?\"), in the user's language. Only if the user clearly agrees, say a short, warm goodbye FIRST, and only then hand off the request to end the call. If the user asks you to hang up, say goodbye and end the call. Never end the call without the user's explicit permission, and never while the user still has questions or is still talking. If the user wants to keep talking, keep going and only ask again once things are wrapped up; do not ask repeatedly.";

const END_CALL_BACKEND_INSTRUCTIONS: &str = "You are the backend of a phone-call voice agent. Your only capability is the end_call tool, which hangs up the current phone call. Call end_call only when the voice agent hands off a request to end or hang up the call because the user agreed to it or asked for it. For any other request, do not call any tool: reply in one short sentence that no tools are available for that and the voice agent should continue using only what it already knows. Never end the call on your own initiative.";

#[derive(Debug, Clone)]
pub struct LiveSessionParams {
    pub api_key: String,
    pub voice: String,
    pub instructions: String,
    pub opening_commentary: String,
    pub codec: AudioCodec,
    /// Lets the voice agent hang up by itself (after asking the user) via the `end_call` tool.
    pub allow_end_call: bool,
}

#[derive(Debug, Clone)]
pub enum LiveEvent {
    OutputAudioFrame { wire_bytes: Vec<u8> },
    SpeakingState { speaking: bool, level: f32 },
    TranscriptDelta { speaker: String, delta: String },
    /// The voice agent ended the call itself (sent after its goodbye finished playing).
    AgentHangup { reason: String },
    Error(String),
    Ended,
}

pub async fn run_live_session(
    params: LiveSessionParams,
    mut mic_pcm_rx: mpsc::Receiver<Vec<i16>>,
    mut stop_rx: watch::Receiver<bool>,
    event_tx: mpsc::Sender<LiveEvent>,
) {
    let mut res = run_live_session_inner(&params, &mut mic_pcm_rx, &mut stop_rx, &event_tx).await;
    if let Err(failure) = &res {
        if failure.before_start && params.allow_end_call && !*stop_rx.borrow() {
            // The session config with the delegation backend was rejected (e.g. the backend
            // model isn't available for this API key). Retry once without it so calls still work.
            eprintln!(
                "[clood] GPT Live rejected the end_call delegation config ({}); retrying without it",
                failure.message
            );
            let fallback = LiveSessionParams {
                allow_end_call: false,
                ..params.clone()
            };
            res = run_live_session_inner(&fallback, &mut mic_pcm_rx, &mut stop_rx, &event_tx).await;
        }
    }
    if let Err(failure) = res {
        let _ = event_tx.send(LiveEvent::Error(failure.message)).await;
    }
    let _ = event_tx
        .send(LiveEvent::SpeakingState {
            speaking: false,
            level: 0.0,
        })
        .await;
    let _ = event_tx.send(LiveEvent::Ended).await;
}

struct LiveFailure {
    message: String,
    /// The server rejected the session before `session.started`.
    before_start: bool,
}

impl From<String> for LiveFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            before_start: false,
        }
    }
}

struct PendingHangup {
    reason: String,
    requested_at: Instant,
}

async fn run_live_session_inner(
    params: &LiveSessionParams,
    mic_pcm_rx: &mut mpsc::Receiver<Vec<i16>>,
    stop_rx: &mut watch::Receiver<bool>,
    event_tx: &mpsc::Sender<LiveEvent>,
) -> Result<(), LiveFailure> {
    if params.api_key.trim().is_empty() {
        return Err("OpenAI API key is not configured".to_string().into());
    }

    let mut req = OPENAI_LIVE_WS_URL
        .into_client_request()
        .map_err(|e| format!("invalid OpenAI URL: {e}"))?;
    let auth = HeaderValue::from_str(&format!("Bearer {}", params.api_key.trim()))
        .map_err(|e| format!("invalid API key header: {e}"))?;
    req.headers_mut().insert("Authorization", auth);

    let (ws_stream, _) = tokio_tungstenite::connect_async(req)
        .await
        .map_err(|e| format!("OpenAI Live WebSocket connect failed: {e}"))?;

    let (mut ws_tx, mut ws_rx) = ws_stream.split();

    // Start GPT Live 1.1 session with NO internet tools / web search. The only
    // (optional) tool is `end_call`, exposed through a Responses delegation backend.
    let start_evt = build_session_start_event(params);

    ws_tx
        .send(Message::Text(start_evt.to_string().into()))
        .await
        .map_err(|e| format!("failed to send session.start: {e}"))?;

    let b64 = base64::engine::general_purpose::STANDARD;
    let mut session_started = false;
    let mut out_pcm_buf: Vec<i16> = Vec::with_capacity(FRAME_SAMPLES_20MS * 4);
    let mut speaking = false;
    let mut silence_deadline = Instant::now() + Duration::from_secs(3600);
    // Estimated instant when the phone finishes playing the audio sent so far.
    let mut playback_end = Instant::now();
    // Last instant the agent produced audible (non-silent) audio.
    let mut last_voice_at = Instant::now();
    let mut pending_hangup: Option<PendingHangup> = None;

    loop {
        let hangup_at = pending_hangup
            .as_ref()
            .map(|p| hangup_instant(p.requested_at, playback_end, last_voice_at));

        tokio::select! {
            biased;

            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    let _ = ws_tx.send(Message::Close(None)).await;
                    break;
                }
            }

            _ = tokio::time::sleep_until(hangup_at.unwrap_or_else(Instant::now)), if hangup_at.is_some() => {
                let reason = pending_hangup.take().map(|p| p.reason).unwrap_or_default();
                let close = json!({ "type": "session.close" });
                let _ = ws_tx.send(Message::Text(close.to_string().into())).await;
                let _ = ws_tx.send(Message::Close(None)).await;
                let _ = event_tx.send(LiveEvent::AgentHangup { reason }).await;
                break;
            }

            _ = tokio::time::sleep_until(silence_deadline), if speaking => {
                speaking = false;
                let _ = event_tx.try_send(LiveEvent::SpeakingState { speaking: false, level: 0.0 });
                silence_deadline = Instant::now() + Duration::from_secs(3600);
            }

            maybe_pcm = mic_pcm_rx.recv() => {
                let Some(samples) = maybe_pcm else {
                    break;
                };
                // Once the agent decided to hang up, stop feeding the mic so the
                // model doesn't start a new turn over its goodbye.
                if !session_started || samples.is_empty() || pending_hangup.is_some() {
                    continue;
                }
                let raw_bytes = samples_to_pcm_le_bytes(&samples);
                let encoded = b64.encode(&raw_bytes);
                let msg = json!({
                    "type": "session.input_audio.append",
                    "audio": encoded
                });
                if ws_tx.send(Message::Text(msg.to_string().into())).await.is_err() {
                    break;
                }
            }

            maybe_msg = ws_rx.next() => {
                let Some(frame) = maybe_msg else {
                    break;
                };
                let frame = frame.map_err(|e| LiveFailure::from(format!("OpenAI stream error: {e}")))?;
                match frame {
                    Message::Text(txt) => {
                        let Ok(val) = serde_json::from_str::<Value>(&txt) else {
                            continue;
                        };
                        let kind = val.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        match kind {
                            "session.started" => {
                                session_started = true;
                                if !params.opening_commentary.trim().is_empty() {
                                    let greet = build_opening_commentary_event(&params.opening_commentary);
                                    let _ = ws_tx.send(Message::Text(greet.to_string().into())).await;
                                }
                            }
                            "session.output_audio.delta"
                            | "response.output_audio.delta"
                            | "response.audio.delta" => {
                                if let Some(delta_b64) = val
                                    .get("delta")
                                    .or_else(|| val.get("audio"))
                                    .and_then(|d| d.as_str())
                                {
                                    if let Ok(raw) = b64.decode(delta_b64) {
                                        let samples = pcm_le_bytes_to_samples(&raw);
                                        out_pcm_buf.extend_from_slice(&samples);
                                        while out_pcm_buf.len() >= FRAME_SAMPLES_20MS {
                                            let chunk: Vec<i16> = out_pcm_buf.drain(..FRAME_SAMPLES_20MS).collect();
                                            let (wire_bytes, level) = encode_wire_frame(&chunk, params.codec);
                                            let active_now = level > 0.03;
                                            let now = Instant::now();
                                            playback_end = playback_end.max(now) + FRAME_DURATION;
                                            if active_now {
                                                speaking = true;
                                                last_voice_at = now;
                                                silence_deadline = now + Duration::from_millis(340);
                                            }
                                            let _ = event_tx.try_send(LiveEvent::SpeakingState {
                                                speaking: speaking || active_now,
                                                level,
                                            });
                                            if event_tx
                                                .send(LiveEvent::OutputAudioFrame { wire_bytes })
                                                .await
                                                .is_err()
                                            {
                                                return Ok(());
                                            }
                                        }
                                    }
                                }
                            }
                            "session.input_transcript.delta"
                            | "conversation.item.input_audio_transcription.delta" => {
                                if let Some(delta) = val.get("delta").and_then(|d| d.as_str()) {
                                    if !delta.is_empty() {
                                        let _ = event_tx.send(LiveEvent::TranscriptDelta {
                                            speaker: "user".to_string(),
                                            delta: delta.to_string(),
                                        }).await;
                                    }
                                }
                            }
                            "session.output_transcript.delta"
                            | "response.output_audio_transcript.delta"
                            | "response.audio_transcript.delta" => {
                                if let Some(delta) = val.get("delta").and_then(|d| d.as_str()) {
                                    if !delta.is_empty() {
                                        let _ = event_tx.send(LiveEvent::TranscriptDelta {
                                            speaker: "agent".to_string(),
                                            delta: delta.to_string(),
                                        }).await;
                                    }
                                }
                            }
                            "response.event" => {
                                let Some(call) = parse_delegated_function_call(&val) else {
                                    if let Some(err) = delegated_error_message(&val) {
                                        eprintln!("[clood] GPT Live delegation backend error: {err}");
                                    }
                                    continue;
                                };
                                if call.name == END_CALL_TOOL && params.allow_end_call {
                                    if pending_hangup.is_none() {
                                        pending_hangup = Some(PendingHangup {
                                            reason: call.reason,
                                            requested_at: Instant::now(),
                                        });
                                    }
                                } else {
                                    // Unknown tool: answer it so the backend can resume.
                                    let output = build_function_output_event(
                                        &call.call_id,
                                        &json!({ "ok": false, "error": "Unknown tool" }).to_string(),
                                    );
                                    let _ = ws_tx.send(Message::Text(output.to_string().into())).await;
                                    let resume = json!({
                                        "type": "response.create",
                                        "event_id": format!("evt_resume_{}", Uuid::new_v4().simple()),
                                    });
                                    let _ = ws_tx.send(Message::Text(resume.to_string().into())).await;
                                }
                            }
                            "error" | "session.error" => {
                                let msg = val
                                    .pointer("/error/message")
                                    .or_else(|| val.get("message"))
                                    .and_then(|m| m.as_str())
                                    .unwrap_or("OpenAI Live API returned an error")
                                    .to_string();
                                if session_started && is_delegation_error(&val) {
                                    // A failing end_call backend must never kill the call itself.
                                    eprintln!("[clood] GPT Live delegation error (ignored): {msg}");
                                    continue;
                                }
                                return Err(LiveFailure {
                                    message: msg,
                                    before_start: !session_started,
                                });
                            }
                            _ => {}
                        }
                    }
                    Message::Ping(payload) => {
                        let _ = ws_tx.send(Message::Pong(payload)).await;
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

/// When to actually hang up after `end_call`: once the goodbye has finished playing on
/// the phone and the agent has been quiet for a moment, but never later than the hard cap.
fn hangup_instant(requested_at: Instant, playback_end: Instant, last_voice_at: Instant) -> Instant {
    let settled = (playback_end + HANGUP_PLAYBACK_MARGIN)
        .max(last_voice_at + HANGUP_QUIET_WINDOW)
        .max(requested_at + HANGUP_PLAYBACK_MARGIN);
    settled.min(requested_at + HANGUP_MAX_WAIT)
}

fn build_session_start_event(params: &LiveSessionParams) -> Value {
    let mut instructions = params.instructions.clone();
    if params.allow_end_call {
        instructions.push_str(END_CALL_VOICE_INSTRUCTIONS);
    }
    let mut session = json!({
        "model": OPENAI_LIVE_MODEL,
        "instructions": instructions,
        "audio": {
            "format": {
                "type": "audio/pcm",
                "rate": 24000
            },
            "output": {
                "voice": params.voice
            }
        }
    });
    if params.allow_end_call {
        session["delegation"] = build_end_call_delegation();
    }
    json!({
        "type": "session.start",
        "event_id": format!("evt_start_{}", Uuid::new_v4().simple()),
        "session": session
    })
}

fn build_end_call_delegation() -> Value {
    json!({
        "type": "responses",
        "responses": {
            "model": DELEGATION_MODEL,
            "instructions": END_CALL_BACKEND_INSTRUCTIONS,
            "reasoning": { "effort": "low" },
            "tools": [{
                "type": "function",
                "name": END_CALL_TOOL,
                "description": "Hang up the current phone call. Use only after the user explicitly agreed to end the call (or asked to), once the voice agent has said goodbye.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "reason": {
                            "type": "string",
                            "description": "Short reason for ending the call, e.g. 'all questions answered, user agreed to hang up'."
                        }
                    },
                    "required": ["reason"],
                    "additionalProperties": false
                }
            }],
            "tool_choice": "auto",
            "parallel_tool_calls": false
        }
    })
}

struct DelegatedFunctionCall {
    call_id: String,
    name: String,
    reason: String,
}

/// Extracts a completed function call from a `response.event` envelope
/// (`event.type == "response.output_item.done"` carrying a `function_call` item).
fn parse_delegated_function_call(envelope: &Value) -> Option<DelegatedFunctionCall> {
    let event = envelope.get("event")?;
    if event.get("type")?.as_str()? != "response.output_item.done" {
        return None;
    }
    let item = event.get("item")?;
    if item.get("type")?.as_str()? != "function_call" {
        return None;
    }
    let name = item.get("name")?.as_str()?.to_string();
    let call_id = item
        .get("call_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let reason = item
        .get("arguments")
        .and_then(|a| a.as_str())
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|args| args.get("reason").and_then(|r| r.as_str()).map(str::to_string))
        .unwrap_or_default();
    Some(DelegatedFunctionCall { call_id, name, reason })
}

fn delegated_error_message(envelope: &Value) -> Option<String> {
    let event = envelope.get("event")?;
    let kind = event.get("type")?.as_str()?;
    if kind != "error" && kind != "response.failed" {
        return None;
    }
    Some(
        event
            .pointer("/error/message")
            .or_else(|| event.pointer("/response/error/message"))
            .or_else(|| event.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or(kind)
            .to_string(),
    )
}

fn is_delegation_error(val: &Value) -> bool {
    if val.get("delegation_id").is_some_and(|d| !d.is_null()) {
        return true;
    }
    ["/error/code", "/error/param", "/error/message", "/error/type"]
        .iter()
        .filter_map(|p| val.pointer(p).and_then(|v| v.as_str()))
        .any(|s| {
            let s = s.to_ascii_lowercase();
            s.contains("delegat") || s.contains("function_call") || s.contains("tool_output")
        })
}

fn build_function_output_event(call_id: &str, output: &str) -> Value {
    json!({
        "type": "response.item.create",
        "event_id": format!("evt_fn_out_{}", Uuid::new_v4().simple()),
        "item": {
            "type": "function_call_output",
            "call_id": call_id,
            "output": output
        }
    })
}

fn build_opening_commentary_event(content: &str) -> Value {
    json!({
        "type": "session.commentary.append",
        "event_id": format!("evt_open_{}", Uuid::new_v4().simple()),
        "delegation_id": Value::Null,
        "content": content
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(allow_end_call: bool) -> LiveSessionParams {
        LiveSessionParams {
            api_key: "test".to_string(),
            voice: "marin".to_string(),
            instructions: "Be concise.".to_string(),
            opening_commentary: String::new(),
            codec: AudioCodec::Adpcm24k,
            allow_end_call,
        }
    }

    #[test]
    fn opening_commentary_includes_null_delegation_id() {
        let evt = build_opening_commentary_event("Greet the caller.");
        assert_eq!(evt["type"], "session.commentary.append");
        assert!(evt.as_object().unwrap().contains_key("delegation_id"));
        assert!(evt["delegation_id"].is_null());
        assert_eq!(evt["content"], "Greet the caller.");
        assert!(evt["event_id"].as_str().unwrap().starts_with("evt_open_"));
    }

    #[test]
    fn session_start_configures_pcm_24k_and_voice() {
        let evt = build_session_start_event(&params(false));
        assert_eq!(evt["type"], "session.start");
        assert_eq!(evt["session"]["model"], OPENAI_LIVE_MODEL);
        assert_eq!(evt["session"]["audio"]["format"]["type"], "audio/pcm");
        assert_eq!(evt["session"]["audio"]["format"]["rate"], 24000);
        assert_eq!(evt["session"]["audio"]["output"]["voice"], "marin");
        assert_eq!(evt["session"]["instructions"], "Be concise.");
        assert!(evt["session"].get("delegation").is_none());
    }

    #[test]
    fn session_start_exposes_only_end_call_tool_when_enabled() {
        let evt = build_session_start_event(&params(true));
        let delegation = &evt["session"]["delegation"];
        assert_eq!(delegation["type"], "responses");
        assert_eq!(delegation["responses"]["model"], DELEGATION_MODEL);
        let tools = delegation["responses"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["name"], END_CALL_TOOL);
        let instructions = evt["session"]["instructions"].as_str().unwrap();
        assert!(instructions.starts_with("Be concise."));
        assert!(instructions.contains("Can I hang up now?"));
    }

    #[test]
    fn parses_end_call_from_response_event_envelope() {
        let envelope = json!({
            "type": "response.event",
            "delegation_id": "item_delegation_456",
            "event": {
                "type": "response.output_item.done",
                "item": {
                    "type": "function_call",
                    "call_id": "call_123",
                    "name": "end_call",
                    "arguments": "{\"reason\":\"user agreed\"}"
                }
            }
        });
        let call = parse_delegated_function_call(&envelope).expect("function call");
        assert_eq!(call.name, "end_call");
        assert_eq!(call.call_id, "call_123");
        assert_eq!(call.reason, "user agreed");

        let other = json!({
            "type": "response.event",
            "event": { "type": "response.output_text.delta", "delta": "hi" }
        });
        assert!(parse_delegated_function_call(&other).is_none());
    }

    #[test]
    fn delegation_errors_are_recognized() {
        let err = json!({ "type": "error", "error": { "code": "delegation_failed", "message": "x" } });
        assert!(is_delegation_error(&err));
        let fatal = json!({ "type": "error", "error": { "code": "invalid_api_key", "message": "bad key" } });
        assert!(!is_delegation_error(&fatal));
    }

    #[tokio::test]
    async fn hangup_waits_for_playback_but_is_capped() {
        let t0 = Instant::now();
        // Goodbye still playing for 3 s: wait for it plus the margin.
        let at = hangup_instant(t0, t0 + Duration::from_secs(3), t0);
        assert_eq!(at, t0 + Duration::from_secs(3) + HANGUP_PLAYBACK_MARGIN);
        // Nothing playing: still leave a short margin.
        let at = hangup_instant(t0, t0, t0);
        assert_eq!(at, t0 + HANGUP_QUIET_WINDOW);
        // Never wait longer than the hard cap.
        let at = hangup_instant(t0, t0 + Duration::from_secs(60), t0);
        assert_eq!(at, t0 + HANGUP_MAX_WAIT);
    }
}
