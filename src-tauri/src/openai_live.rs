use base64::Engine;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt::{self, Display};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue, Message};
use uuid::Uuid;

use crate::codec::{encode_wire_frame, pcm_le_bytes_to_samples, samples_to_pcm_le_bytes, AudioCodec};
use crate::logger;

pub const OPENAI_LIVE_WS_URL: &str = "wss://api.openai.com/v1/live/sessions";
const OPENAI_LIVE_MODEL: &str = "gpt-live-1.1";
const FRAME_SAMPLES_20MS: usize = 480; // 24 kHz * 20 ms
/// A 20 ms frame above this level counts as the agent's voice (silence decodes to 0).
const VOICE_LEVEL_THRESHOLD: f32 = 0.03;

/// Backend Responses model GPT Live delegates to. Its only tools are `end_call` (lets the
/// voice agent hang up by itself) and, on interactive calls, `ask_agent`. No web tools.
const DELEGATION_MODEL: &str = "gpt-6-luna";
const END_CALL_TOOL: &str = "end_call";
const ASK_AGENT_TOOL: &str = "ask_agent";

// --- Hang-up timing (end_call tool) ----------------------------------------------------
//
// GPT Live streams `session.output_audio.delta` continuously in real time (100 ms of audio
// every 100 ms), digital silence included, for the whole session. So "audio is still
// arriving" says nothing about whether the agent is still talking: only audible frames
// (level > VOICE_LEVEL_THRESHOLD) count as the agent's voice.
//
// Audio frames and the final `call_ended` message travel to the phone in order over the
// same WebSocket, and the phone writes audio with blocking writes into a ~80 ms AudioTrack
// buffer, so when the phone tears the call down only that buffer tail is lost. Network
// latency therefore cannot cut off the goodbye; the margin only has to cover the device
// playback buffer (up to a few hundred ms on some devices).
/// Device playback-buffer margin added after the agent's voice went quiet.
const HANGUP_PLAYBACK_MARGIN: Duration = Duration::from_millis(400);
/// After `end_call`: how long the agent's voice must stay quiet before hanging up. Longer
/// than the pauses inside one utterance (≤ 0.7 s in the probe logs) and long enough to see
/// the voice model start an extra sentence right after the tool call (it began within
/// 0.0–0.4 s of `end_call` in the probes, e.g. "Alright, hanging up.").
const HANGUP_QUIET_WINDOW: Duration = Duration::from_millis(1200);
/// Hard cap between the `end_call` tool call and the actual hang-up, in case the agent
/// keeps talking. Any goodbye fits easily; it only bounds a runaway turn.
const HANGUP_MAX_WAIT: Duration = Duration::from_secs(12);

