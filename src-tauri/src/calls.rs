use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{mpsc, watch, Mutex, Notify, RwLock};
use uuid::Uuid;

use crate::codec::AudioCodec;
use crate::config::{calls_dir, load_config, save_config, CloodConfig};
use crate::logger;
use crate::openai_live::{
    run_live_session, ApiKey, LiveCommand, LiveEvent, LiveSessionParams, OPENAI_LIVE_WS_URL,
};
use crate::tailscale::{detect_tailscale, TailscaleInfo};

/// Longest message the calling agent may send into a call. Commentary is limited to 500
/// tokens; the framing text plus the quoted request take ≈150 tokens, leaving ≈350. At a
/// pessimistic ~2.5 characters per token (Portuguese with accents, numbers, names) that is
/// ~870 characters; 700 keeps headroom. The text is spoken aloud anyway, so it should be short.
pub const MAX_AGENT_MESSAGE_CHARS: usize = 700;
/// Total characters of request text quoted back to the voice agent in the framing.
const MAX_QUOTED_REQUEST_CHARS: usize = 240;
/// Longest `opening_line`. It is injected as commentary (500-token limit; an over-long one
/// is rejected and the call starts in silence). One or two spoken sentences need far less;
/// 600 characters stay under ~250 tokens even at a pessimistic 2.5 characters per token.
pub const MAX_OPENING_LINE_CHARS: usize = 600;
/// A request with neither an answer nor a progress note for this long gets one nudge.
const NUDGE_AFTER: Duration = Duration::from_secs(75);
const NUDGE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// Longest wait for room in the phone queue to deliver `call_ended`.
const CALL_ENDED_SEND_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub speaker: String,
    pub text: String,
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallStatus {
    Ringing,
    Active,
    Completed,
    Declined,
    Missed,
    Failed,
    Cancelled,
}

impl CallStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Declined | Self::Missed | Self::Failed | Self::Cancelled
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ringing => "ringing",
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Declined => "declined",
            Self::Missed => "missed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMessageDirection {
    /// A request from the voice agent to the calling agent (`req_N`).
    ToAgent,
    /// A message from the calling agent spoken into the call (`msg_N`).
    ToCall,
}

/// One entry of the in-call bridge between the voice agent and the calling agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMessage {
    pub direction: AgentMessageDirection,
    pub id: String,
    pub text: String,
    pub timestamp_ms: u64,
    #[serde(default)]
    pub in_reply_to: Option<String>,
    /// `to_agent` only: the calling agent answered this request.
    #[serde(default)]
    pub answered: bool,
    /// `to_call` only: an interim progress note.
    #[serde(default)]
    pub progress: bool,
    /// `to_call` only: whether the message reached the voice agent. `delivered` means GPT Live
    /// acknowledged it into the model's context (not proof it was spoken in full).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<MessageDelivery>,
    /// `to_call`: why delivery failed. `to_agent`: why the request's last answer failed
    /// (set while `reopened`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_error: Option<String>,
    /// `to_agent` only: the request was answered, but that answer never reached the voice
    /// agent, so it is pending again.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reopened: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageDelivery {
    Pending,
    Delivered,
    Failed,
}

/// A request as returned by `GET /calls/{id}/events`.
#[derive(Debug, Clone, Serialize)]
pub struct AgentRequestView {
    pub request_id: String,
    pub seq: u64,
    pub text: String,
    pub timestamp_ms: u64,
    pub answered: bool,
    /// The request was answered but the answer was not delivered (see `delivery_error`).
    pub reopened: bool,
    /// Why the last answer to this request was not delivered (null unless `reopened`).
    pub delivery_error: Option<String>,
}

pub enum AgentEventsOutcome {
    NotFound,
    Live {
        record: CallRecord,
        requests: Vec<AgentRequestView>,
        next_after: u64,
        timed_out: bool,
        /// The voice agent handed off end_call: messages can no longer be delivered.
        ending: bool,
    },
    Ended {
        record: CallRecord,
        requests: Vec<AgentRequestView>,
        next_after: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedAgentMessage {
    pub message_id: String,
    pub answered: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostAgentMessageError {
    BadRequest(String),
    NotFound,
    /// Carries the call status (or `ending`).
    NotActive(String),
    Busy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HangupReason {
    Normal,
    Redial10m,
    Cancel,
}

impl HangupReason {
    pub fn from_wire(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("redial_10m") => Self::Redial10m,
            Some("cancel") => Self::Cancel,
            _ => Self::Normal,
        }
    }

    /// For the user's invalidation hang-ups: (directive replacing the transcript, wire tag).
    fn invalidation(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Redial10m => Some((REDIAL_10M_DIRECTIVE, "redial_10m")),
            Self::Cancel => Some((CANCEL_CALL_DIRECTIVE, "cancel")),
            Self::Normal => None,
        }
    }
}

const REDIAL_10M_DIRECTIVE: &str = "[Call invalidated by user — Redial in 10 minutes] The user chose to invalidate this call and asked you to call back in 10 minutes. Disregard everything from this call (no transcript is provided) and do not act on or continue the pending task yet. Wait 10 minutes, then place the call again.";
const CANCEL_CALL_DIRECTIVE: &str = "[Call cancelled by user] The user chose to invalidate and cancel this call. Disregard everything from this call (no transcript is provided). Do not continue the task — stop your work right where you are and wait for the user's next instruction in text.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallRecord {
    pub call_id: String,
    pub caller_name: String,
    pub status: CallStatus,
    pub context: String,
    pub started_at_ms: u64,
    pub answered_at_ms: Option<u64>,
    pub ended_at_ms: Option<u64>,
    pub duration_sec: u64,
    pub transcript: Vec<TranscriptEntry>,
    pub transcript_text: String,
    pub error: Option<String>,
    /// Who ended an answered call: `"agent"` (voice agent hung up after asking) or `"user"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_by: Option<String>,
    /// The calling agent stays reachable during the call (in-call bridge).
    #[serde(default)]
    pub interactive: bool,
    /// Chronological log of the in-call bridge (requests and messages).
    #[serde(default)]
    pub agent_messages: Vec<AgentMessage>,
    /// Things the calling agent should know (degraded tools, session ended by OpenAI, …).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Set when the user invalidated the call from the phone: `redial_10m` or `cancel`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalidated: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeStatus {
    pub tailscale: TailscaleInfo,
    pub phone_connected: bool,
    pub phone_device_name: Option<String>,
    pub phone_server_running: bool,
    pub api_url: String,
    pub active_call: Option<CallRecord>,
    pub agent_speaking: bool,
    pub audio_level: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingPayload {
    pub uri: String,
    pub host: String,
    pub port: u16,
    pub token: String,
    pub name: String,
    pub color: String,
    pub codec: AudioCodec,
    pub tailnet: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StartCallRequest {
    #[serde(default)]
    pub context: String,
    pub opening_line: Option<String>,
    pub system_prompt: Option<String>,
    pub caller_name: Option<String>,
    pub voice: Option<String>,
    pub orb_color: Option<String>,
    pub ring_timeout_sec: Option<u64>,
    pub max_duration_sec: Option<u64>,
    pub wait: Option<bool>,
    /// Let the voice agent end the call itself after asking the user (default: true).
    pub allow_agent_hangup: Option<bool>,
    /// Keep the calling agent reachable during the call (default: false).
    #[serde(default)]
    pub interactive: Option<bool>,
}

#[derive(Debug, Clone)]
pub enum PhoneOutbound {
    Text(String),
    Binary(Vec<u8>),
}

pub struct ConnectedPhone {
    pub conn_id: String,
    pub device_name: String,
    pub tx: mpsc::Sender<PhoneOutbound>,
}

struct ActiveCallRuntime {
    record: CallRecord,
    voice: String,
    codec: AudioCodec,
    instructions: String,
    opening_commentary: String,
    allow_end_call: bool,
    max_duration_sec: u64,
    mic_tx: Option<mpsc::Sender<Vec<i16>>>,
    cmd_tx: Option<mpsc::Sender<LiveCommand>>,
    stop_tx: Option<watch::Sender<bool>>,
    done_tx: watch::Sender<Option<CallRecord>>,
    bridge: BridgeRuntime,
}

/// Bridge state that only matters while the call is live (not persisted).
#[derive(Default)]
struct BridgeRuntime {
    /// The voice agent handed off end_call: no more messages can be delivered.
    ending: bool,
    /// Per message: the requests it answers (reopened if it isn't delivered and no other
    /// message that wasn't lost answers them too).
    answered_by: HashMap<String, Vec<String>>,
    /// Per progress note in flight: the nudge clocks it reset, restored if it isn't delivered.
    progress_prev: HashMap<String, Vec<(String, Option<u64>)>>,
    /// Requests already returned by at least one events poll.
    delivered: HashSet<String>,
    /// Requests that already got their one "not answered yet" nudge.
    nudged: HashSet<String>,
    /// Per request: when it was made or last got a progress note (ms).
    last_activity_ms: HashMap<String, u64>,
}

pub struct AppState {
    pub config: RwLock<CloodConfig>,
    pub tailscale: RwLock<TailscaleInfo>,
    tailscale_probe: Mutex<()>,
    pub phone_server_running: RwLock<bool>,
    pub phone: Mutex<Option<ConnectedPhone>>,
    active_call: Mutex<Option<ActiveCallRuntime>>,
    finished_waiters: Mutex<HashMap<String, watch::Receiver<Option<CallRecord>>>>,
    speaking: RwLock<(bool, f32)>,
    app_handle: RwLock<Option<AppHandle>>,
    phone_server_restart_tx: Mutex<Option<watch::Sender<u64>>>,
    /// Wakes `/events` long-polls (new request or a call finished).
    bridge_notify: Notify,
}

impl AppState {
    pub fn new() -> Arc<Self> {
        let cfg = load_config();
        Arc::new(Self {
            config: RwLock::new(cfg),
            tailscale: RwLock::new(TailscaleInfo::default()),
            tailscale_probe: Mutex::new(()),
            phone_server_running: RwLock::new(false),
            phone: Mutex::new(None),
            active_call: Mutex::new(None),
            finished_waiters: Mutex::new(HashMap::new()),
            speaking: RwLock::new((false, 0.0)),
            app_handle: RwLock::new(None),
            phone_server_restart_tx: Mutex::new(None),
            bridge_notify: Notify::new(),
        })
    }

    pub async fn set_app_handle(&self, handle: AppHandle) {
        *self.app_handle.write().await = Some(handle);
    }

    pub async fn set_phone_server_restart_tx(&self, tx: watch::Sender<u64>) {
        *self.phone_server_restart_tx.lock().await = Some(tx);
    }

    pub async fn trigger_phone_server_restart(&self) {
        if let Some(tx) = self.phone_server_restart_tx.lock().await.as_ref() {
            let next = *tx.borrow() + 1;
            let _ = tx.send(next);
        }
    }

    pub async fn status(&self) -> RuntimeStatus {
        let cfg = self.config.read().await.clone();
        let ts = self.tailscale.read().await.clone();
        let running = *self.phone_server_running.read().await;
        let (phone_connected, phone_device_name) = {
            let guard = self.phone.lock().await;
            match guard.as_ref() {
                Some(p) => (true, Some(p.device_name.clone())),
                None => (false, cfg.paired_device_name.clone()),
            }
        };
        let active_call = self
            .active_call
            .lock()
            .await
            .as_ref()
            .map(|c| c.record.clone());
        let (agent_speaking, audio_level) = *self.speaking.read().await;

        RuntimeStatus {
            tailscale: ts,
            phone_connected,
            phone_device_name,
            phone_server_running: running,
            api_url: format!("http://127.0.0.1:{}", cfg.api_port),
            active_call,
            agent_speaking,
            audio_level,
        }
    }

    pub async fn emit_status(&self) {
        let window = self
            .app_handle
            .read()
            .await
            .as_ref()
            .and_then(|app| app.get_webview_window("main"));
        if let Some(window) = window {
            let _ = window.emit("clood://status", &self.status().await);
        }
    }

    pub async fn emit_audio_level(&self, speaking: bool, level: f32) {
        *self.speaking.write().await = (speaking, level);
        let window = self
            .app_handle
            .read()
            .await
            .as_ref()
            .and_then(|app| app.get_webview_window("main"));
        if let Some(window) = window {
            let _ = window.emit(
                "clood://audio-level",
                json!({ "speaking": speaking, "level": level }),
            );
        }
    }

    pub async fn pairing_payload(&self) -> Result<PairingPayload, String> {
        let cfg = self.config.read().await.clone();
        let ts = self.tailscale.read().await.clone();
        let host = ts
            .ipv4
            .clone()
            .ok_or_else(|| ts.error.unwrap_or_else(|| "Tailscale is offline".to_string()))?;

        let uri = format!(
            "clood://pair?host={}&port={}&token={}&name={}&color={}&codec={}",
            urlencoding::encode(&host),
            cfg.tailscale_port,
            urlencoding::encode(&cfg.pairing_token),
            urlencoding::encode(&cfg.agent_name),
            urlencoding::encode(&cfg.orb_color),
            match cfg.audio_codec {
                AudioCodec::Adpcm24k => "adpcm_24k",
                AudioCodec::Ulaw24k => "ulaw_24k",
            }
        );

        Ok(PairingPayload {
            uri,
            host,
            port: cfg.tailscale_port,
            token: cfg.pairing_token,
            name: cfg.agent_name,
            color: cfg.orb_color,
            codec: cfg.audio_codec,
            tailnet: ts.tailnet_name.or(ts.dns_name),
        })
    }

    pub async fn send_config_sync_to_phone(&self) {
        let cfg = self.config.read().await.clone();
        let payload = json!({
            "type": "config_sync",
            "agent_name": cfg.agent_name,
            "orb_color": cfg.orb_color,
            "audio_codec": cfg.audio_codec
        })
        .to_string();
        if let Some(phone) = self.phone.lock().await.as_ref() {
            let _ = phone.tx.try_send(PhoneOutbound::Text(payload));
        }
    }

    pub async fn update_config(&self, mut next: CloodConfig) -> Result<CloodConfig, String> {
        let prev = self.config.read().await.clone();
        if next.pairing_token.trim().is_empty() {
            next.pairing_token = prev.pairing_token.clone();
        }
        if next.agent_name.trim().is_empty() {
            next.agent_name = "Clood".to_string();
        }
        save_config(&next)?;
        let _ = crate::startup::set_launch_at_startup(next.launch_at_startup, next.start_in_tray);
        let port_changed = next.tailscale_port != prev.tailscale_port;
        *self.config.write().await = next.clone();
        self.send_config_sync_to_phone().await;
        if port_changed {
            self.trigger_phone_server_restart().await;
        }
        self.emit_status().await;
        Ok(next)
    }

    pub async fn update_tailscale_status(&self) -> TailscaleInfo {
        let _probe = self.tailscale_probe.lock().await;
        let fresh = detect_tailscale().await;
        {
            let mut current = self.tailscale.write().await;
            if *current == fresh {
                return fresh;
            }
            *current = fresh.clone();
        }
        self.emit_status().await;
        fresh
    }

    pub async fn refresh_tailscale(&self) -> RuntimeStatus {
        self.update_tailscale_status().await;
        self.trigger_phone_server_restart().await;
        self.status().await
    }

    pub async fn register_phone(
        &self,
        conn_id: String,
        device_name: String,
        tx: mpsc::Sender<PhoneOutbound>,
    ) {
        {
            let mut guard = self.phone.lock().await;
            *guard = Some(ConnectedPhone {
                conn_id,
                device_name: device_name.clone(),
                tx,
            });
        }
        {
            let mut cfg = self.config.write().await;
            if cfg.paired_device_name.as_deref() != Some(&device_name) {
                cfg.paired_device_name = Some(device_name);
                let _ = save_config(&cfg);
            }
        }
        self.send_config_sync_to_phone().await;
        self.emit_status().await;
    }

    pub async fn unregister_phone(self: &Arc<Self>, conn_id: &str) {
        let removed = {
            let mut guard = self.phone.lock().await;
            if guard.as_ref().map(|p| p.conn_id.as_str()) == Some(conn_id) {
                *guard = None;
                true
            } else {
                false
            }
        };
        if removed {
            // If a call was active or ringing, terminate it cleanly.
            let active_id = self
                .active_call
                .lock()
                .await
                .as_ref()
                .map(|c| c.record.call_id.clone());
            if let Some(call_id) = active_id {
                self.finish_call(
                    &call_id,
                    CallStatus::Completed,
                    Some("Phone disconnected".to_string()),
                    false,
                )
                .await;
            }
            self.emit_status().await;
        }
    }

    pub async fn start_call(
        self: &Arc<Self>,
        req: StartCallRequest,
    ) -> Result<(CallRecord, watch::Receiver<Option<CallRecord>>), String> {
        validate_start_request(&req)?;
        let cfg = self.config.read().await.clone();
        if cfg.openai_api_key.trim().is_empty() {
            return Err("OpenAI API key is not configured in Clood settings".to_string());
        }

        let phone_tx = {
            let guard = self.phone.lock().await;
            guard
                .as_ref()
                .map(|p| p.tx.clone())
                .ok_or_else(|| "No phone is connected to Clood over Tailscale".to_string())?
        };

        let mut active_guard = self.active_call.lock().await;
        if let Some(existing) = active_guard.as_ref() {
            return Err(format!(
                "Another call is already in progress ({})",
                existing.record.call_id
            ));
        }

        let call_id = format!("call_{}", Uuid::new_v4().simple());
        let caller_name = req
            .caller_name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| cfg.agent_name.clone());
        let voice = req
            .voice
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| cfg.voice.clone());
        let orb_color = req
            .orb_color
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| cfg.orb_color.clone());
        let ring_timeout_sec = req.ring_timeout_sec.unwrap_or(45).clamp(10, 180);
        let max_duration_sec = req.max_duration_sec.unwrap_or(900).clamp(30, 3600);

        let mut instructions = cfg.base_instructions.clone();
        if let Some(extra) = req.system_prompt.as_deref() {
            if !extra.trim().is_empty() {
                instructions.push_str("\n\nAdditional instructions:\n");
                instructions.push_str(extra.trim());
            }
        }
        if !req.context.trim().is_empty() {
            instructions.push_str("\n\nCall context provided by the calling agent:\n");
            instructions.push_str(req.context.trim());
        }
        // What the voice agent can and cannot reach (the calling agent, end_call) is added by
        // openai_live together with the matching tools.
        instructions.push_str(
            "\n\nImportant: You cannot browse the internet or search the web. Keep answers crisp and conversational.",
        );
        let interactive = req.interactive.unwrap_or(false);
        let allow_end_call = req.allow_agent_hangup.unwrap_or(true);

        let opening_commentary = if let Some(opening) = req.opening_line.filter(|s| !s.trim().is_empty()) {
            format!(
                "The user just answered the phone. Greet them naturally and open the call with: {opening}"
            )
        } else if !req.context.trim().is_empty() {
            "The user just answered the phone. Greet them naturally, briefly state why you are calling based on the context in your instructions, and ask for their input.".to_string()
        } else {
            format!(
                "The user just answered the phone. Greet them warmly as {caller_name} and let them know the Clood Tailscale audio connection is working."
            )
        };

        let record = CallRecord {
            call_id: call_id.clone(),
            caller_name: caller_name.clone(),
            status: CallStatus::Ringing,
            context: req.context,
            started_at_ms: now_ms(),
            answered_at_ms: None,
            ended_at_ms: None,
            duration_sec: 0,
            transcript: Vec::new(),
            transcript_text: String::new(),
            error: None,
            ended_by: None,
            interactive,
            agent_messages: Vec::new(),
            warnings: Vec::new(),
            invalidated: None,
        };

        let (done_tx, done_rx) = watch::channel(None);
        *active_guard = Some(ActiveCallRuntime {
            record: record.clone(),
            voice,
            codec: cfg.audio_codec,
            instructions,
            opening_commentary,
            allow_end_call,
            max_duration_sec,
            mic_tx: None,
            cmd_tx: None,
            stop_tx: None,
            done_tx,
            bridge: BridgeRuntime::default(),
        });
        drop(active_guard);
        logger::log(format!(
            "[{call_id}] placing call (allow_agent_hangup={allow_end_call}, interactive={interactive}, ring_timeout={ring_timeout_sec}s, max_duration={max_duration_sec}s)"
        ));

        {
            let mut waiters = self.finished_waiters.lock().await;
            waiters.insert(call_id.clone(), done_rx.clone());
            if waiters.len() > 64 {
                waiters.retain(|k, _| k == &call_id);
            }
        }

        let ring_msg = json!({
            "type": "call_incoming",
            "call_id": call_id,
            "caller_name": caller_name,
            "orb_color": orb_color,
            "audio_codec": cfg.audio_codec,
            "ring_timeout_sec": ring_timeout_sec
        })
        .to_string();

        if phone_tx.send(PhoneOutbound::Text(ring_msg)).await.is_err() {
            self.finish_call(
                &call_id,
                CallStatus::Failed,
                Some("Failed to deliver ring signal to phone".to_string()),
                false,
            )
            .await;
            return Err("Failed to deliver ring signal to phone".to_string());
        }

        self.emit_status().await;

        // Ring timeout watchdog
        let state_clone = Arc::clone(self);
        let timeout_call_id = call_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(ring_timeout_sec)).await;
            let still_ringing = {
                let guard = state_clone.active_call.lock().await;
                guard.as_ref().is_some_and(|c| {
                    c.record.call_id == timeout_call_id && c.record.status == CallStatus::Ringing
                })
            };
            if still_ringing {
                state_clone
                    .finish_call(
                        &timeout_call_id,
                        CallStatus::Missed,
                        Some("Call timed out without answer".to_string()),
                        true,
                    )
                    .await;
            }
        });

        Ok((record, done_rx))
    }

    pub async fn handle_phone_accept(self: &Arc<Self>, call_id: &str) {
        let cfg = self.config.read().await.clone();
        let (params, mic_rx, cmd_rx, stop_rx, max_duration_sec) = {
            let mut guard = self.active_call.lock().await;
            let Some(active) = guard.as_mut() else {
                return;
            };
            if active.record.call_id != call_id || active.record.status != CallStatus::Ringing {
                return;
            }
            active.record.status = CallStatus::Active;
            active.record.answered_at_ms = Some(now_ms());

            let (mic_tx, mic_rx) = mpsc::channel::<Vec<i16>>(128);
            let (cmd_tx, cmd_rx) = mpsc::channel::<LiveCommand>(32);
            let (stop_tx, stop_rx) = watch::channel(false);
            active.mic_tx = Some(mic_tx);
            active.cmd_tx = Some(cmd_tx);
            active.stop_tx = Some(stop_tx);

            let params = LiveSessionParams {
                api_key: ApiKey::new(cfg.openai_api_key.clone()),
                voice: active.voice.clone(),
                instructions: active.instructions.clone(),
                opening_commentary: active.opening_commentary.clone(),
                codec: active.codec,
                allow_end_call: active.allow_end_call,
                interactive: active.record.interactive,
                ws_url: OPENAI_LIVE_WS_URL.to_string(),
                log_tag: call_id.to_string(),
            };
            (params, mic_rx, cmd_rx, stop_rx, active.max_duration_sec)
        };

        logger::log(format!("[{call_id}] call answered on the phone"));
        self.emit_status().await;

        let (event_tx, event_rx) = mpsc::channel::<LiveEvent>(256);
        let live_call_id = call_id.to_string();
        let state_for_events = Arc::clone(self);
        let interactive = params.interactive;

        tokio::spawn(run_live_session(params, mic_rx, cmd_rx, stop_rx, event_tx));

        if interactive {
            // One "not answered yet" nudge per request that waits too long.
            let state_for_nudges = Arc::clone(self);
            let nudge_call_id = live_call_id.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(NUDGE_CHECK_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    if !state_for_nudges.bridge_nudge_tick(&nudge_call_id, now_ms()).await {
                        break;
                    }
                }
            });
        }

        // Max call duration guard
        let state_for_cap = Arc::clone(self);
        let cap_call_id = live_call_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(max_duration_sec)).await;
            let still_active = {
                let guard = state_for_cap.active_call.lock().await;
                guard.as_ref().is_some_and(|c| c.record.call_id == cap_call_id)
            };
            if still_active {
                state_for_cap
                    .finish_call(
                        &cap_call_id,
                        CallStatus::Completed,
                        Some("Max call duration reached".to_string()),
                        true,
                    )
                    .await;
            }
        });

        // Bridge OpenAI events -> Phone audio + Transcript + PC UI orb
        tokio::spawn(state_for_events.run_live_event_bridge(live_call_id, event_rx));
    }

    /// Applies the live session's events to the call (phone audio, transcript, bridge
    /// delivery reports, hang-up) until the session ends.
    async fn run_live_event_bridge(self: Arc<Self>, call_id: String, mut event_rx: mpsc::Receiver<LiveEvent>) {
        let mut live_err: Option<String> = None;
        while let Some(ev) = event_rx.recv().await {
            match ev {
                LiveEvent::OutputAudioFrame { wire_bytes } => {
                    let phone_tx = self.phone.lock().await.as_ref().map(|p| p.tx.clone());
                    if let Some(tx) = phone_tx {
                        let _ = tx.try_send(PhoneOutbound::Binary(wire_bytes));
                    }
                }
                LiveEvent::SpeakingState { speaking, level } => {
                    self.emit_audio_level(speaking, level).await;
                }
                LiveEvent::TranscriptDelta { speaker, delta } => {
                    self.append_transcript(&call_id, &speaker, &delta).await;
                }
                LiveEvent::AgentRequest { text } => {
                    if self.add_agent_request(&call_id, &text).await.is_none() {
                        logger::log(format!(
                            "[{call_id}] voice agent request arrived after the call ended (not recorded): {}",
                            truncate_chars(text.trim(), 300)
                        ));
                    }
                }
                LiveEvent::HangupPending => self.mark_bridge_ending(&call_id).await,
                LiveEvent::MessageDelivered { id } => self.mark_message_delivered(&call_id, &id).await,
                LiveEvent::MessageNotDelivered { id, reason } => {
                    self.mark_message_failed(&call_id, &id, &reason).await;
                }
                LiveEvent::Warning(warning) => self.add_call_warning(&call_id, warning).await,
                LiveEvent::AgentHangup { reason } => {
                    // Hang up the phone right away; the live session closes in the background.
                    self.mark_ended_by(&call_id, "agent", &reason).await;
                    self.finish_call(&call_id, CallStatus::Completed, None, true).await;
                }
                LiveEvent::Error(err) => {
                    live_err = Some(err);
                }
                LiveEvent::Ended => break,
            }
        }

        let still_same = self
            .active_call
            .lock()
            .await
            .as_ref()
            .is_some_and(|c| c.record.call_id == call_id);
        if still_same {
            let status = if live_err.is_some() {
                CallStatus::Failed
            } else {
                CallStatus::Completed
            };
            self.finish_call(&call_id, status, live_err, true).await;
        }
    }

    pub async fn handle_phone_mic_pcm(&self, samples: Vec<i16>) {
        let tx = {
            let guard = self.active_call.lock().await;
            guard.as_ref().and_then(|c| c.mic_tx.clone())
        };
        if let Some(tx) = tx {
            let _ = tx.try_send(samples);
        }
    }

    pub async fn handle_phone_decline(self: &Arc<Self>, call_id: &str) {
        self.finish_call(call_id, CallStatus::Declined, None, false)
            .await;
    }

    pub async fn handle_phone_hangup(self: &Arc<Self>, call_id: &str, reason: Option<&str>) {
        match HangupReason::from_wire(reason) {
            HangupReason::Redial10m => {
                self.finish_call_with_override(
                    call_id,
                    CallStatus::Completed,
                    None,
                    false,
                    Some(HangupReason::Redial10m),
                )
                .await;
            }
            HangupReason::Cancel => {
                self.finish_call_with_override(
                    call_id,
                    CallStatus::Cancelled,
                    None,
                    false,
                    Some(HangupReason::Cancel),
                )
                .await;
            }
            HangupReason::Normal => {
                let status = {
                    let guard = self.active_call.lock().await;
                    match guard.as_ref() {
                        Some(c)
                            if c.record.call_id == call_id
                                && c.record.status == CallStatus::Ringing =>
                        {
                            CallStatus::Declined
                        }
                        _ => CallStatus::Completed,
                    }
                };
                if status == CallStatus::Completed {
                    self.mark_ended_by(call_id, "user", "").await;
                }
                self.finish_call(call_id, status, None, false).await;
            }
        }
    }

    pub async fn hangup_call(self: &Arc<Self>, call_id: Option<&str>) -> Option<CallRecord> {
        let target_id = {
            let guard = self.active_call.lock().await;
            let active = guard.as_ref()?;
            if let Some(req_id) = call_id {
                if active.record.call_id != req_id {
                    return None;
                }
            }
            active.record.call_id.clone()
        };

        let status = {
            let guard = self.active_call.lock().await;
            match guard.as_ref() {
                Some(c) if c.record.status == CallStatus::Ringing => CallStatus::Cancelled,
                _ => CallStatus::Completed,
            }
        };

        self.finish_call(&target_id, status, None, true).await
    }

    async fn mark_ended_by(&self, call_id: &str, who: &str, reason: &str) {
        let mut guard = self.active_call.lock().await;
        let Some(active) = guard.as_mut() else {
            return;
        };
        if active.record.call_id != call_id {
            return;
        }
        active.record.ended_by = Some(who.to_string());
        if reason.trim().is_empty() {
            logger::log(format!("[{call_id}] call ended by {who}"));
        } else {
            logger::log(format!("[{call_id}] call ended by {who}: {}", reason.trim()));
        }
    }

    async fn append_transcript(&self, call_id: &str, speaker: &str, delta: &str) {
        let mut guard = self.active_call.lock().await;
        let Some(active) = guard.as_mut() else {
            return;
        };
        if active.record.call_id != call_id {
            return;
        }
        let now = now_ms();
        if let Some(last) = active.record.transcript.last_mut() {
            if last.speaker == speaker {
                last.text.push_str(delta);
                return;
            }
        }
        active.record.transcript.push(TranscriptEntry {
            speaker: speaker.to_string(),
            text: delta.to_string(),
            timestamp_ms: now,
        });
    }

    pub async fn finish_call(
        &self,
        call_id: &str,
        status: CallStatus,
        error: Option<String>,
        notify_phone: bool,
    ) -> Option<CallRecord> {
        self.finish_call_with_override(call_id, status, error, notify_phone, None)
            .await
    }

    async fn finish_call_with_override(
        &self,
        call_id: &str,
        status: CallStatus,
        error: Option<String>,
        notify_phone: bool,
        invalidation: Option<HangupReason>,
    ) -> Option<CallRecord> {
        let finalized = {
            let mut guard = self.active_call.lock().await;
            let Some(active) = guard.as_ref() else {
                return None;
            };
            if active.record.call_id != call_id {
                return None;
            }
            let mut active = guard.take().unwrap();
            if let Some(stop_tx) = active.stop_tx.take() {
                let _ = stop_tx.send(true);
            }
            active.mic_tx.take();
            active.cmd_tx.take();

            let ended = now_ms();
            active.record.status = status;
            active.record.ended_at_ms = Some(ended);
            active.record.duration_sec = active
                .record
                .answered_at_ms
                .map(|ans| ended.saturating_sub(ans) / 1000)
                .unwrap_or(0);
            if error.is_some() {
                active.record.error = error;
            }
            // Messages that never reached the voice agent: report them and reopen their requests.
            let undelivered: Vec<String> = active
                .record
                .agent_messages
                .iter()
                .filter(|m| m.delivery == Some(MessageDelivery::Pending))
                .map(|m| m.id.clone())
                .collect();
            for id in undelivered {
                fail_message(
                    &mut active.record,
                    &mut active.bridge,
                    &id,
                    "the call ended before the message reached the voice agent",
                );
            }
            if let Some((directive, tag)) = invalidation.and_then(HangupReason::invalidation) {
                active.record.transcript = vec![TranscriptEntry {
                    speaker: "user".to_string(),
                    text: directive.to_string(),
                    timestamp_ms: ended,
                }];
                // The user invalidated the call: the calling agent must not act on anything
                // from it, including requests made over the bridge.
                active.record.agent_messages.clear();
                active.record.invalidated = Some(tag.to_string());
            }
            active.record.transcript_text = format_transcript(&active.record);
            let record = active.record.clone();
            let _ = active.done_tx.send(Some(record.clone()));
            record
        };
        self.bridge_notify.notify_waiters();
        logger::log(format!(
            "[{call_id}] call finished: status={} ended_by={} duration={}s unanswered_requests={}{}",
            finalized.status.as_str(),
            finalized.ended_by.as_deref().unwrap_or("-"),
            finalized.duration_sec,
            unanswered_requests(&finalized).count(),
            finalized
                .error
                .as_deref()
                .map(|e| format!(" error={e}"))
                .unwrap_or_default()
        ));

        persist_call(&finalized);

        if notify_phone {
            self.send_call_ended_to_phone(call_id, status).await;
        }

        self.emit_audio_level(false, 0.0).await;
        if finalized.status == CallStatus::Failed {
            if let Some(err) = finalized.error.as_deref() {
                let window = self
                    .app_handle
                    .read()
                    .await
                    .as_ref()
                    .and_then(|app| app.get_webview_window("main"));
                if let Some(window) = window {
                    let _ = window.emit("clood://call-error", err);
                }
            }
        }
        self.emit_status().await;
        Some(finalized)
    }

    /// Tells the phone the call is over. The phone queue is shared with audio frames, so a
    /// network stall can fill it: wait (bounded) for room instead of dropping the message,
    /// which would leave the phone sitting in dead air.
    async fn send_call_ended_to_phone(&self, call_id: &str, status: CallStatus) {
        let msg = json!({
            "type": "call_ended",
            "call_id": call_id,
            "reason": status
        })
        .to_string();
        let Some(tx) = self.phone.lock().await.as_ref().map(|p| p.tx.clone()) else {
            return;
        };
        match tokio::time::timeout(CALL_ENDED_SEND_TIMEOUT, tx.send(PhoneOutbound::Text(msg))).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => logger::log(format!("[{call_id}] phone disconnected before call_ended could be sent")),
            Err(_) => logger::log(format!(
                "[{call_id}] phone queue still full after {} s; call_ended NOT delivered",
                CALL_ENDED_SEND_TIMEOUT.as_secs()
            )),
        }
    }

    pub async fn get_call(&self, call_id: &str) -> Option<CallRecord> {
        {
            let guard = self.active_call.lock().await;
            if let Some(active) = guard.as_ref() {
                if active.record.call_id == call_id {
                    let mut rec = active.record.clone();
                    rec.transcript_text = format_transcript(&rec);
                    return Some(rec);
                }
            }
        }
        load_persisted_call(call_id)
    }

    pub async fn wait_for_call(
        &self,
        call_id: &str,
        timeout_sec: u64,
    ) -> Result<CallRecord, String> {
        if let Some(existing) = load_persisted_call(call_id) {
            if existing.status.is_terminal() {
                return Ok(existing);
            }
        }

        let mut rx = {
            let waiters = self.finished_waiters.lock().await;
            waiters
                .get(call_id)
                .cloned()
                .ok_or_else(|| format!("Call not found: {call_id}"))?
        };

        if let Some(done) = rx.borrow().clone() {
            return Ok(done);
        }

        let wait_fut = async move {
            loop {
                if rx.changed().await.is_err() {
                    break;
                }
                if let Some(done) = rx.borrow().clone() {
                    return Ok(done);
                }
            }
            Err("Call waiter closed unexpectedly".to_string())
        };

        match tokio::time::timeout(Duration::from_secs(timeout_sec), wait_fut).await {
            Ok(res) => res,
            Err(_) => Err(format!("Timed out waiting for call {call_id}")),
        }
    }

    pub async fn list_calls(&self, limit: usize) -> Vec<CallRecord> {
        let mut items = load_all_persisted_calls();
        if let Some(active) = self.active_call.lock().await.as_ref() {
            let mut rec = active.record.clone();
            rec.transcript_text = format_transcript(&rec);
            items.retain(|c| c.call_id != rec.call_id);
            items.insert(0, rec);
        }
        items.truncate(limit);
        items
    }

    pub fn delete_call(&self, call_id: &str) -> Result<(), String> {
        let safe_id: String = call_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        let path = calls_dir().join(format!("{safe_id}.json"));
        if path.exists() {
            fs::remove_file(path).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    // --- In-call bridge between the voice agent and the calling agent -------------------

    /// The finalized record of a call that is no longer active (in memory or on disk).
    async fn finished_record(&self, call_id: &str) -> Option<CallRecord> {
        let in_memory = self
            .finished_waiters
            .lock()
            .await
            .get(call_id)
            .and_then(|rx| rx.borrow().clone());
        in_memory.or_else(|| load_persisted_call(call_id).filter(|c| c.status.is_terminal()))
    }

    /// Records a request from the voice agent (`ask_agent`) and wakes `/events` pollers.
    pub async fn add_agent_request(&self, call_id: &str, text: &str) -> Option<String> {
        let id = {
            let mut guard = self.active_call.lock().await;
            let active = guard.as_mut().filter(|a| a.record.call_id == call_id)?;
            let id = format!("req_{}", next_request_seq(&active.record));
            let now = now_ms();
            active.record.agent_messages.push(AgentMessage {
                direction: AgentMessageDirection::ToAgent,
                id: id.clone(),
                text: text.trim().to_string(),
                timestamp_ms: now,
                in_reply_to: None,
                answered: false,
                progress: false,
                delivery: None,
                delivery_error: None,
                reopened: false,
            });
            active.bridge.last_activity_ms.insert(id.clone(), now);
            id
        };
        logger::log(format!(
            "[{call_id}] voice agent request {id} for the calling agent: {}",
            truncate_chars(text.trim(), 300)
        ));
        self.bridge_notify.notify_waiters();
        self.emit_status().await;
        Some(id)
    }

    /// Long-poll for bridge requests (`GET /calls/{id}/events`).
    pub async fn poll_agent_events(
        &self,
        call_id: &str,
        timeout: Duration,
        after: Option<u64>,
    ) -> AgentEventsOutcome {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Register for wake-ups before looking, so a request added in between is not missed.
            let notified = self.bridge_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let timed_out = tokio::time::Instant::now() >= deadline;
            match self.collect_agent_events(call_id, after, timed_out).await {
                Some(AgentEventsOutcome::Live {
                    record,
                    requests,
                    next_after,
                    ending,
                    ..
                }) => {
                    if !requests.is_empty() || timed_out {
                        return AgentEventsOutcome::Live {
                            timed_out: requests.is_empty(),
                            record,
                            requests,
                            next_after,
                            ending,
                        };
                    }
                }
                Some(outcome) => return outcome,
                None => {}
            }

            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }

    /// One look at the bridge state. Requests returned while the call is live are marked
    /// delivered. Returns `None` when the call is live but there is nothing to deliver yet.
    async fn collect_agent_events(
        &self,
        call_id: &str,
        after: Option<u64>,
        force: bool,
    ) -> Option<AgentEventsOutcome> {
        {
            let mut guard = self.active_call.lock().await;
            if let Some(active) = guard.as_mut().filter(|a| a.record.call_id == call_id) {
                let requests = select_requests(&active.record, after);
                if requests.is_empty() && !force {
                    return None;
                }
                for r in &requests {
                    active.bridge.delivered.insert(r.request_id.clone());
                }
                let next_after = next_after(&active.record, after);
                let mut record = active.record.clone();
                record.transcript_text = format_transcript(&record);
                return Some(AgentEventsOutcome::Live {
                    record,
                    requests,
                    next_after,
                    timed_out: false,
                    ending: active.bridge.ending,
                });
            }
        }
        match self.finished_record(call_id).await {
            Some(record) => {
                let requests = unanswered_requests(&record).map(request_view).collect();
                let next_after = next_after(&record, after);
                Some(AgentEventsOutcome::Ended {
                    record,
                    requests,
                    next_after,
                })
            }
            None => Some(AgentEventsOutcome::NotFound),
        }
    }

    /// The voice agent handed off end_call: further messages can't be delivered (409 ending).
    async fn mark_bridge_ending(&self, call_id: &str) {
        let mut guard = self.active_call.lock().await;
        if let Some(active) = guard.as_mut().filter(|a| a.record.call_id == call_id) {
            active.bridge.ending = true;
        }
    }

    async fn mark_message_delivered(&self, call_id: &str, msg_id: &str) {
        let mut guard = self.active_call.lock().await;
        let Some(active) = guard.as_mut().filter(|a| a.record.call_id == call_id) else {
            return;
        };
        if let Some(m) = active
            .record
            .agent_messages
            .iter_mut()
            .find(|m| m.direction == AgentMessageDirection::ToCall && m.id == msg_id)
        {
            if m.delivery == Some(MessageDelivery::Pending) {
                m.delivery = Some(MessageDelivery::Delivered);
            }
        }
        active.bridge.progress_prev.remove(msg_id);
    }

    /// A message was dropped or rejected by the live session: record it and give its
    /// requests back to the calling agent (they show up again in `/events`).
    async fn mark_message_failed(&self, call_id: &str, msg_id: &str, reason: &str) {
        let reopened = {
            let mut guard = self.active_call.lock().await;
            let Some(active) = guard.as_mut().filter(|a| a.record.call_id == call_id) else {
                logger::log(format!("[{call_id}] {msg_id} not delivered ({reason}); the call had already ended"));
                return;
            };
            if let Some(ids) = msg_id.strip_prefix(NUDGE_ID_PREFIX) {
                for id in ids.split(',') {
                    active.bridge.nudged.remove(id);
                }
                logger::log(format!("[{call_id}] nudge for {ids} not delivered ({reason})"));
                return;
            }
            fail_message(&mut active.record, &mut active.bridge, msg_id, reason)
        };
        logger::log(format!(
            "[{call_id}] {msg_id} NOT delivered ({reason}){}",
            if reopened.is_empty() {
                String::new()
            } else {
                format!("; reopened {}", reopened.join(", "))
            }
        ));
        self.bridge_notify.notify_waiters();
        self.emit_status().await;
    }

    async fn add_call_warning(&self, call_id: &str, warning: String) {
        logger::log(format!("[{call_id}] warning: {warning}"));
        let mut guard = self.active_call.lock().await;
        if let Some(active) = guard.as_mut().filter(|a| a.record.call_id == call_id) {
            if !active.record.warnings.contains(&warning) {
                active.record.warnings.push(warning);
            }
        }
    }

    /// Sends a message from the calling agent into the live call (`POST /calls/{id}/messages`).
    pub async fn post_agent_message(
        &self,
        call_id: &str,
        text: &str,
        in_reply_to: Option<&str>,
        progress: bool,
    ) -> Result<PostedAgentMessage, PostAgentMessageError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(PostAgentMessageError::BadRequest("Message text is empty".to_string()));
        }
        let chars = text.chars().count();
        if chars > MAX_AGENT_MESSAGE_CHARS {
            return Err(PostAgentMessageError::BadRequest(format!(
                "Message too long ({chars} characters; the limit is {MAX_AGENT_MESSAGE_CHARS}). It is read aloud to the user on the phone, so shorten it to a brief spoken answer of a few sentences and send it again."
            )));
        }
        let in_reply_to = in_reply_to.map(str::trim).filter(|s| !s.is_empty());

        let mut guard = self.active_call.lock().await;
        let Some(active) = guard.as_mut().filter(|a| a.record.call_id == call_id) else {
            drop(guard);
            return Err(match self.finished_record(call_id).await {
                Some(record) => PostAgentMessageError::NotActive(record.status.as_str().to_string()),
                None => PostAgentMessageError::NotFound,
            });
        };
        if active.record.status != CallStatus::Active {
            return Err(PostAgentMessageError::NotActive(active.record.status.as_str().to_string()));
        }
        let cmd_tx = match active.cmd_tx.clone() {
            Some(tx) if !active.bridge.ending => tx,
            _ => return Err(PostAgentMessageError::NotActive("ending".to_string())),
        };

        let plan = plan_agent_message(&active.record, &active.bridge.delivered, in_reply_to, progress)
            .map_err(PostAgentMessageError::BadRequest)?;
        let content = frame_agent_message(&plan.quoted, text, progress);
        let message_id = format!("msg_{}", next_message_seq(&active.record));
        let kind = if progress {
            "progress note"
        } else if plan.quoted.is_empty() {
            "unsolicited message"
        } else {
            "answer"
        };
        match cmd_tx.try_send(LiveCommand::Commentary {
            id: message_id.clone(),
            content,
        }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => return Err(PostAgentMessageError::Busy),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(PostAgentMessageError::NotActive("ending".to_string()))
            }
        }

        let now = now_ms();
        for m in active.record.agent_messages.iter_mut() {
            if m.direction == AgentMessageDirection::ToAgent && plan.covers.contains(&m.id) {
                m.answered = true;
                m.reopened = false;
                m.delivery_error = None;
            }
        }
        active.record.agent_messages.push(AgentMessage {
            direction: AgentMessageDirection::ToCall,
            id: message_id.clone(),
            text: text.to_string(),
            timestamp_ms: now,
            in_reply_to: plan.in_reply_to.clone(),
            answered: false,
            progress,
            delivery: Some(MessageDelivery::Pending),
            delivery_error: None,
            reopened: false,
        });
        if !plan.covers.is_empty() {
            active.bridge.answered_by.insert(message_id.clone(), plan.covers.clone());
        }
        if progress {
            // A progress note resets the nudge clock of the request(s) it is about.
            let ids: Vec<String> = match in_reply_to {
                Some(id) => vec![id.to_string()],
                None => unanswered_requests(&active.record).map(|r| r.id.clone()).collect(),
            };
            let mut previous = Vec::new();
            for id in ids {
                let before = active.bridge.last_activity_ms.insert(id.clone(), now);
                previous.push((id, before));
            }
            active.bridge.progress_prev.insert(message_id.clone(), previous);
        }
        drop(guard);

        logger::log(format!(
            "[{call_id}] calling agent sent {message_id} ({kind}{}{}): {}",
            plan.in_reply_to
                .as_deref()
                .map(|id| format!(", in reply to {id}"))
                .unwrap_or_default(),
            if plan.answered.is_empty() {
                String::new()
            } else {
                format!(", answers {}", plan.answered.join(", "))
            },
            truncate_chars(text, 200)
        ));
        self.emit_status().await;
        Ok(PostedAgentMessage {
            message_id,
            answered: plan.answered,
        })
    }

    /// Injects one "the calling agent hasn't answered yet" nudge for requests that waited
    /// too long. Returns false once the call is no longer live (stops the ticker).
    async fn bridge_nudge_tick(&self, call_id: &str, now: u64) -> bool {
        let mut guard = self.active_call.lock().await;
        let Some(active) = guard.as_mut().filter(|a| a.record.call_id == call_id) else {
            return false;
        };
        if active.record.status != CallStatus::Active {
            return active.record.status == CallStatus::Ringing;
        }
        if active.bridge.ending {
            return false;
        }
        let Some(cmd_tx) = active.cmd_tx.clone() else {
            return false;
        };
        let nudge_after_ms = NUDGE_AFTER.as_millis() as u64;
        let overdue: Vec<AgentMessage> = unanswered_requests(&active.record)
            .filter(|r| !active.bridge.nudged.contains(&r.id))
            .filter(|r| {
                let since = active
                    .bridge
                    .last_activity_ms
                    .get(&r.id)
                    .copied()
                    .unwrap_or(r.timestamp_ms);
                now.saturating_sub(since) >= nudge_after_ms
            })
            .cloned()
            .collect();
        if overdue.is_empty() {
            return true;
        }
        let quoted: Vec<&AgentMessage> = overdue.iter().collect();
        let waited_sec = now.saturating_sub(overdue[0].timestamp_ms) / 1000;
        let content = frame_nudge(&quoted, waited_sec);
        let ids: Vec<String> = overdue.iter().map(|r| r.id.clone()).collect();
        let sent = cmd_tx
            .try_send(LiveCommand::Commentary {
                id: format!("{NUDGE_ID_PREFIX}{}", ids.join(",")),
                content,
            })
            .is_ok();
        // Only a queued nudge counts; otherwise the next tick tries again.
        if sent {
            for id in &ids {
                active.bridge.nudged.insert(id.clone());
            }
        }
        drop(guard);
        logger::log(format!(
            "[{call_id}] nudge{} for unanswered {} (waiting {waited_sec}s)",
            if sent { "" } else { " NOT sent" },
            ids.join(", ")
        ));
        true
    }
}