// --- Session lifecycle ----------------------------------------------------------------
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Wait before the single retry of a transient startup failure (the user is already on
/// the line): connect failure, socket closed or start timeout without a server error.
const CONNECT_RETRY_BACKOFF: Duration = Duration::from_millis(1500);
/// Max wait for `session.started`.
const START_TIMEOUT: Duration = Duration::from_secs(20);
/// After an `error` before `session.started`, how long to wait for the session to start
/// anyway (the error was non-fatal) or for the server to close the socket.
const START_ERROR_GRACE: Duration = Duration::from_secs(3);
/// Max wait for `session.closed` after sending `session.close` (≈0.8 s in the probes).
const CLOSE_WAIT: Duration = Duration::from_secs(3);

const END_CALL_VOICE_INSTRUCTIONS: &str = "\n\nEnding the call: you can end (hang up) this call yourself by handing off an \"end the call\" request to your backend. When you believe everything in the call context has been covered and the user's answers or decisions are clear, briefly confirm what was decided and ask the user whether you can end the call (for example: \"I think that clears everything up. Can I hang up now?\"), in the user's language. Only if the user clearly agrees, say a short, warm goodbye FIRST, and only then hand off the request to end the call. If the user asks you to hang up, say goodbye and end the call. Never end the call without the user's explicit permission, and never while the user still has questions or is still talking. If the user wants to keep talking, keep going and only ask again once things are wrapped up; do not ask repeatedly.";

const INTERACTIVE_VOICE_INSTRUCTIONS: &str = "\n\nReaching the calling agent: the calling agent is the AI agent working on the user's computer that asked for this call. During this call you can pass requests to it by handing them off to your backend. Hand off a request when the user asks for information you don't have (for example about their files, their project or the work in progress) or asks for something to be done on their computer, and include everything the agent needs to know. When you hand off a request, tell the user you are passing it on to the agent. Its answer can take from a few seconds to several minutes and will be delivered to you later as a message from the calling agent. Do not guess, assume or make up the result while waiting, and do not answer it from your own knowledge instead. Meanwhile you can keep talking with the user about other things. When a message from the calling agent arrives, relay it to the user naturally, in the user's language. If the user asks about a pending request, tell them the agent is still working on it.";

const NOT_INTERACTIVE_VOICE_INSTRUCTIONS: &str = "\n\nNo access to the calling agent during the call: the calling agent (the AI agent working on the user's computer that asked for this call) cannot be reached while this call is in progress, and you cannot look anything up or do anything on the user's computer yourself. Rely only on the call context and what the user says. If the user asks for information you don't have or for something to be done, do not promise to check and get back to them during this call, and do not make up an answer: tell them the calling agent will receive the full transcript after the call and will take care of it then.";

/// Backend instructions when `end_call` is the only tool (unchanged wording: it is the one
/// the end-call behaviour was measured with).
const END_CALL_BACKEND_INSTRUCTIONS: &str = "You are the backend of a phone-call voice agent. Your only capability is the end_call tool, which hangs up the current phone call. Call end_call only when the voice agent hands off a request to end or hang up the call because the user agreed to it or asked for it. For any other request, do not call any tool: reply in one short sentence that no tools are available for that and the voice agent should continue using only what it already knows. Never end the call on your own initiative.";

const ASK_AGENT_BACKEND_INSTRUCTIONS: &str = "You are the backend of a phone-call voice agent. Your ask_agent tool passes a request to the calling agent: the AI agent working on the user's computer that placed this call. When the voice agent hands off something the user wants to know or wants done, call ask_agent once with the complete request, written so that agent can act on it without having heard the call. When ask_agent returns that the request was sent, reply in one short sentence that the request was passed on and the answer will be delivered later; never answer the request yourself and never guess the result.";

const END_CALL_BACKEND_ADDENDUM: &str = " Your end_call tool hangs up the current phone call. Call end_call only when the voice agent hands off a request to end or hang up the call because the user agreed to it or asked for it. Never end the call on your own initiative.";

const OTHER_REQUESTS_BACKEND_ADDENDUM: &str = " For anything else, do not call any tool: reply in one short sentence that no tool is available for that and the voice agent should continue using only what it already knows.";

const ASK_AGENT_ACK_OUTPUT: &str = "{\"status\":\"sent\",\"note\":\"The request was passed to the calling agent, which is working on it. Its answer will be delivered to you later as a message; do not guess the result meanwhile.\"}";

const ASK_AGENT_ENDING_OUTPUT: &str = "{\"status\":\"error\",\"note\":\"The call is ending, so the request was not passed on. The calling agent will see it in the transcript after the call.\"}";

/// The OpenAI API key. Its `Debug` output is redacted and it has no `Display`, so it can't
/// end up in a log line by accident.
#[derive(Clone, Default)]
pub struct ApiKey(String);

impl ApiKey {
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    fn expose(&self) -> &str {
        self.0.trim()
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(<redacted>)")
    }
}

#[derive(Debug, Clone)]
pub struct LiveSessionParams {
    pub api_key: ApiKey,
    pub voice: String,
    pub instructions: String,
    pub opening_commentary: String,
    pub codec: AudioCodec,
    /// Lets the voice agent hang up by itself (after asking the user) via the `end_call` tool.
    pub allow_end_call: bool,
    /// Adds the `ask_agent` tool: the voice agent can send requests to the calling agent.
    pub interactive: bool,
    /// GPT Live WebSocket endpoint (overridable for tests).
    pub ws_url: String,
    /// Prefix for log lines (the call id).
    pub log_tag: String,
}

#[derive(Debug, Clone)]
pub enum LiveEvent {
    OutputAudioFrame { wire_bytes: Vec<u8> },
    SpeakingState { speaking: bool, level: f32 },
    TranscriptDelta { speaker: String, delta: String },
    /// The voice agent asked (through `ask_agent`) for something from the calling agent.
    AgentRequest { text: String },
    /// The voice agent handed off `end_call`; the call hangs up once its goodbye has played.
    HangupPending,
    /// The voice agent ended the call itself (sent once its goodbye finished playing).
    AgentHangup { reason: String },
    /// GPT Live acknowledged that an injected message reached the model's context.
    MessageDelivered { id: String },
    /// An injected message was dropped or rejected; it was not delivered.
    MessageNotDelivered { id: String, reason: String },
    /// Something the calling agent should know about (degraded tools, session ended by OpenAI).
    Warning(String),
    Error(String),
    Ended,
}

/// Commands from the app into a running live session.
#[derive(Debug, Clone)]
pub enum LiveCommand {
    /// Speakable context injected with `session.commentary.append` (null `delegation_id`).
    /// `id` identifies the message in delivery reports (`MessageDelivered` / `MessageNotDelivered`).
    Commentary { id: String, content: String },
}

pub async fn run_live_session(
    params: LiveSessionParams,
    mut mic_pcm_rx: mpsc::Receiver<Vec<i16>>,
    mut cmd_rx: mpsc::Receiver<LiveCommand>,
    mut stop_rx: watch::Receiver<bool>,
    event_tx: mpsc::Sender<LiveEvent>,
) {
    let mut params = params;
    let mut transient_retried = false;
    let mut feature_retried = false;
    // Commands are only read once a session has started, so they survive these retries.
    let res = loop {
        let res = run_live_session_inner(&params, &mut mic_pcm_rx, &mut cmd_rx, &mut stop_rx, &event_tx).await;
        if let Err(failure) = &res {
            if failure.before_start && !*stop_rx.borrow() {
                if failure.transient && !transient_retried {
                    transient_retried = true;
                    logger::log(format!(
                        "[{}] {}; retrying once in {} ms",
                        params.log_tag,
                        failure.message,
                        CONNECT_RETRY_BACKOFF.as_millis()
                    ));
                    tokio::select! {
                        _ = tokio::time::sleep(CONNECT_RETRY_BACKOFF) => {}
                        _ = wait_for_stop(&mut stop_rx) => {}
                    }
                    if *stop_rx.borrow() {
                        break Ok(());
                    }
                    continue;
                }
                if !feature_retried {
                    if let Some(next) = start_fallback(&params, failure) {
                        logger::log(format!(
                            "[{}] session.start rejected because of the tools config ({}); retrying once without tools",
                            params.log_tag, failure.message
                        ));
                        params = next;
                        feature_retried = true;
                        continue;
                    }
                }
            }
        }
        break res;
    };
    if let Err(failure) = res {
        logger::log(format!("[{}] live session failed: {}", params.log_tag, failure.message));
        let _ = event_tx.send(LiveEvent::Error(failure.message)).await;
    }
    // Messages that never reached a running session.
    while let Ok(LiveCommand::Commentary { id, .. }) = cmd_rx.try_recv() {
        let _ = event_tx
            .send(LiveEvent::MessageNotDelivered {
                id,
                reason: "the call ended before the message could be delivered".to_string(),
            })
            .await;
    }
    let _ = event_tx
        .send(LiveEvent::SpeakingState {
            speaking: false,
            level: 0.0,
        })
        .await;
    let _ = event_tx.send(LiveEvent::Ended).await;
}

#[derive(Debug)]
struct LiveFailure {
    message: String,
    /// The session never reached `session.started`.
    before_start: bool,
    /// No server error explains it (connect failure, socket closed or start timeout before
    /// `session.started`): worth one retry.
    transient: bool,
    /// The `error` object the server sent before failing, if any.
    server_error: Option<Value>,
}

impl From<String> for LiveFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            before_start: false,
            transient: false,
            server_error: None,
        }
    }
}