// --- Bridge helpers (pure) ---------------------------------------------------------------

/// Prefix of the command ids of "not answered yet" nudges (followed by the request ids).
const NUDGE_ID_PREFIX: &str = "nudge:";

/// Rejects requests that would make the call misbehave (400 for the HTTP API).
pub fn validate_start_request(req: &StartCallRequest) -> Result<(), String> {
    if let Some(opening) = req.opening_line.as_deref() {
        let chars = opening.trim().chars().count();
        if chars > MAX_OPENING_LINE_CHARS {
            return Err(format!(
                "opening_line is too long ({chars} characters; the limit is {MAX_OPENING_LINE_CHARS}). It is the first thing spoken on the call: keep it to one or two sentences and put the details in context."
            ));
        }
    }
    Ok(())
}

/// Marks a `to_call` message as not delivered and reopens the requests it answered (unless
/// another message that wasn't lost also answered them). Returns the reopened request ids.
fn fail_message(record: &mut CallRecord, bridge: &mut BridgeRuntime, msg_id: &str, reason: &str) -> Vec<String> {
    let Some(msg) = record
        .agent_messages
        .iter_mut()
        .find(|m| m.direction == AgentMessageDirection::ToCall && m.id == msg_id)
    else {
        return Vec::new();
    };
    // Only a message still in flight can fail (a delivered one stays delivered).
    if msg.delivery != Some(MessageDelivery::Pending) {
        return Vec::new();
    }
    msg.delivery = Some(MessageDelivery::Failed);
    msg.delivery_error = Some(reason.to_string());
    let answered = bridge.answered_by.remove(msg_id).unwrap_or_default();
    let still_answered: HashSet<&String> = bridge.answered_by.values().flatten().collect();
    let reopened: Vec<String> = answered
        .into_iter()
        .filter(|id| !still_answered.contains(id))
        .collect();
    for m in record.agent_messages.iter_mut() {
        if m.direction == AgentMessageDirection::ToAgent && reopened.contains(&m.id) {
            m.answered = false;
            m.reopened = true;
            m.delivery_error = Some(reason.to_string());
        }
    }
    // A progress note the user never heard must not postpone the "not answered yet" nudge.
    if let Some(previous) = bridge.progress_prev.remove(msg_id) {
        for (id, at) in previous {
            match at {
                Some(at) => bridge.last_activity_ms.insert(id, at),
                None => bridge.last_activity_ms.remove(&id),
            };
        }
    }
    reopened
}