impl LiveFailure {
    fn connect(message: String) -> Self {
        Self {
            message,
            before_start: true,
            transient: true,
            server_error: None,
        }
    }
}

/// If the session was rejected before starting *because of* the delegation config
/// (synchronous schema errors; model/permission problems arrive asynchronously after
/// `session.started` instead), returns params without tools. Any other startup error is not
/// retried, so an unrelated failure can never silently strip the tools.
fn start_fallback(params: &LiveSessionParams, failure: &LiveFailure) -> Option<LiveSessionParams> {
    let err = failure.server_error.as_ref()?;
    let field = |name: &str| err.get(name).and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let param = field("param");
    let message = field("message");
    if (params.allow_end_call || params.interactive)
        && (param.starts_with("session.delegation") || message.contains("delegation"))
    {
        return Some(LiveSessionParams {
            allow_end_call: false,
            interactive: false,
            ..params.clone()
        });
    }
    None
}

enum Flow {
    Continue,
    Stop(Result<(), LiveFailure>),
}

async fn run_live_session_inner(
    params: &LiveSessionParams,
    mic_pcm_rx: &mut mpsc::Receiver<Vec<i16>>,
    cmd_rx: &mut mpsc::Receiver<LiveCommand>,
    stop_rx: &mut watch::Receiver<bool>,
    event_tx: &mpsc::Sender<LiveEvent>,
) -> Result<(), LiveFailure> {
    let tag = params.log_tag.as_str();
    if params.api_key.expose().is_empty() {
        return Err("OpenAI API key is not configured".to_string().into());
    }

    let mut req = params
        .ws_url
        .as_str()
        .into_client_request()
        .map_err(|e| format!("invalid OpenAI URL: {e}"))?;
    let auth = HeaderValue::from_str(&format!("Bearer {}", params.api_key.expose()))
        .map_err(|_| "invalid API key header (unexpected characters in the key)".to_string())?;
    req.headers_mut().insert("Authorization", auth);

    logger::log(format!(
        "[{tag}] connecting to GPT Live (end_call={}, interactive={})",
        params.allow_end_call,
        params.interactive
    ));
    let connect = tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(req));
    let ws_stream = tokio::select! {
        res = connect => match res {
            Ok(Ok((stream, _))) => stream,
            Ok(Err(e)) => return Err(LiveFailure::connect(format!("OpenAI Live WebSocket connect failed: {e}"))),
            Err(_) => return Err(LiveFailure::connect("OpenAI Live WebSocket connect timed out".to_string())),
        },
        _ = wait_for_stop(stop_rx) => {
            logger::log(format!("[{tag}] call ended while connecting to GPT Live"));
            return Ok(());
        }
    };

    let (mut ws_tx, mut ws_rx) = ws_stream.split();

    let start_evt = build_session_start_event(params);
    ws_tx
        .send(Message::Text(start_evt.to_string().into()))
        .await
        .map_err(|e| format!("failed to send session.start: {e}"))?;

    let mut state = SessionState::new(params, event_tx);
    let mut cmd_open = true;
    let b64 = base64::engine::general_purpose::STANDARD;

    loop {
        let hangup_due = state.hangup_due();
        let start_due = (!state.started).then_some(state.start_deadline);

        tokio::select! {
            biased;

            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    logger::log(format!("[{tag}] call ended by the app; closing the live session"));
                    close_gracefully(&mut ws_tx, &mut ws_rx, tag).await;
                    return Ok(());
                }
            }

            _ = tokio::time::sleep_until(hangup_due.as_ref().map_or_else(Instant::now, |d| d.0)), if hangup_due.is_some() => {
                let (_, reason) = hangup_due.expect("guarded by the select condition");
                let now = Instant::now();
                logger::log(format!(
                    "[{tag}] hang-up FIRED via end_call ({} ms after the agent's voice went quiet{})",
                    now.saturating_duration_since(state.last_voice_at).as_millis(),
                    state.firm.as_ref().map_or(String::new(), |f| format!(
                        ", {} ms after end_call",
                        now.saturating_duration_since(f.requested_at).as_millis()
                    )),
                ));
                let _ = event_tx.send(LiveEvent::AgentHangup { reason }).await;
                close_gracefully(&mut ws_tx, &mut ws_rx, tag).await;
                return Ok(());
            }

            _ = tokio::time::sleep_until(start_due.unwrap_or_else(Instant::now)), if start_due.is_some() => {
                let message = state
                    .start_error_message()
                    .unwrap_or_else(|| "Timed out waiting for GPT Live to start the session".to_string());
                logger::log(format!("[{tag}] session did not start: {message}"));
                let _ = ws_tx.send(Message::Close(None)).await;
                return Err(LiveFailure {
                    message,
                    before_start: true,
                    transient: state.start_error.is_none(),
                    server_error: state.start_error.clone(),
                });
            }

            _ = tokio::time::sleep_until(state.silence_deadline), if state.speaking => {
                state.speaking = false;
                let _ = event_tx.try_send(LiveEvent::SpeakingState { speaking: false, level: 0.0 });
                state.silence_deadline = Instant::now() + Duration::from_secs(3600);
            }

            // Not read before session.started: queued commands then survive a startup retry.
            maybe_cmd = cmd_rx.recv(), if cmd_open && state.started => {
                match maybe_cmd {
                    Some(cmd) => state.handle_command(cmd, &mut ws_tx).await,
                    None => cmd_open = false,
                }
            }

            maybe_pcm = mic_pcm_rx.recv() => {
                let Some(samples) = maybe_pcm else {
                    logger::log(format!("[{tag}] microphone stream closed; closing the live session"));
                    close_gracefully(&mut ws_tx, &mut ws_rx, tag).await;
                    return Ok(());
                };
                if !state.started || samples.is_empty() {
                    continue;
                }
                // Keep streaming input audio for the whole session (as the docs ask), but once
                // the agent requested the hang-up, send silence so the model doesn't start a
                // new turn over its goodbye.
                let raw_bytes = if state.firm.is_some() {
                    vec![0u8; samples.len() * 2]
                } else {
                    samples_to_pcm_le_bytes(&samples)
                };
                let msg = json!({
                    "type": "session.input_audio.append",
                    "audio": b64.encode(&raw_bytes)
                });
                if ws_tx.send(Message::Text(msg.to_string().into())).await.is_err() {
                    logger::log(format!("[{tag}] failed to send microphone audio; connection lost"));
                    return Err("OpenAI Live connection lost while sending audio".to_string().into());
                }
            }

            maybe_msg = ws_rx.next() => {
                match maybe_msg {
                    None | Some(Ok(Message::Close(_))) => return state.on_socket_closed().await,
                    Some(Err(e)) => {
                        logger::log(format!("[{tag}] GPT Live stream error: {e}"));
                        return Err(LiveFailure {
                            message: format!("OpenAI stream error: {e}"),
                            before_start: !state.started,
                            transient: !state.started && state.start_error.is_none(),
                            server_error: state.start_error.clone(),
                        });
                    }
                    Some(Ok(Message::Text(txt))) => {
                        if let Flow::Stop(res) = state.on_server_text(&txt, &mut ws_tx).await {
                            return res;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = ws_tx.send(Message::Pong(payload)).await;
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

async fn wait_for_stop(stop_rx: &mut watch::Receiver<bool>) {
    loop {
        if *stop_rx.borrow() {
            return;
        }
        if stop_rx.changed().await.is_err() {
            return;
        }
    }
}

struct FirmHangup {
    reason: String,
    requested_at: Instant,
}

struct SessionState<'a> {
    params: &'a LiveSessionParams,
    event_tx: &'a mpsc::Sender<LiveEvent>,
    started: bool,
    start_error: Option<Value>,
    start_deadline: Instant,
    opening_event_id: Option<String>,
    out_pcm_buf: Vec<i16>,
    speaking: bool,
    silence_deadline: Instant,
    /// Last instant the agent produced audible (non-silent) audio.
    last_voice_at: Instant,
    /// Explicit `end_call` hang-up request (firm: never cancelled).
    firm: Option<FirmHangup>,
    /// Injected messages awaiting the server ack: event_id → message id.
    pending_injections: HashMap<String, String>,
    tools_degraded: bool,
    /// A `responses_validation_failed` that arrived before `session.started`, handled once
    /// the session starts.
    deferred_tools_error: Option<String>,
}

impl<'a> SessionState<'a> {
    fn new(params: &'a LiveSessionParams, event_tx: &'a mpsc::Sender<LiveEvent>) -> Self {
        let now = Instant::now();
        Self {
            params,
            event_tx,
            started: false,
            start_error: None,
            start_deadline: now + START_TIMEOUT,
            opening_event_id: None,
            out_pcm_buf: Vec::with_capacity(FRAME_SAMPLES_20MS * 8),
            speaking: false,
            silence_deadline: now + Duration::from_secs(3600),
            last_voice_at: now,
            firm: None,
            pending_injections: HashMap::new(),
            tools_degraded: false,
            deferred_tools_error: None,
        }
    }

    fn tag(&self) -> &str {
        &self.params.log_tag
    }

    fn hangup_due(&self) -> Option<(Instant, String)> {
        let firm = self.firm.as_ref()?;
        let reason = if firm.reason.trim().is_empty() {
            "end_call tool".to_string()
        } else {
            format!("end_call tool: {}", firm.reason.trim())
        };
        Some((firm_hangup_instant(firm.requested_at, self.last_voice_at), reason))
    }

    async fn emit(&self, event: LiveEvent) {
        let _ = self.event_tx.send(event).await;
    }

    fn start_error_message(&self) -> Option<String> {
        self.start_error
            .as_ref()
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    async fn on_socket_closed(&self) -> Result<(), LiveFailure> {
        if self.started {
            logger::log(format!("[{}] GPT Live closed the connection without session.closed", self.tag()));
            self.emit(LiveEvent::Warning(
                "The connection to GPT Live closed unexpectedly (not ended by Clood); the call ended there.".to_string(),
            ))
            .await;
            return Ok(());
        }
        let message = self
            .start_error_message()
            .unwrap_or_else(|| "GPT Live closed the connection before the session started".to_string());
        logger::log(format!("[{}] connection closed before session.started: {message}", self.tag()));
        Err(LiveFailure {
            message,
            before_start: true,
            transient: self.start_error.is_none(),
            server_error: self.start_error.clone(),
        })
    }

    async fn on_server_text<S>(&mut self, txt: &str, ws_tx: &mut S) -> Flow
    where
        S: Sink<Message> + Unpin,
    {
        let Ok(val) = serde_json::from_str::<Value>(txt) else {
            return Flow::Continue;
        };
        let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "session.started" => self.on_session_started(&val, ws_tx).await,
            "session.output_audio.delta" => return self.on_audio_delta(&val).await,
            "session.input_transcript.delta" => {
                let delta = val.get("delta").and_then(Value::as_str).unwrap_or("");
                if !delta.is_empty() {
                    self.emit(LiveEvent::TranscriptDelta {
                        speaker: "user".to_string(),
                        delta: delta.to_string(),
                    })
                    .await;
                }
            }
            "session.output_transcript.delta" => {
                let delta = val.get("delta").and_then(Value::as_str).unwrap_or("");
                if !delta.is_empty() {
                    self.emit(LiveEvent::TranscriptDelta {
                        speaker: "agent".to_string(),
                        delta: delta.to_string(),
                    })
                    .await;
                }
            }
            "session.delegation.created" => {
                let id = val.pointer("/delegation/id").and_then(Value::as_str).unwrap_or("?");
                logger::log(format!("[{}] voice agent handed off to the backend (delegation {id})", self.tag()));
            }
            "response.event" => {
                if let Some(call) = parse_delegated_function_call(&val) {
                    self.on_function_call(call, ws_tx).await;
                } else if let Some(err) = delegated_error_message(&val) {
                    logger::log(format!("[{}] delegation backend error: {err}", self.tag()));
                }
            }
            "session.commentary.appended" => {
                let client_id = val.get("client_event_id").and_then(Value::as_str).unwrap_or("?");
                if let Some(id) = self.pending_injections.remove(client_id) {
                    logger::log(format!("[{}] {id} reached the voice model ({client_id})", self.tag()));
                    self.emit(LiveEvent::MessageDelivered { id }).await;
                } else {
                    logger::log(format!("[{}] commentary acknowledged ({client_id})", self.tag()));
                }
            }
            "session.instructions.appended" => {
                let client_id = val.get("client_event_id").and_then(Value::as_str).unwrap_or("?");
                logger::log(format!("[{}] instructions acknowledged ({client_id})", self.tag()));
            }
            "error" => self.on_error(&val, ws_tx).await,
            "info" => {
                logger::log(format!("[{}] GPT Live info: {}", self.tag(), truncate_chars(&val.to_string(), 400)));
            }
            "session.closed" => {
                // We only get here when the server closed the session; our own close is
                // handled in close_gracefully.
                let reason = val.get("reason").and_then(Value::as_str).unwrap_or("unknown");
                logger::log(format!("[{}] GPT Live closed the session (reason: {reason})", self.tag()));
                if !self.started {
                    return Flow::Stop(self.on_socket_closed().await);
                }
                return Flow::Stop(match reason {
                    "content" => Err("GPT Live ended the session (safety filter)".to_string().into()),
                    "connection_lost" => Err("GPT Live lost its connection".to_string().into()),
                    other => {
                        self.emit(LiveEvent::Warning(format!(
                            "GPT Live ended the session itself (reason: {other}); the call ended there."
                        )))
                        .await;
                        Ok(())
                    }
                });
            }
            _ => {}
        }
        Flow::Continue
    }

    async fn on_session_started<S>(&mut self, val: &Value, ws_tx: &mut S)
    where
        S: Sink<Message> + Unpin,
    {
        self.started = true;
        let id = val.pointer("/session/id").and_then(Value::as_str).unwrap_or("?");
        logger::log(format!("[{}] session.started ({id})", self.tag()));
        if self.start_error.is_some() {
            logger::log(format!("[{}] the error before session.started was not fatal", self.tag()));
        }
        if !self.params.opening_commentary.trim().is_empty() {
            let greet = build_context_event("session.commentary.append", "evt_open", &self.params.opening_commentary);
            self.opening_event_id = greet["event_id"].as_str().map(str::to_string);
            let _ = send_json(ws_tx, &greet).await;
        }
        if let Some(message) = self.deferred_tools_error.take() {
            self.degrade_tools(&message, ws_tx).await;
        }
    }

    async fn on_audio_delta(&mut self, val: &Value) -> Flow {
        let b64 = base64::engine::general_purpose::STANDARD;
        let Some(delta_b64) = val.get("delta").and_then(Value::as_str) else {
            return Flow::Continue;
        };
        let Ok(raw) = b64.decode(delta_b64) else {
            return Flow::Continue;
        };
        self.out_pcm_buf.extend_from_slice(&pcm_le_bytes_to_samples(&raw));
        while self.out_pcm_buf.len() >= FRAME_SAMPLES_20MS {
            let chunk: Vec<i16> = self.out_pcm_buf.drain(..FRAME_SAMPLES_20MS).collect();
            let (wire_bytes, level) = encode_wire_frame(&chunk, self.params.codec);
            let active_now = level > VOICE_LEVEL_THRESHOLD;
            let now = Instant::now();
            if active_now {
                self.speaking = true;
                self.last_voice_at = now;
                self.silence_deadline = now + Duration::from_millis(340);
            }
            let _ = self.event_tx.try_send(LiveEvent::SpeakingState {
                speaking: self.speaking || active_now,
                level,
            });
            if self
                .event_tx
                .send(LiveEvent::OutputAudioFrame { wire_bytes })
                .await
                .is_err()
            {
                return Flow::Stop(Ok(()));
            }
        }
        Flow::Continue
    }

    async fn on_error<S>(&mut self, val: &Value, ws_tx: &mut S)
    where
        S: Sink<Message> + Unpin,
    {
        let err = val.get("error").cloned().unwrap_or_else(|| val.clone());
        logger::log(format!("[{}] GPT Live error event: {}", self.tag(), error_summary(&err)));
        if !self.started {
            if err.get("code").and_then(Value::as_str) == Some("responses_validation_failed") {
                let message = err.get("message").and_then(Value::as_str).unwrap_or("rejected by GPT Live");
                self.deferred_tools_error = Some(message.to_string());
            }
            // Whether this kills the session shows by the server closing the socket.
            if self.start_error.is_none() {
                self.start_error = Some(err);
                self.start_deadline = self.start_deadline.min(Instant::now() + START_ERROR_GRACE);
            }
            return;
        }
        // After session.started errors are non-fatal (the session stays open); the socket
        // closing is what ends the call.
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("rejected by GPT Live")
            .to_string();
        let client_id = err
            .get("client_event_id")
            .or_else(|| val.get("client_event_id"))
            .and_then(Value::as_str);
        if let Some(client_id) = client_id {
            if let Some(id) = self.pending_injections.remove(client_id) {
                logger::log(format!("[{}] {id} was rejected by GPT Live: {message}", self.tag()));
                self.emit(LiveEvent::MessageNotDelivered { id, reason: message }).await;
                return;
            }
            if self.opening_event_id.as_deref() == Some(client_id) {
                self.emit(LiveEvent::Warning(format!(
                    "GPT Live rejected the opening line ({message}); the call started without the scripted greeting."
                )))
                .await;
                return;
            }
        }
        let code = err.get("code").and_then(Value::as_str).unwrap_or("");
        if code == "responses_validation_failed" {
            self.degrade_tools(&message, ws_tx).await;
        }
    }

    /// The delegation backend was rejected after start (e.g. its model isn't available to
    /// this key): the tools will never fire, so tell the voice model and the calling agent.
    async fn degrade_tools<S>(&mut self, message: &str, ws_tx: &mut S)
    where
        S: Sink<Message> + Unpin,
    {
        if self.tools_degraded || !(self.params.allow_end_call || self.params.interactive) {
            return;
        }
        self.tools_degraded = true;
        let evt = build_context_event(
            "session.instructions.append",
            "evt_degraded",
            &degraded_tools_instructions(self.params),
        );
        let sent = send_json(ws_tx, &evt).await;
        logger::log(format!(
            "[{}] backend tools unavailable ({message}); told the voice model{}",
            self.tag(),
            if sent { "" } else { " (FAILED to send)" }
        ));
        let mut lost = Vec::new();
        if self.params.allow_end_call {
            lost.push("hang up by itself");
        }
        if self.params.interactive {
            lost.push("pass requests to you");
        }
        self.emit(LiveEvent::Warning(format!(
            "GPT Live rejected the voice agent's tools ({message}), so during this call it could not {}.",
            lost.join(" or ")
        )))
        .await;
    }

    async fn on_function_call<S>(&mut self, call: DelegatedFunctionCall, ws_tx: &mut S)
    where
        S: Sink<Message> + Unpin,
    {
        let tag = self.params.log_tag.clone();
        logger::log(format!(
            "[{tag}] tool call {} ({}) args={}",
            call.name,
            call.call_id,
            truncate_chars(&call.arguments, 300)
        ));
        match call.name.as_str() {
            END_CALL_TOOL if self.params.allow_end_call => {
                // Not answered on purpose: the call is ending and an output would only make the
                // backend produce more speech.
                if self.firm.is_some() {
                    return;
                }
                let now = Instant::now();
                self.firm = Some(FirmHangup {
                    reason: call.reason(),
                    requested_at: now,
                });
                logger::log(format!(
                    "[{tag}] hang-up REQUESTED via end_call (agent voice last heard {} ms ago)",
                    now.saturating_duration_since(self.last_voice_at).as_millis(),
                ));
                self.emit(LiveEvent::HangupPending).await;
            }
            ASK_AGENT_TOOL if self.params.interactive => {
                if self.firm.is_some() {
                    // Only the output, no response.create: resuming the backend could make it
                    // produce speech after the goodbye and delay the hang-up.
                    let _ = send_json(ws_tx, &build_function_output_event(&call.call_id, ASK_AGENT_ENDING_OUTPUT)).await;
                    logger::log(format!("[{tag}] ask_agent while the call is ending: answered locally, not forwarded"));
                    return;
                }
                let request = call.request_text();
                if request.trim().is_empty() {
                    let output = json!({
                        "status": "error",
                        "note": "The request was empty. Ask the user what they need, then hand it off again."
                    });
                    answer_function_call(ws_tx, &call.call_id, &output.to_string()).await;
                    logger::log(format!("[{tag}] ask_agent called with an empty request; answered with an error"));
                    return;
                }
                // Acknowledge immediately: a pending function call blocks every later hand-off
                // (including end_call). The real answer is injected later as commentary.
                answer_function_call(ws_tx, &call.call_id, ASK_AGENT_ACK_OUTPUT).await;
                self.emit(LiveEvent::AgentRequest { text: request }).await;
            }
            _ => {
                let output = json!({ "ok": false, "error": "Unknown tool" });
                answer_function_call(ws_tx, &call.call_id, &output.to_string()).await;
            }
        }
    }

    async fn handle_command<S>(&mut self, cmd: LiveCommand, ws_tx: &mut S)
    where
        S: Sink<Message> + Unpin,
    {
        let LiveCommand::Commentary { id, content } = cmd;
        if self.firm.is_some() {
            logger::log(format!("[{}] {id} not delivered: the call is ending", self.tag()));
            self.emit(LiveEvent::MessageNotDelivered {
                id,
                reason: "the call is ending".to_string(),
            })
            .await;
            return;
        }
        let evt = build_context_event("session.commentary.append", "evt_msg", &content);
        let event_id = evt["event_id"].as_str().unwrap_or_default().to_string();
        if !send_json(ws_tx, &evt).await {
            logger::log(format!("[{}] {id} not delivered: connection lost", self.tag()));
            self.emit(LiveEvent::MessageNotDelivered {
                id,
                reason: "the connection to GPT Live was lost".to_string(),
            })
            .await;
            return;
        }
        logger::log(format!(
            "[{}] injected {id} ({} chars, {event_id}): {}",
            self.tag(),
            content.chars().count(),
            truncate_chars(&content, 200)
        ));
        self.pending_injections.insert(event_id, id);
    }
}

fn degraded_tools_instructions(params: &LiveSessionParams) -> String {
    let mut text = String::from(
        "Important update about this call: your backend is not available, so handing anything off to it does nothing.",
    );
    if params.allow_end_call {
        text.push_str(" You cannot end the call yourself: when the conversation is finished, say goodbye and ask the user to hang up on their side.");
    }
    if params.interactive {
        text.push_str(" You cannot reach the calling agent during this call: if the user asks for information you don't have or for something to be done, tell them the calling agent will take care of it after the call from the transcript, and do not promise to get back to them during the call.");
    }
    text.push_str(" Do not read this note out.");
    text
}

async fn send_json<S>(ws_tx: &mut S, value: &Value) -> bool
where
    S: Sink<Message> + Unpin,
{
    ws_tx.send(Message::Text(value.to_string().into())).await.is_ok()
}

/// Returns a function result to the delegation backend and lets it resume.
async fn answer_function_call<S>(ws_tx: &mut S, call_id: &str, output: &str)
where
    S: Sink<Message> + Unpin,
{
    let _ = send_json(ws_tx, &build_function_output_event(call_id, output)).await;
    let resume = json!({
        "type": "response.create",
        "event_id": format!("evt_resume_{}", Uuid::new_v4().simple()),
    });
    let _ = send_json(ws_tx, &resume).await;
}

/// Sends `session.close` and waits (bounded) for `session.closed` before closing the socket.
async fn close_gracefully<S, R, E>(ws_tx: &mut S, ws_rx: &mut R, tag: &str)
where
    S: Sink<Message> + Unpin,
    R: Stream<Item = Result<Message, E>> + Unpin,
    E: Display,
{
    let started = Instant::now();
    let close = json!({
        "type": "session.close",
        "event_id": format!("evt_close_{}", Uuid::new_v4().simple()),
    });
    if !send_json(ws_tx, &close).await {
        logger::log(format!("[{tag}] could not send session.close (connection already gone)"));
        return;
    }
    let outcome = tokio::time::timeout(CLOSE_WAIT, async {
        while let Some(frame) = ws_rx.next().await {
            match frame {
                Ok(Message::Text(txt)) => {
                    let Ok(val) = serde_json::from_str::<Value>(&txt) else {
                        continue;
                    };
                    match val.get("type").and_then(Value::as_str) {
                        Some("session.closed") => {
                            return Some(val.get("reason").and_then(Value::as_str).unwrap_or("?").to_string())
                        }
                        Some("error") => logger::log(format!(
                            "[{tag}] GPT Live error while closing: {}",
                            error_summary(val.get("error").unwrap_or(&val))
                        )),
                        _ => {}
                    }
                }
                Ok(Message::Close(_)) => return None,
                Ok(_) => {}
                Err(e) => {
                    logger::log(format!("[{tag}] stream error while closing: {e}"));
                    return None;
                }
            }
        }
        None
    })
    .await;
    let elapsed = started.elapsed().as_millis();
    match outcome {
        Ok(Some(reason)) => logger::log(format!("[{tag}] session.closed after {elapsed} ms (reason: {reason})")),
        Ok(None) => logger::log(format!("[{tag}] socket closed after {elapsed} ms without session.closed")),
        Err(_) => logger::log(format!(
            "[{tag}] no session.closed within {} ms; closing anyway",
            CLOSE_WAIT.as_millis()
        )),
    }
    let _ = ws_tx.send(Message::Close(None)).await;
}

/// When to hang up after `end_call`: once the agent's voice has been quiet for the quiet
/// window (plus the playback margin), counted from the request or the last audible frame,
/// whichever is later — but never later than the hard cap.
fn firm_hangup_instant(requested_at: Instant, last_voice_at: Instant) -> Instant {
    let settled = requested_at.max(last_voice_at) + HANGUP_QUIET_WINDOW + HANGUP_PLAYBACK_MARGIN;
    settled.min(requested_at + HANGUP_MAX_WAIT)
}

// --- Wire formats -----------------------------------------------------------------------

fn build_session_start_event(params: &LiveSessionParams) -> Value {
    let mut instructions = params.instructions.clone();
    instructions.push_str(if params.interactive {
        INTERACTIVE_VOICE_INSTRUCTIONS
    } else {
        NOT_INTERACTIVE_VOICE_INSTRUCTIONS
    });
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
    if let Some(delegation) = build_delegation(params) {
        session["delegation"] = delegation;
    }
    json!({
        "type": "session.start",
        "event_id": format!("evt_start_{}", Uuid::new_v4().simple()),
        "session": session
    })
}

/// The Responses delegation backend, present when the voice agent has at least one tool.
fn build_delegation(params: &LiveSessionParams) -> Option<Value> {
    let mut tools = Vec::new();
    if params.interactive {
        tools.push(ask_agent_tool());
    }
    if params.allow_end_call {
        tools.push(end_call_tool());
    }
    if tools.is_empty() {
        return None;
    }
    let instructions = if params.interactive {
        let mut text = ASK_AGENT_BACKEND_INSTRUCTIONS.to_string();
        if params.allow_end_call {
            text.push_str(END_CALL_BACKEND_ADDENDUM);
        }
        text.push_str(OTHER_REQUESTS_BACKEND_ADDENDUM);
        text
    } else {
        END_CALL_BACKEND_INSTRUCTIONS.to_string()
    };
    Some(json!({
        "type": "responses",
        "responses": {
            "model": DELEGATION_MODEL,
            "instructions": instructions,
            "reasoning": { "effort": "low" },
            "tools": tools,
            "tool_choice": "auto",
            "parallel_tool_calls": false
        }
    }))
}

fn end_call_tool() -> Value {
    json!({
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
    })
}

fn ask_agent_tool() -> Value {
    json!({
        "type": "function",
        "name": ASK_AGENT_TOOL,
        "description": "Send a request to the calling agent (the AI agent working on the user's computer that placed this call): information the voice agent doesn't have, or work the user wants done. This tool does not return the answer; the calling agent's answer is delivered to the voice agent later.",
        "parameters": {
            "type": "object",
            "properties": {
                "request": {
                    "type": "string",
                    "description": "The user's complete request, self-contained, including the details from the conversation the agent needs to act on it."
                }
            },
            "required": ["request"],
            "additionalProperties": false
        }
    })
}

struct DelegatedFunctionCall {
    call_id: String,
    name: String,
    /// Raw JSON arguments string.
    arguments: String,
}

impl DelegatedFunctionCall {
    fn args(&self) -> Option<Value> {
        serde_json::from_str::<Value>(&self.arguments).ok()
    }

    fn reason(&self) -> String {
        self.args()
            .and_then(|a| a.get("reason").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default()
    }

    /// The `request` argument of `ask_agent` (raw arguments if they aren't the expected JSON).
    fn request_text(&self) -> String {
        match self.args() {
            Some(args) => args
                .get("request")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .unwrap_or_default(),
            None => self.arguments.trim().to_string(),
        }
    }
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
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let arguments = item
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Some(DelegatedFunctionCall {
        call_id,
        name,
        arguments,
    })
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
            .and_then(Value::as_str)
            .unwrap_or(kind)
            .to_string(),
    )
}

/// One-line summary of an `error` object for the log.
fn error_summary(err: &Value) -> String {
    let field = |name: &str| err.get(name).and_then(Value::as_str).unwrap_or("-");
    format!(
        "type={} code={} param={} client_event_id={} message={}",
        field("type"),
        field("code"),
        field("param"),
        field("client_event_id"),
        truncate_chars(field("message"), 500)
    )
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

/// `session.commentary.append` / `session.instructions.append` with a null `delegation_id`
/// (non-null ids are rejected with Responses delegation).
fn build_context_event(kind: &str, prefix: &str, content: &str) -> Value {
    json!({
        "type": kind,
        "event_id": format!("{prefix}_{}", Uuid::new_v4().simple()),
        "delegation_id": Value::Null,
        "content": content
    })
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests;