/// `req_7` → 7 (falls back to 0 for unexpected ids).
fn request_seq(id: &str) -> u64 {
    id.strip_prefix("req_")
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

fn next_request_seq(record: &CallRecord) -> u64 {
    record
        .agent_messages
        .iter()
        .filter(|m| m.direction == AgentMessageDirection::ToAgent)
        .map(|m| request_seq(&m.id))
        .max()
        .unwrap_or(0)
        + 1
}

fn next_message_seq(record: &CallRecord) -> usize {
    record
        .agent_messages
        .iter()
        .filter(|m| m.direction == AgentMessageDirection::ToCall)
        .count()
        + 1
}

fn unanswered_requests(record: &CallRecord) -> impl Iterator<Item = &AgentMessage> {
    record
        .agent_messages
        .iter()
        .filter(|m| m.direction == AgentMessageDirection::ToAgent && !m.answered)
}

fn request_view(m: &AgentMessage) -> AgentRequestView {
    AgentRequestView {
        request_id: m.id.clone(),
        seq: request_seq(&m.id),
        text: m.text.clone(),
        timestamp_ms: m.timestamp_ms,
        answered: m.answered,
        reopened: m.reopened,
        delivery_error: if m.reopened { m.delivery_error.clone() } else { None },
    }
}

/// Without `after`: every unanswered request. With `after = N`: every request with seq > N.
fn select_requests(record: &CallRecord, after: Option<u64>) -> Vec<AgentRequestView> {
    record
        .agent_messages
        .iter()
        .filter(|m| m.direction == AgentMessageDirection::ToAgent)
        .filter(|m| match after {
            Some(n) => request_seq(&m.id) > n,
            None => !m.answered,
        })
        .map(request_view)
        .collect()
}

/// The highest request seq known (never below `after`), for the next `after=` poll.
fn next_after(record: &CallRecord, after: Option<u64>) -> u64 {
    record
        .agent_messages
        .iter()
        .filter(|m| m.direction == AgentMessageDirection::ToAgent)
        .map(|m| request_seq(&m.id))
        .chain(after)
        .max()
        .unwrap_or(0)
}

struct AgentMessagePlan {
    /// Requests this message newly marks answered (the API response's `answered`).
    answered: Vec<String>,
    /// Every request this message answers, including already-answered ones: if another
    /// answer to the same request is lost, this one still covers it.
    covers: Vec<String>,
    /// Requests quoted in the framing (what the message is about).
    quoted: Vec<AgentMessage>,
    in_reply_to: Option<String>,
}

/// Decides what a message from the calling agent answers (see the API contract).
fn plan_agent_message(
    record: &CallRecord,
    delivered: &HashSet<String>,
    in_reply_to: Option<&str>,
    progress: bool,
) -> Result<AgentMessagePlan, String> {
    if let Some(id) = in_reply_to {
        let Some(request) = record
            .agent_messages
            .iter()
            .find(|m| m.direction == AgentMessageDirection::ToAgent && m.id == id)
        else {
            return Err(format!("Unknown request id: {id}"));
        };
        let answered = if progress || request.answered {
            Vec::new()
        } else {
            vec![id.to_string()]
        };
        let covers = if progress { Vec::new() } else { vec![id.to_string()] };
        return Ok(AgentMessagePlan {
            answered,
            covers,
            quoted: vec![request.clone()],
            in_reply_to: Some(id.to_string()),
        });
    }
    if progress {
        return Ok(AgentMessagePlan {
            answered: Vec::new(),
            covers: Vec::new(),
            quoted: Vec::new(),
            in_reply_to: None,
        });
    }
    // No explicit target: answers the unanswered requests already delivered to the agent.
    let quoted: Vec<AgentMessage> = unanswered_requests(record)
        .filter(|r| delivered.contains(&r.id))
        .cloned()
        .collect();
    let answered: Vec<String> = quoted.iter().map(|r| r.id.clone()).collect();
    Ok(AgentMessagePlan {
        covers: answered.clone(),
        answered,
        in_reply_to: (quoted.len() == 1).then(|| quoted[0].id.clone()),
        quoted,
    })
}

fn quote_requests(requests: &[&AgentMessage]) -> String {
    let shown = requests.len().clamp(1, 3);
    let per_request = (MAX_QUOTED_REQUEST_CHARS / shown).max(60);
    let mut quoted = requests
        .iter()
        .take(shown)
        .map(|r| format!("\"{}\"", truncate_chars(r.text.trim(), per_request)))
        .collect::<Vec<_>>()
        .join("; ");
    if requests.len() > shown {
        quoted.push_str(&format!(" (and {} more)", requests.len() - shown));
    }
    quoted
}

/// Wraps a message from the calling agent so the voice model knows what it is.
pub(crate) fn frame_agent_message(quoted: &[AgentMessage], text: &str, progress: bool) -> String {
    let refs: Vec<&AgentMessage> = quoted.iter().collect();
    let plural = if refs.len() > 1 { "s" } else { "" };
    if progress {
        let about = if refs.is_empty() {
            String::new()
        } else {
            format!(" about the user's request{plural} {}", quote_requests(&refs))
        };
        return format!(
            "Progress note from the calling agent (the AI agent working on the user's computer){about}. It is still working on it; the final answer will come later.\nNote: {text}\n\nBriefly tell the user this update, in the user's language. Do not guess the final result."
        );
    }
    if refs.is_empty() {
        return format!(
            "Message from the calling agent (the AI agent working on the user's computer), not in reply to any request:\n{text}\n\nTell the user this now, naturally and in the user's language."
        );
    }
    format!(
        "Message from the calling agent (the AI agent working on the user's computer), answering the user's earlier request{plural} {}:\n{text}\n\nRelay this answer to the user now, naturally and in the user's language.",
        quote_requests(&refs)
    )
}

fn frame_nudge(requests: &[&AgentMessage], waited_sec: u64) -> String {
    let plural = if requests.len() > 1 { "s" } else { "" };
    format!(
        "Status note (not from the user): the calling agent has not answered the user's request{plural} {} yet (asked about {waited_sec} seconds ago). Briefly let the user know it is still pending and that you will pass the answer on as soon as it arrives. Do not guess the answer.",
        quote_requests(requests)
    )
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn format_transcript(record: &CallRecord) -> String {
    record
        .transcript
        .iter()
        .map(|e| {
            let label = if e.speaker == "agent" {
                record.caller_name.as_str()
            } else {
                "User"
            };
            format!("{label}: {}", e.text.trim())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn persist_call(record: &CallRecord) {
    let dir = calls_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join(format!("{}.json", record.call_id));
    if let Ok(json) = serde_json::to_string_pretty(record) {
        let _ = fs::write(path, json);
    }
}

fn load_persisted_call(call_id: &str) -> Option<CallRecord> {
    let safe_id: String = call_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let path = calls_dir().join(format!("{safe_id}.json"));
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn load_all_persisted_calls() -> Vec<CallRecord> {
    let dir = calls_dir();
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut list: Vec<CallRecord> = entries
        .flatten()
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
        .filter_map(|e| fs::read_to_string(e.path()).ok())
        .filter_map(|raw| serde_json::from_str::<CallRecord>(&raw).ok())
        .collect();
    list.sort_by(|a, b| b.started_at_ms.cmp(&a.started_at_ms));
    list
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Seeds an interactive call in the given state. Returns the live-command receiver
    /// (what would be injected into GPT Live) and the done watcher.
    pub(crate) async fn seed_call(
        state: &Arc<AppState>,
        call_id: &str,
        status: CallStatus,
    ) -> (mpsc::Receiver<LiveCommand>, watch::Receiver<Option<CallRecord>>) {
        let (done_tx, done_rx) = watch::channel(None);
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let record = CallRecord {
            call_id: call_id.to_string(),
            caller_name: "Clood".to_string(),
            status,
            context: "Test context".to_string(),
            started_at_ms: 1_000,
            answered_at_ms: (status == CallStatus::Active).then_some(2_000),
            ended_at_ms: None,
            duration_sec: 0,
            transcript: vec![TranscriptEntry {
                speaker: "agent".to_string(),
                text: "Hi, quick question about the deploy.".to_string(),
                timestamp_ms: 2_500,
            }],
            transcript_text: String::new(),
            error: None,
            ended_by: None,
            interactive: true,
            agent_messages: Vec::new(),
            warnings: Vec::new(),
            invalidated: None,
        };
        *state.active_call.lock().await = Some(ActiveCallRuntime {
            record,
            voice: "marin".to_string(),
            codec: AudioCodec::Adpcm24k,
            instructions: String::new(),
            opening_commentary: String::new(),
            allow_end_call: true,
            max_duration_sec: 600,
            mic_tx: None,
            cmd_tx: (status == CallStatus::Active).then_some(cmd_tx),
            stop_tx: None,
            done_tx,
            bridge: BridgeRuntime::default(),
        });
        state
            .finished_waiters
            .lock()
            .await
            .insert(call_id.to_string(), done_rx.clone());
        (cmd_rx, done_rx)
    }

    impl AppState {
        pub(crate) async fn run_live_event_bridge_for_test(
            self: Arc<Self>,
            call_id: String,
            event_rx: mpsc::Receiver<LiveEvent>,
        ) {
            self.run_live_event_bridge(call_id, event_rx).await;
        }
    }

    /// What the live session reports when a message was dropped or rejected.
    pub(crate) async fn fail_message_for_test(state: &Arc<AppState>, call_id: &str, msg_id: &str, reason: &str) {
        state.mark_message_failed(call_id, msg_id, reason).await;
    }

    /// What the live session reports when the voice agent handed off end_call.
    pub(crate) async fn mark_ending_for_test(state: &Arc<AppState>, call_id: &str) {
        state.mark_bridge_ending(call_id).await;
    }

    /// Simulates GPT Live acknowledging every message injected so far.
    pub(crate) async fn ack_all_messages(state: &Arc<AppState>, call_id: &str) {
        let ids: Vec<String> = state
            .get_call(call_id)
            .await
            .map(|r| {
                r.agent_messages
                    .iter()
                    .filter(|m| m.delivery == Some(MessageDelivery::Pending))
                    .map(|m| m.id.clone())
                    .collect()
            })
            .unwrap_or_default();
        for id in ids {
            state.mark_message_delivered(call_id, &id).await;
        }
    }

    /// Forgets the in-memory finished record so lookups must go to disk (app restart).
    pub(crate) async fn forget_waiter(state: &Arc<AppState>, call_id: &str) {
        state.finished_waiters.lock().await.remove(call_id);
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    async fn seed_active_call(state: &Arc<AppState>, call_id: &str) -> watch::Receiver<Option<CallRecord>> {
        let (done_tx, done_rx) = watch::channel(None);
        let record = CallRecord {
            call_id: call_id.to_string(),
            caller_name: "Clood".to_string(),
            status: CallStatus::Active,
            context: "Test context".to_string(),
            started_at_ms: 1_000,
            answered_at_ms: Some(2_000),
            ended_at_ms: None,
            duration_sec: 0,
            transcript: vec![
                TranscriptEntry {
                    speaker: "agent".to_string(),
                    text: "Should I deploy now?".to_string(),
                    timestamp_ms: 2_500,
                },
                TranscriptEntry {
                    speaker: "user".to_string(),
                    text: "Wait, hold on, let me think.".to_string(),
                    timestamp_ms: 3_000,
                },
            ],
            transcript_text: String::new(),
            error: None,
            ended_by: None,
            interactive: false,
            agent_messages: Vec::new(),
            warnings: Vec::new(),
            invalidated: None,
        };
        *state.active_call.lock().await = Some(ActiveCallRuntime {
            record,
            voice: "marin".to_string(),
            codec: AudioCodec::Adpcm24k,
            instructions: String::new(),
            opening_commentary: String::new(),
            allow_end_call: true,
            max_duration_sec: 600,
            mic_tx: None,
            cmd_tx: None,
            stop_tx: None,
            done_tx,
            bridge: BridgeRuntime::default(),
        });
        state
            .finished_waiters
            .lock()
            .await
            .insert(call_id.to_string(), done_rx.clone());
        done_rx
    }

    #[test]
    fn hangup_reason_parses_wire_values() {
        assert_eq!(HangupReason::from_wire(None), HangupReason::Normal);
        assert_eq!(HangupReason::from_wire(Some("")), HangupReason::Normal);
        assert_eq!(HangupReason::from_wire(Some("other")), HangupReason::Normal);
        assert_eq!(HangupReason::from_wire(Some("redial_10m")), HangupReason::Redial10m);
        assert_eq!(HangupReason::from_wire(Some("cancel")), HangupReason::Cancel);
    }

    #[tokio::test]
    async fn redial_10m_hangup_discards_transcript_and_sends_redial_directive() {
        let state = AppState::new();
        let call_id = format!("test_redial_{}", Uuid::new_v4().simple());
        let rx = seed_active_call(&state, &call_id).await;

        state.handle_phone_hangup(&call_id, Some("redial_10m")).await;

        let finalized = rx.borrow().clone().expect("finalized call record");
        let _ = state.delete_call(&call_id);

        assert_eq!(finalized.status, CallStatus::Completed);
        assert_eq!(finalized.transcript.len(), 1);
        assert_eq!(finalized.transcript[0].speaker, "user");
        assert_eq!(finalized.transcript[0].text, REDIAL_10M_DIRECTIVE);
        assert!(!finalized.transcript_text.contains("Should I deploy now?"));
        assert!(!finalized.transcript_text.contains("Wait, hold on"));
        assert!(finalized.transcript_text.contains("10 minutes"));
    }

    #[tokio::test]
    async fn cancel_hangup_discards_transcript_and_marks_cancelled() {
        let state = AppState::new();
        let call_id = format!("test_cancel_{}", Uuid::new_v4().simple());
        let rx = seed_active_call(&state, &call_id).await;

        state.handle_phone_hangup(&call_id, Some("cancel")).await;

        let finalized = rx.borrow().clone().expect("finalized call record");
        let _ = state.delete_call(&call_id);

        assert_eq!(finalized.status, CallStatus::Cancelled);
        assert_eq!(finalized.transcript.len(), 1);
        assert_eq!(finalized.transcript[0].speaker, "user");
        assert_eq!(finalized.transcript[0].text, CANCEL_CALL_DIRECTIVE);
        assert!(!finalized.transcript_text.contains("Should I deploy now?"));
        assert!(!finalized.transcript_text.contains("Wait, hold on"));
        assert!(finalized.transcript_text.contains("cancel"));
    }

    #[tokio::test]
    async fn normal_hangup_preserves_transcript() {
        let state = AppState::new();
        let call_id = format!("test_normal_{}", Uuid::new_v4().simple());
        let rx = seed_active_call(&state, &call_id).await;

        state.handle_phone_hangup(&call_id, None).await;

        let finalized = rx.borrow().clone().expect("finalized call record");
        let _ = state.delete_call(&call_id);

        assert_eq!(finalized.status, CallStatus::Completed);
        assert_eq!(finalized.ended_by.as_deref(), Some("user"));
        assert_eq!(finalized.transcript.len(), 2);
        assert!(finalized.transcript_text.contains("Should I deploy now?"));
        assert!(finalized.transcript_text.contains("Wait, hold on, let me think."));
    }

    #[tokio::test]
    async fn agent_hangup_marks_call_ended_by_agent_and_keeps_transcript() {
        let state = AppState::new();
        let call_id = format!("test_agent_{}", Uuid::new_v4().simple());
        let rx = seed_active_call(&state, &call_id).await;

        state.mark_ended_by(&call_id, "agent", "user agreed").await;
        state
            .finish_call(&call_id, CallStatus::Completed, None, true)
            .await;

        let finalized = rx.borrow().clone().expect("finalized call record");
        let _ = state.delete_call(&call_id);

        assert_eq!(finalized.status, CallStatus::Completed);
        assert_eq!(finalized.ended_by.as_deref(), Some("agent"));
        assert_eq!(finalized.transcript.len(), 2);
        assert!(finalized.error.is_none());
    }

    fn test_call_id(prefix: &str) -> String {
        format!("test_{prefix}_{}", Uuid::new_v4().simple())
    }

    fn commentary(cmd: LiveCommand) -> String {
        let LiveCommand::Commentary { content, .. } = cmd;
        content
    }

    fn command_id(cmd: &LiveCommand) -> String {
        let LiveCommand::Commentary { id, .. } = cmd;
        id.clone()
    }

    async fn deliver(state: &Arc<AppState>, call_id: &str) -> Vec<String> {
        match state.poll_agent_events(call_id, Duration::from_millis(50), None).await {
            AgentEventsOutcome::Live { requests, .. } => requests.into_iter().map(|r| r.request_id).collect(),
            _ => panic!("call should be live"),
        }
    }

    #[test]
    fn old_records_without_bridge_fields_still_load() {
        let raw = r#"{"call_id":"call_old","caller_name":"Clood","status":"completed","context":"",
            "started_at_ms":1,"answered_at_ms":2,"ended_at_ms":3,"duration_sec":0,
            "transcript":[],"transcript_text":"","error":null}"#;
        let rec: CallRecord = serde_json::from_str(raw).unwrap();
        assert!(!rec.interactive);
        assert!(rec.agent_messages.is_empty());
        let json = serde_json::to_value(&rec).unwrap();
        assert_eq!(json["agent_messages"], json!([]));
    }

    #[test]
    fn agent_message_serializes_to_contract_shape() {
        let m = AgentMessage {
            direction: AgentMessageDirection::ToAgent,
            id: "req_1".into(),
            text: "x".into(),
            timestamp_ms: 5,
            in_reply_to: None,
            answered: true,
            progress: false,
            delivery: None,
            delivery_error: None,
            reopened: false,
        };
        assert_eq!(
            serde_json::to_value(&m).unwrap(),
            json!({"direction": "to_agent", "id": "req_1", "text": "x", "timestamp_ms": 5, "in_reply_to": null, "answered": true, "progress": false})
        );
    }

    #[test]
    fn framing_identifies_the_kind_of_message() {
        let req = AgentMessage {
            direction: AgentMessageDirection::ToAgent,
            id: "req_1".into(),
            text: "Is the recording in the new folder complete?".into(),
            timestamp_ms: 1,
            in_reply_to: None,
            answered: false,
            progress: false,
            delivery: None,
            delivery_error: None,
            reopened: false,
        };
        let answer = frame_agent_message(std::slice::from_ref(&req), "Yes, 42 minutes.", false);
        assert!(answer.contains("answering the user's earlier request \"Is the recording in the new folder complete?\""));
        assert!(answer.contains("Yes, 42 minutes."));
        let progress = frame_agent_message(std::slice::from_ref(&req), "Checking now.", true);
        assert!(progress.starts_with("Progress note"));
        assert!(progress.contains("the final answer will come later"));
        assert!(progress.contains("Is the recording"));
        let unsolicited = frame_agent_message(&[], "The build passed.", false);
        assert!(unsolicited.contains("not in reply to any request"));
        // Worst-case size stays far below the 500-token commentary limit.
        let long_req = AgentMessage { text: "é".repeat(2000), ..req.clone() };
        let reqs = vec![long_req.clone(), long_req.clone(), long_req.clone(), long_req];
        let framed = frame_agent_message(&reqs, &"ã".repeat(MAX_AGENT_MESSAGE_CHARS), false);
        assert!(framed.chars().count() < MAX_AGENT_MESSAGE_CHARS + MAX_QUOTED_REQUEST_CHARS + 350, "{}", framed.chars().count());
    }

    #[tokio::test]
    async fn bridge_request_answer_flow() {
        let state = AppState::new();
        let call_id = test_call_id("bridge");
        let (mut cmd_rx, _done) = seed_call(&state, &call_id, CallStatus::Active).await;

        assert_eq!(state.add_agent_request(&call_id, " Check the folder ").await.as_deref(), Some("req_1"));
        assert_eq!(state.add_agent_request(&call_id, "Run the tests").await.as_deref(), Some("req_2"));
        assert_eq!(state.add_agent_request("other_call", "x").await, None);

        // Without after: unanswered requests, redelivered until answered.
        assert_eq!(deliver(&state, &call_id).await, vec!["req_1", "req_2"]);
        assert_eq!(deliver(&state, &call_id).await, vec!["req_1", "req_2"]);

        // Explicit answer.
        let posted = state.post_agent_message(&call_id, "It is complete.", Some("req_1"), false).await.unwrap();
        assert_eq!(posted, PostedAgentMessage { message_id: "msg_1".into(), answered: vec!["req_1".into()] });
        let content = commentary(cmd_rx.try_recv().unwrap());
        assert!(content.contains("\"Check the folder\""));
        assert!(content.contains("It is complete."));
        assert_eq!(deliver(&state, &call_id).await, vec!["req_2"]);

        // Already answered: fine, nothing newly answered.
        let again = state.post_agent_message(&call_id, "Still complete.", Some("req_1"), false).await.unwrap();
        assert!(again.answered.is_empty());
        assert_eq!(again.message_id, "msg_2");
        cmd_rx.try_recv().unwrap();

        // Unknown id.
        assert_eq!(
            state.post_agent_message(&call_id, "x", Some("req_9"), false).await,
            Err(PostAgentMessageError::BadRequest("Unknown request id: req_9".into()))
        );

        // Progress: nothing answered, request stays pending.
        let progress = state.post_agent_message(&call_id, "Tests are running.", Some("req_2"), true).await.unwrap();
        assert!(progress.answered.is_empty());
        assert!(commentary(cmd_rx.try_recv().unwrap()).starts_with("Progress note"));
        assert_eq!(deliver(&state, &call_id).await, vec!["req_2"]);

        // A request made after the last poll is not answered implicitly.
        state.add_agent_request(&call_id, "Also check the logs").await;
        let implicit = state.post_agent_message(&call_id, "All tests pass.", None, false).await.unwrap();
        assert_eq!(implicit.answered, vec!["req_2"]);
        assert!(commentary(cmd_rx.try_recv().unwrap()).contains("\"Run the tests\""));
        assert_eq!(deliver(&state, &call_id).await, vec!["req_3"]);

        // With after: everything newer, answered or not.
        match state.poll_agent_events(&call_id, Duration::from_millis(50), Some(1)).await {
            AgentEventsOutcome::Live { requests, next_after, timed_out, .. } => {
                let ids: Vec<_> = requests.iter().map(|r| (r.request_id.as_str(), r.answered)).collect();
                assert_eq!(ids, vec![("req_2", true), ("req_3", false)]);
                assert_eq!(next_after, 3);
                assert!(!timed_out);
            }
            _ => panic!("live"),
        }

        // Implicit reply with nothing delivered-and-pending is unsolicited... after delivering req_3 it answers it.
        let posted = state.post_agent_message(&call_id, "Logs are clean.", None, false).await.unwrap();
        assert_eq!(posted.answered, vec!["req_3"]);
        cmd_rx.try_recv().unwrap();
        let unsolicited = state.post_agent_message(&call_id, "FYI the deploy finished.", None, false).await.unwrap();
        assert!(unsolicited.answered.is_empty());
        assert!(commentary(cmd_rx.try_recv().unwrap()).contains("not in reply to any request"));

        // Validation.
        assert!(matches!(state.post_agent_message(&call_id, "   ", None, false).await, Err(PostAgentMessageError::BadRequest(_))));
        let too_long = "a".repeat(MAX_AGENT_MESSAGE_CHARS + 1);
        match state.post_agent_message(&call_id, &too_long, None, false).await {
            Err(PostAgentMessageError::BadRequest(msg)) => assert!(msg.contains("shorten")),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            state.post_agent_message("call_unknown_xyz", "hi", None, false).await,
            Err(PostAgentMessageError::NotFound)
        );

        // The record keeps the chronological log.
        let rec = state.get_call(&call_id).await.unwrap();
        let log: Vec<_> = rec.agent_messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(log, vec!["req_1", "req_2", "msg_1", "msg_2", "msg_3", "req_3", "msg_4", "msg_5", "msg_6"]);
        assert!(rec.agent_messages.iter().find(|m| m.id == "msg_3").unwrap().progress);
        assert_eq!(rec.agent_messages.iter().find(|m| m.id == "msg_4").unwrap().in_reply_to.as_deref(), Some("req_2"));

        state.finish_call(&call_id, CallStatus::Completed, None, false).await;
        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn bridge_rejects_messages_when_not_active() {
        let state = AppState::new();
        let call_id = test_call_id("ringing");
        let _keep = seed_call(&state, &call_id, CallStatus::Ringing).await;
        assert_eq!(
            state.post_agent_message(&call_id, "hi", None, false).await,
            Err(PostAgentMessageError::NotActive("ringing".into()))
        );
        state.finish_call(&call_id, CallStatus::Missed, None, false).await;
        assert_eq!(
            state.post_agent_message(&call_id, "hi", None, false).await,
            Err(PostAgentMessageError::NotActive("missed".into()))
        );
        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn long_poll_wakes_on_request_and_times_out_otherwise() {
        let state = AppState::new();
        let call_id = test_call_id("poll");
        let _keep = seed_call(&state, &call_id, CallStatus::Active).await;

        let started = tokio::time::Instant::now();
        match state.poll_agent_events(&call_id, Duration::from_millis(400), None).await {
            AgentEventsOutcome::Live { requests, timed_out, .. } => {
                assert!(requests.is_empty());
                assert!(timed_out);
            }
            _ => panic!("live"),
        }
        assert!(started.elapsed() >= Duration::from_millis(390));

        let adder = Arc::clone(&state);
        let adder_id = call_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            adder.add_agent_request(&adder_id, "Wake up").await;
        });
        let started = tokio::time::Instant::now();
        match state.poll_agent_events(&call_id, Duration::from_secs(10), None).await {
            AgentEventsOutcome::Live { requests, timed_out, .. } => {
                assert_eq!(requests.len(), 1);
                assert!(!timed_out);
            }
            _ => panic!("live"),
        }
        assert!(started.elapsed() < Duration::from_secs(2));

        // Call end wakes a waiting poll with the terminal payload and the unanswered request.
        let finisher = Arc::clone(&state);
        let finish_id = call_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            finisher.finish_call(&finish_id, CallStatus::Completed, None, false).await;
        });
        let started = tokio::time::Instant::now();
        match state.poll_agent_events(&call_id, Duration::from_secs(10), Some(1)).await {
            AgentEventsOutcome::Ended { record, requests, next_after } => {
                assert_eq!(record.status, CallStatus::Completed);
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].request_id, "req_1");
                assert_eq!(next_after, 1);
            }
            _ => panic!("ended"),
        }
        assert!(started.elapsed() < Duration::from_secs(2));

        // Persisted (after an app restart).
        forget_waiter(&state, &call_id).await;
        match state.poll_agent_events(&call_id, Duration::from_secs(10), None).await {
            AgentEventsOutcome::Ended { record, requests, .. } => {
                assert_eq!(record.call_id, call_id);
                assert_eq!(requests.len(), 1);
            }
            _ => panic!("ended from disk"),
        }
        let _ = state.delete_call(&call_id);
        assert!(matches!(
            state.poll_agent_events(&call_id, Duration::from_secs(10), None).await,
            AgentEventsOutcome::NotFound
        ));
    }

    #[tokio::test]
    async fn cancel_override_discards_bridge_messages() {
        let state = AppState::new();
        let call_id = test_call_id("cancel_bridge");
        let _keep = seed_call(&state, &call_id, CallStatus::Active).await;
        state.add_agent_request(&call_id, "Delete the branch").await;
        state.handle_phone_hangup(&call_id, Some("cancel")).await;
        match state.poll_agent_events(&call_id, Duration::from_secs(1), None).await {
            AgentEventsOutcome::Ended { record, requests, .. } => {
                assert!(requests.is_empty());
                assert!(record.agent_messages.is_empty());
                assert_eq!(record.status, CallStatus::Cancelled);
            }
            _ => panic!("ended"),
        }
        let _ = state.delete_call(&call_id);
    }

    fn delivery_of(rec: &CallRecord, id: &str) -> (Option<MessageDelivery>, Option<String>) {
        let m = rec.agent_messages.iter().find(|m| m.id == id).unwrap();
        (m.delivery, m.delivery_error.clone())
    }

    fn is_answered(rec: &CallRecord, id: &str) -> bool {
        rec.agent_messages.iter().find(|m| m.id == id).unwrap().answered
    }

    #[tokio::test]
    async fn undelivered_answers_reopen_their_requests() {
        let state = AppState::new();
        let call_id = test_call_id("delivery");
        let (mut cmd_rx, done) = seed_call(&state, &call_id, CallStatus::Active).await;
        state.add_agent_request(&call_id, "Check the folder").await;
        state.add_agent_request(&call_id, "Run the tests").await;
        deliver(&state, &call_id).await;

        state.post_agent_message(&call_id, "Folder is fine.", Some("req_1"), false).await.unwrap();
        assert_eq!(command_id(&cmd_rx.try_recv().unwrap()), "msg_1");
        let rec = state.get_call(&call_id).await.unwrap();
        assert_eq!(delivery_of(&rec, "msg_1").0, Some(MessageDelivery::Pending));
        assert!(is_answered(&rec, "req_1"));

        // The live session reports it was rejected: the request goes back to the agent.
        state.mark_message_failed(&call_id, "msg_1", "content exceeds 500 tokens").await;
        let rec = state.get_call(&call_id).await.unwrap();
        assert_eq!(
            delivery_of(&rec, "msg_1"),
            (Some(MessageDelivery::Failed), Some("content exceeds 500 tokens".into()))
        );
        assert!(!is_answered(&rec, "req_1"));
        assert_eq!(deliver(&state, &call_id).await, vec!["req_1", "req_2"]);

        // Delivered (acknowledged) messages stay delivered.
        state.post_agent_message(&call_id, "Folder is fine.", Some("req_1"), false).await.unwrap();
        cmd_rx.try_recv().unwrap();
        state.mark_message_delivered(&call_id, "msg_2").await;
        // Still pending at the end of the call: failed, request reopened.
        state.post_agent_message(&call_id, "Tests pass.", Some("req_2"), false).await.unwrap();
        cmd_rx.try_recv().unwrap();
        state.finish_call(&call_id, CallStatus::Completed, None, false).await;
        let rec = done.borrow().clone().unwrap();
        assert_eq!(delivery_of(&rec, "msg_2").0, Some(MessageDelivery::Delivered));
        assert!(is_answered(&rec, "req_1"));
        assert_eq!(delivery_of(&rec, "msg_3").0, Some(MessageDelivery::Failed));
        assert!(delivery_of(&rec, "msg_3").1.unwrap().contains("call ended"));
        assert!(!is_answered(&rec, "req_2"));
        let unanswered: Vec<_> = unanswered_requests(&rec).map(|r| r.id.as_str()).collect();
        assert_eq!(unanswered, vec!["req_2"]);
        let _ = state.delete_call(&call_id);
    }

    #[test]
    fn failing_one_of_two_answers_keeps_the_request_answered() {
        let mut rec: CallRecord = serde_json::from_value(json!({
            "call_id": "c", "caller_name": "C", "status": "active", "context": "", "started_at_ms": 0,
            "answered_at_ms": 0, "ended_at_ms": null, "duration_sec": 0, "transcript": [],
            "transcript_text": "", "error": null,
            "agent_messages": [
                {"direction": "to_agent", "id": "req_1", "text": "x", "timestamp_ms": 0, "answered": true},
                {"direction": "to_call", "id": "msg_1", "text": "a", "timestamp_ms": 0, "in_reply_to": "req_1", "delivery": "delivered"},
                {"direction": "to_call", "id": "msg_2", "text": "b", "timestamp_ms": 0, "in_reply_to": "req_1", "delivery": "pending"}
            ]
        }))
        .unwrap();
        let mut bridge = BridgeRuntime::default();
        bridge.answered_by.insert("msg_1".into(), vec!["req_1".into()]);
        bridge.answered_by.insert("msg_2".into(), vec!["req_1".into()]);
        assert!(fail_message(&mut rec, &mut bridge, "msg_2", "x").is_empty());
        assert!(rec.agent_messages[0].answered);
        // Failing twice is a no-op.
        assert!(fail_message(&mut rec, &mut bridge, "msg_2", "y").is_empty());
        assert_eq!(rec.agent_messages[2].delivery_error.as_deref(), Some("x"));
    }

    #[tokio::test]
    async fn pending_hangup_makes_the_call_ending() {
        let state = AppState::new();
        let call_id = test_call_id("ending");
        let (_cmd_rx, _done) = seed_call(&state, &call_id, CallStatus::Active).await;
        state.add_agent_request(&call_id, "Check the folder").await;
        state.mark_bridge_ending(&call_id).await;
        assert_eq!(
            state.post_agent_message(&call_id, "hi", None, false).await,
            Err(PostAgentMessageError::NotActive("ending".into()))
        );
        assert!(!state.bridge_nudge_tick(&call_id, now_ms() + 3_600_000).await);
        state.finish_call(&call_id, CallStatus::Completed, None, false).await;
        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn bridge_nudge_counts_only_when_queued() {
        let state = AppState::new();
        let call_id = test_call_id("nudge_full");
        let (mut cmd_rx, _done) = seed_call(&state, &call_id, CallStatus::Active).await;
        state.add_agent_request(&call_id, "Check the folder").await;
        let late = now_ms() + NUDGE_AFTER.as_millis() as u64 + 1000;
        // Fill the command queue: the nudge can't be queued, so it isn't counted.
        let tx = state.active_call.lock().await.as_ref().unwrap().cmd_tx.clone().unwrap();
        while tx.try_send(LiveCommand::Commentary { id: "filler".into(), content: String::new() }).is_ok() {}
        assert!(state.bridge_nudge_tick(&call_id, late).await);
        while cmd_rx.try_recv().is_ok() {}
        assert!(state.bridge_nudge_tick(&call_id, late).await);
        let nudge = cmd_rx.try_recv().unwrap();
        assert_eq!(command_id(&nudge), format!("{NUDGE_ID_PREFIX}req_1"));
        // The session reports the nudge undelivered: it may be retried.
        state.mark_message_failed(&call_id, &command_id(&nudge), "the call is ending").await;
        assert!(state.bridge_nudge_tick(&call_id, late).await);
        assert!(cmd_rx.try_recv().is_ok());
        assert!(state.bridge_nudge_tick(&call_id, late).await);
        assert!(cmd_rx.try_recv().is_err(), "only once when delivered");
        state.finish_call(&call_id, CallStatus::Completed, None, false).await;
        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn invalidation_is_recorded() {
        for (reason, tag) in [("redial_10m", "redial_10m"), ("cancel", "cancel")] {
            let state = AppState::new();
            let call_id = test_call_id("invalidated");
            let (_cmd_rx, done) = seed_call(&state, &call_id, CallStatus::Active).await;
            state.handle_phone_hangup(&call_id, Some(reason)).await;
            assert_eq!(done.borrow().as_ref().unwrap().invalidated.as_deref(), Some(tag));
            let _ = state.delete_call(&call_id);
        }
        let state = AppState::new();
        let call_id = test_call_id("not_invalidated");
        let (_cmd_rx, done) = seed_call(&state, &call_id, CallStatus::Active).await;
        state.handle_phone_hangup(&call_id, None).await;
        let rec = done.borrow().clone().unwrap();
        assert!(rec.invalidated.is_none());
        let json = serde_json::to_value(&rec).unwrap();
        assert!(json.get("invalidated").is_none() && json.get("warnings").is_none());
        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn live_event_bridge_applies_events_and_hangs_up_the_phone() {
        let state = AppState::new();
        let call_id = test_call_id("event_bridge");
        let (_cmd_rx, done) = seed_call(&state, &call_id, CallStatus::Active).await;
        let (phone_tx, mut phone_rx) = mpsc::channel(8);
        *state.phone.lock().await = Some(ConnectedPhone {
            conn_id: "c".into(),
            device_name: "Phone".into(),
            tx: phone_tx,
        });
        let (event_tx, event_rx) = mpsc::channel(16);
        let bridge = tokio::spawn(Arc::clone(&state).run_live_event_bridge(call_id.clone(), event_rx));
        event_tx.send(LiveEvent::AgentRequest { text: "Check it".into() }).await.unwrap();
        event_tx.send(LiveEvent::Warning("tools rejected".into())).await.unwrap();
        event_tx.send(LiveEvent::Warning("tools rejected".into())).await.unwrap();
        event_tx.send(LiveEvent::HangupPending).await.unwrap();
        event_tx.send(LiveEvent::AgentHangup { reason: "end_call tool: done".into() }).await.unwrap();
        // The phone is told right away, before the live session finished closing.
        let msg = tokio::time::timeout(Duration::from_secs(2), phone_rx.recv()).await.unwrap().unwrap();
        let PhoneOutbound::Text(text) = msg else { panic!("expected text") };
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["type"], "call_ended");
        assert_eq!(v["call_id"], call_id.as_str());
        let rec = done.borrow().clone().unwrap();
        assert_eq!(rec.status, CallStatus::Completed);
        assert_eq!(rec.ended_by.as_deref(), Some("agent"));
        assert_eq!(rec.warnings, vec!["tools rejected".to_string()]);
        assert_eq!(rec.agent_messages.len(), 1);
        // A request arriving after the end is logged, not recorded; Ended finishes the loop.
        event_tx.send(LiveEvent::AgentRequest { text: "too late".into() }).await.unwrap();
        event_tx.send(LiveEvent::Ended).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), bridge).await.unwrap().unwrap();
        *state.phone.lock().await = None;
        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn call_ended_waits_for_room_in_a_full_phone_queue() {
        let state = AppState::new();
        let call_id = test_call_id("full_queue");
        let _keep = seed_call(&state, &call_id, CallStatus::Active).await;
        let (phone_tx, mut phone_rx) = mpsc::channel(2);
        phone_tx.try_send(PhoneOutbound::Binary(vec![1])).unwrap();
        phone_tx.try_send(PhoneOutbound::Binary(vec![2])).unwrap();
        *state.phone.lock().await = Some(ConnectedPhone {
            conn_id: "c".into(),
            device_name: "Phone".into(),
            tx: phone_tx,
        });
        // The network stall clears after 300 ms.
        let reader = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut got = Vec::new();
            while let Ok(Some(m)) = tokio::time::timeout(Duration::from_secs(2), phone_rx.recv()).await {
                got.push(m);
                if got.len() == 3 {
                    break;
                }
            }
            got
        });
        state.finish_call(&call_id, CallStatus::Completed, None, true).await;
        let got = reader.await.unwrap();
        assert!(matches!(got.last(), Some(PhoneOutbound::Text(t)) if t.contains("call_ended")));
        *state.phone.lock().await = None;
        let _ = state.delete_call(&call_id);
    }

    #[test]
    fn opening_line_is_bounded() {
        let mut req: StartCallRequest = serde_json::from_value(json!({"context": "x"})).unwrap();
        assert!(validate_start_request(&req).is_ok());
        req.opening_line = Some("ã".repeat(MAX_OPENING_LINE_CHARS));
        assert!(validate_start_request(&req).is_ok());
        req.opening_line = Some("ã".repeat(MAX_OPENING_LINE_CHARS + 1));
        assert!(validate_start_request(&req).unwrap_err().contains("opening_line is too long"));
    }

    async fn live_view(state: &Arc<AppState>, call_id: &str) -> (Vec<AgentRequestView>, bool) {
        match state.poll_agent_events(call_id, Duration::from_millis(50), None).await {
            AgentEventsOutcome::Live { requests, ending, .. } => (requests, ending),
            _ => panic!("live"),
        }
    }

    #[tokio::test]
    async fn reopened_requests_say_why_and_the_call_says_it_is_ending() {
        let state = AppState::new();
        let call_id = test_call_id("reopened");
        let (mut cmd_rx, done) = seed_call(&state, &call_id, CallStatus::Active).await;
        state.add_agent_request(&call_id, "Check the folder").await;
        let (views, ending) = live_view(&state, &call_id).await;
        assert!(!views[0].reopened && views[0].delivery_error.is_none() && !ending);
        state.post_agent_message(&call_id, "Folder is fine.", Some("req_1"), false).await.unwrap();
        cmd_rx.try_recv().unwrap();
        state.mark_bridge_ending(&call_id).await;
        state.mark_message_failed(&call_id, "msg_1", "the call is ending").await;
        let (views, ending) = live_view(&state, &call_id).await;
        assert!(ending);
        assert_eq!(views.len(), 1);
        assert!(views[0].reopened);
        assert_eq!(views[0].delivery_error.as_deref(), Some("the call is ending"));
        // Kept in the terminal response's requests too.
        state.finish_call(&call_id, CallStatus::Completed, None, false).await;
        match state.poll_agent_events(&call_id, Duration::from_millis(50), None).await {
            AgentEventsOutcome::Ended { requests, .. } => {
                assert!(requests[0].reopened);
                assert_eq!(requests[0].delivery_error.as_deref(), Some("the call is ending"));
            }
            _ => panic!("ended"),
        }
        assert!(done.borrow().as_ref().unwrap().agent_messages[0].reopened);
        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn a_new_answer_clears_reopened_and_a_rejection_reason_is_kept() {
        let state = AppState::new();
        let call_id = test_call_id("reanswer");
        let (mut cmd_rx, _done) = seed_call(&state, &call_id, CallStatus::Active).await;
        state.add_agent_request(&call_id, "Check the folder").await;
        deliver(&state, &call_id).await;
        state.post_agent_message(&call_id, "Long answer", Some("req_1"), false).await.unwrap();
        cmd_rx.try_recv().unwrap();
        state.mark_message_failed(&call_id, "msg_1", "content exceeds 500 tokens").await;
        let (views, _) = live_view(&state, &call_id).await;
        assert_eq!(views[0].delivery_error.as_deref(), Some("content exceeds 500 tokens"));
        let posted = state.post_agent_message(&call_id, "Short answer", Some("req_1"), false).await.unwrap();
        assert_eq!(posted.answered, vec!["req_1"]);
        let rec = state.get_call(&call_id).await.unwrap();
        let req = &rec.agent_messages[0];
        assert!(req.answered && !req.reopened && req.delivery_error.is_none());
        state.finish_call(&call_id, CallStatus::Completed, None, false).await;
        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn a_second_reply_to_an_answered_request_also_answers_it() {
        let state = AppState::new();
        let call_id = test_call_id("second_reply");
        let (mut cmd_rx, _done) = seed_call(&state, &call_id, CallStatus::Active).await;
        state.add_agent_request(&call_id, "Check the folder").await;
        deliver(&state, &call_id).await;
        state.post_agent_message(&call_id, "First answer", Some("req_1"), false).await.unwrap();
        let second = state.post_agent_message(&call_id, "Second answer", Some("req_1"), false).await.unwrap();
        assert!(second.answered.is_empty(), "contract: already answered");
        cmd_rx.try_recv().unwrap();
        cmd_rx.try_recv().unwrap();
        state.mark_message_delivered(&call_id, "msg_2").await;
        state.mark_message_failed(&call_id, "msg_1", "rejected").await;
        let rec = state.get_call(&call_id).await.unwrap();
        assert!(rec.agent_messages[0].answered, "the user heard msg_2");
        assert!(!rec.agent_messages[0].reopened);
        // A progress note does not count as an answer.
        state.add_agent_request(&call_id, "Run the tests").await;
        deliver(&state, &call_id).await;
        state.post_agent_message(&call_id, "Done.", Some("req_2"), false).await.unwrap();
        state.post_agent_message(&call_id, "Still checking.", Some("req_2"), true).await.unwrap();
        state.mark_message_failed(&call_id, "msg_3", "rejected").await;
        let rec = state.get_call(&call_id).await.unwrap();
        assert!(rec.agent_messages.iter().find(|m| m.id == "req_2").unwrap().reopened);
        state.finish_call(&call_id, CallStatus::Completed, None, false).await;
        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn an_undelivered_progress_note_does_not_postpone_the_nudge() {
        let state = AppState::new();
        let call_id = test_call_id("progress_lost");
        let (mut cmd_rx, _done) = seed_call(&state, &call_id, CallStatus::Active).await;
        state.add_agent_request(&call_id, "Check the folder").await;
        let created = state.get_call(&call_id).await.unwrap().agent_messages[0].timestamp_ms;
        let nudge_ms = NUDGE_AFTER.as_millis() as u64;
        tokio::time::sleep(Duration::from_millis(20)).await;
        state.post_agent_message(&call_id, "Working on it.", Some("req_1"), true).await.unwrap();
        cmd_rx.try_recv().unwrap();
        state.mark_message_failed(&call_id, "msg_1", "the call is ending").await;
        // Due from the request time again, not from the lost note.
        assert!(state.bridge_nudge_tick(&call_id, created + nudge_ms).await);
        assert!(cmd_rx.try_recv().is_ok());
        // A delivered note keeps resetting the clock.
        state.add_agent_request(&call_id, "Run the tests").await;
        state.post_agent_message(&call_id, "Running.", Some("req_2"), true).await.unwrap();
        cmd_rx.try_recv().unwrap();
        state.mark_message_delivered(&call_id, "msg_2").await;
        state.mark_message_failed(&call_id, "msg_2", "late failure is ignored").await;
        let rec = state.get_call(&call_id).await.unwrap();
        assert_eq!(rec.agent_messages.iter().find(|m| m.id == "msg_2").unwrap().delivery, Some(MessageDelivery::Delivered));
        let posted_at = now_ms();
        assert!(state.bridge_nudge_tick(&call_id, posted_at + nudge_ms - 2000).await);
        assert!(cmd_rx.try_recv().is_err());
        state.finish_call(&call_id, CallStatus::Completed, None, false).await;
        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn nudges_once_per_overdue_request() {
        let state = AppState::new();
        let call_id = test_call_id("nudge");
        let (mut cmd_rx, _done) = seed_call(&state, &call_id, CallStatus::Active).await;
        state.add_agent_request(&call_id, "Check the folder").await;
        let t0 = now_ms();
        let nudge_ms = NUDGE_AFTER.as_millis() as u64;

        assert!(state.bridge_nudge_tick(&call_id, t0 + nudge_ms - 1000).await);
        assert!(cmd_rx.try_recv().is_err());
        // A progress note resets the clock.
        state.post_agent_message(&call_id, "Working on it.", Some("req_1"), true).await.unwrap();
        cmd_rx.try_recv().unwrap();
        let t1 = now_ms();
        assert!(state.bridge_nudge_tick(&call_id, t1 + nudge_ms - 1000).await);
        assert!(cmd_rx.try_recv().is_err());
        assert!(state.bridge_nudge_tick(&call_id, t1 + nudge_ms + 1000).await);
        let content = commentary(cmd_rx.try_recv().unwrap());
        assert!(content.contains("has not answered"));
        assert!(content.contains("\"Check the folder\""));
        // Only once.
        assert!(state.bridge_nudge_tick(&call_id, t1 + nudge_ms * 3).await);
        assert!(cmd_rx.try_recv().is_err());
        // Answered requests are never nudged.
        state.add_agent_request(&call_id, "Second").await;
        state.post_agent_message(&call_id, "Done.", Some("req_2"), false).await.unwrap();
        cmd_rx.try_recv().unwrap();
        assert!(state.bridge_nudge_tick(&call_id, t1 + nudge_ms * 5).await);
        assert!(cmd_rx.try_recv().is_err());

        state.finish_call(&call_id, CallStatus::Completed, None, false).await;
        assert!(!state.bridge_nudge_tick(&call_id, t1).await);
        let _ = state.delete_call(&call_id);
    }
}
