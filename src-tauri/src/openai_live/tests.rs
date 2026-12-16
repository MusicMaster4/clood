use super::*;

fn params(allow_end_call: bool, interactive: bool) -> LiveSessionParams {
    LiveSessionParams {
        api_key: ApiKey::new("test"),
        voice: "marin".to_string(),
        instructions: "Be concise.".to_string(),
        opening_commentary: String::new(),
        codec: AudioCodec::Adpcm24k,
        allow_end_call,
        interactive,
        ws_url: OPENAI_LIVE_WS_URL.to_string(),
        log_tag: "test".to_string(),
    }
}

fn tool_names(evt: &Value) -> Vec<String> {
    evt["session"]["delegation"]["responses"]["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn commentary(id: &str, content: &str) -> LiveCommand {
    LiveCommand::Commentary {
        id: id.to_string(),
        content: content.to_string(),
    }
}

// --- Session config ---------------------------------------------------------------------

#[test]
fn api_key_is_never_debug_printed() {
    let p = LiveSessionParams {
        api_key: ApiKey::new("sk-proj-SECRETSECRETSECRET"),
        ..params(true, true)
    };
    let printed = format!("{p:?}");
    assert!(!printed.contains("SECRET"), "{printed}");
    assert!(printed.contains("ApiKey(<redacted>)"));
}

#[test]
fn context_events_include_null_delegation_id() {
    for kind in ["session.commentary.append", "session.instructions.append"] {
        let evt = build_context_event(kind, "evt_open", "Greet the caller.");
        assert_eq!(evt["type"], kind);
        assert!(evt.as_object().unwrap().contains_key("delegation_id"));
        assert!(evt["delegation_id"].is_null());
        assert_eq!(evt["content"], "Greet the caller.");
        assert!(evt["event_id"].as_str().unwrap().starts_with("evt_open_"));
    }
}

#[test]
fn session_start_configures_pcm_24k_and_voice() {
    let evt = build_session_start_event(&params(false, false));
    assert_eq!(evt["type"], "session.start");
    assert_eq!(evt["session"]["model"], OPENAI_LIVE_MODEL);
    assert_eq!(evt["session"]["audio"]["format"]["type"], "audio/pcm");
    assert_eq!(evt["session"]["audio"]["format"]["rate"], 24000);
    assert_eq!(evt["session"]["audio"]["output"]["voice"], "marin");
}

#[test]
fn session_config_without_tools_has_no_delegation_or_triggers() {
    let evt = build_session_start_event(&params(false, false));
    assert!(evt["session"].get("delegation").is_none());
    assert!(evt["session"].get("triggers").is_none());
    let instructions = evt["session"]["instructions"].as_str().unwrap();
    assert!(instructions.starts_with("Be concise."));
    assert!(instructions.contains("cannot be reached while this call is in progress"));
    assert!(!instructions.contains("Can I hang up now?"));
    assert!(!instructions.contains("pass requests to it"));
}

#[test]
fn session_config_end_call_only() {
    let evt = build_session_start_event(&params(true, false));
    assert_eq!(tool_names(&evt), vec![END_CALL_TOOL]);
    let delegation = &evt["session"]["delegation"];
    assert_eq!(delegation["type"], "responses");
    assert_eq!(delegation["responses"]["model"], DELEGATION_MODEL);
    // The measured end_call backend wording is kept verbatim.
    assert_eq!(delegation["responses"]["instructions"], END_CALL_BACKEND_INSTRUCTIONS);
    let instructions = evt["session"]["instructions"].as_str().unwrap();
    assert!(instructions.ends_with(END_CALL_VOICE_INSTRUCTIONS));
    assert!(instructions.contains("cannot be reached while this call is in progress"));
    // No transcript trigger: the hang-up only happens through the end_call tool.
    assert!(evt["session"].get("triggers").is_none());
}

#[test]
fn session_config_interactive_only() {
    let evt = build_session_start_event(&params(false, true));
    assert_eq!(tool_names(&evt), vec![ASK_AGENT_TOOL]);
    assert!(evt["session"].get("triggers").is_none());
    let backend = evt["session"]["delegation"]["responses"]["instructions"].as_str().unwrap();
    assert!(backend.contains("ask_agent"));
    assert!(!backend.contains("end_call"));
    let instructions = evt["session"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("pass requests to it"));
    assert!(instructions.contains("Do not guess"));
    assert!(!instructions.contains("cannot be reached"));
    assert!(!instructions.contains("Can I hang up now?"));
}

#[test]
fn session_config_interactive_with_end_call() {
    let evt = build_session_start_event(&params(true, true));
    assert_eq!(tool_names(&evt), vec![ASK_AGENT_TOOL, END_CALL_TOOL]);
    let backend = evt["session"]["delegation"]["responses"]["instructions"].as_str().unwrap();
    assert!(backend.contains("ask_agent"));
    assert!(backend.contains("end_call"));
    let instructions = evt["session"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("pass requests to it"));
    assert!(instructions.ends_with(END_CALL_VOICE_INSTRUCTIONS));
    assert!(evt["session"].get("triggers").is_none());
    let ask = &evt["session"]["delegation"]["responses"]["tools"][0];
    assert_eq!(ask["parameters"]["required"][0], "request");
}

#[test]
fn degraded_tools_instructions_match_the_tools() {
    let both = degraded_tools_instructions(&params(true, true));
    assert!(both.contains("cannot end the call yourself"));
    assert!(both.contains("cannot reach the calling agent"));
    let end_only = degraded_tools_instructions(&params(true, false));
    assert!(end_only.contains("cannot end the call yourself"));
    assert!(!end_only.contains("calling agent"));
}

// --- Parsers ----------------------------------------------------------------------------

#[test]
fn parses_end_call_from_response_event_envelope() {
    // Shape from probe log trig_short_run1.
    let envelope = function_call_envelope("call_123", "end_call", "{\"reason\":\"user agreed\"}");
    let call = parse_delegated_function_call(&envelope).expect("function call");
    assert_eq!(call.name, "end_call");
    assert_eq!(call.call_id, "call_123");
    assert_eq!(call.reason(), "user agreed");

    let other = json!({
        "type": "response.event",
        "event": { "type": "response.output_text.delta", "delta": "hi" }
    });
    assert!(parse_delegated_function_call(&other).is_none());
}

#[test]
fn parses_ask_agent_request_text() {
    let envelope = function_call_envelope("call_9", "ask_agent", "{\"request\":\" Find the status of order 42. \"}");
    let call = parse_delegated_function_call(&envelope).unwrap();
    assert_eq!(call.request_text(), "Find the status of order 42.");
    let raw = function_call_envelope("call_9", "ask_agent", "not json");
    assert_eq!(parse_delegated_function_call(&raw).unwrap().request_text(), "not json");
    let empty = function_call_envelope("call_9", "ask_agent", "{}");
    assert_eq!(parse_delegated_function_call(&empty).unwrap().request_text(), "");
}

#[test]
fn start_fallback_only_for_synchronous_feature_errors() {
    let p = params(true, true);
    let fail = |err: Value| LiveFailure {
        message: "x".into(),
        before_start: true,
        transient: false,
        server_error: Some(err),
    };
    // Schema errors are synchronous (session.start is rejected before session.started).
    let deleg = start_fallback(&p, &fail(json!({"code": "unknown_parameter", "param": "session.delegation.responses.reasoning", "message": "Unknown parameter"}))).unwrap();
    assert!(!deleg.allow_end_call && !deleg.interactive);
    // Unrelated startup errors never strip the tools.
    assert!(start_fallback(&p, &fail(json!({"code": "invalid_api_key", "message": "Incorrect API key"}))).is_none());
    assert!(start_fallback(&p, &LiveFailure::connect("timeout".into())).is_none());
    // Nothing to strip.
    assert!(start_fallback(&params(false, false), &fail(json!({"message": "delegation broken"}))).is_none());
}

// --- Timer --------------------------------------------------------------------------------

#[tokio::test]
async fn firm_hangup_follows_last_voice_not_audio_arrival() {
    let t0 = Instant::now();
    // Goodbye already finished 2 s before end_call: short wait after the request.
    let at = firm_hangup_instant(t0, t0 - Duration::from_secs(2));
    assert_eq!(at, t0 + HANGUP_QUIET_WINDOW + HANGUP_PLAYBACK_MARGIN);
    // Agent still talking 1 s after the request: wait for it.
    let at = firm_hangup_instant(t0, t0 + Duration::from_secs(1));
    assert_eq!(at, t0 + Duration::from_secs(1) + HANGUP_QUIET_WINDOW + HANGUP_PLAYBACK_MARGIN);
    // Never later than the hard cap.
    let at = firm_hangup_instant(t0, t0 + Duration::from_secs(60));
    assert_eq!(at, t0 + HANGUP_MAX_WAIT);
}

// --- Integration: run_live_session against a mock GPT Live server -----------------------

fn function_call_envelope(call_id: &str, name: &str, arguments: &str) -> Value {
    json!({
        "event_id": format!("event_{}", Uuid::new_v4().simple()),
        "type": "response.event",
        "delegation_id": "item_EvqUv4SufF5QEqHkNAV2R",
        "event": {
            "type": "response.output_item.done",
            "sequence_number": 21,
            "output_index": 0,
            "item": {
                "type": "function_call",
                "id": "fc_096b6b61",
                "call_id": call_id,
                "name": name,
                "arguments": arguments,
                "status": "completed"
            }
        }
    })
}

fn output_transcript(event_id: &str, delta: &str) -> Value {
    json!({"type": "session.output_transcript.delta", "start_ms": 20200, "end_ms": 20400, "delta": delta, "event_id": event_id})
}

fn input_transcript(delta: &str) -> Value {
    json!({"type": "session.input_transcript.delta", "start_ms": 20400, "end_ms": 20600, "delta": delta, "event_id": format!("event_{}", Uuid::new_v4().simple())})
}

fn server_error(code: Option<&str>, message: &str, client_event_id: Option<&str>) -> Value {
    let mut err = json!({"type": "invalid_request_error", "code": code, "message": message});
    if let Some(id) = client_event_id {
        err["client_event_id"] = json!(id);
    }
    json!({"type": "error", "event_id": format!("event_{}", Uuid::new_v4().simple()), "error": err})
}

mod mock {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;

    #[derive(Clone)]
    pub enum StartReply {
        Started,
        /// Send this `error` object, then close the socket (a synchronous startup rejection).
        ErrorThenClose(Value),
        /// Drop the TCP connection before the WebSocket handshake (a transient connect failure).
        DropConnection,
        /// Close the socket after `session.start` without any error (transient).
        CloseBeforeStart,
        /// Send this `error` object, then `session.started` (a non-fatal pre-start error).
        ErrorThenStart(Value),
    }

    struct Shared {
        start_replies: Vec<StartReply>,
        voiced: Arc<AtomicBool>,
        reply_to_close: AtomicBool,
        from_client: mpsc::UnboundedSender<Value>,
        to_client: Mutex<mpsc::UnboundedReceiver<Value>>,
    }

    pub struct MockServer {
        pub url: String,
        shared: Arc<Shared>,
        pub from_client: mpsc::UnboundedReceiver<Value>,
        to_client: mpsc::UnboundedSender<Value>,
    }

    impl MockServer {
        pub async fn start(start_replies: Vec<StartReply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let (from_tx, from_rx) = mpsc::unbounded_channel();
            let (to_tx, to_rx) = mpsc::unbounded_channel();
            let shared = Arc::new(Shared {
                start_replies,
                voiced: Arc::new(AtomicBool::new(false)),
                reply_to_close: AtomicBool::new(true),
                from_client: from_tx,
                to_client: Mutex::new(to_rx),
            });
            let accept_shared = Arc::clone(&shared);
            tokio::spawn(async move {
                let mut idx = 0usize;
                while let Ok((stream, _)) = listener.accept().await {
                    // Connections are handled one at a time (a retry reconnects after a close).
                    handle_connection(stream, idx, Arc::clone(&accept_shared)).await;
                    idx += 1;
                }
            });
            Self {
                url,
                shared,
                from_client: from_rx,
                to_client: to_tx,
            }
        }

        pub fn send(&self, value: Value) {
            let _ = self.to_client.send(value);
        }

        /// Makes the continuous 100 ms audio deltas audible (speech) or digital silence.
        pub fn set_voiced(&self, voiced: bool) {
            self.shared.voiced.store(voiced, Ordering::SeqCst);
        }

        /// A sender for server events usable from another task.
        pub fn sender(&self) -> mpsc::UnboundedSender<Value> {
            self.to_client.clone()
        }

        /// The voiced/silent audio switch, usable from another task.
        pub fn voiced_switch(&self) -> Arc<AtomicBool> {
            Arc::clone(&self.shared.voiced)
        }

        /// Whether `session.close` is answered with `session.closed`.
        pub fn set_reply_to_close(&self, reply: bool) {
            self.shared.reply_to_close.store(reply, Ordering::SeqCst);
        }

        /// Next client event of the given type (other events are skipped).
        pub async fn expect_client(&mut self, kind: &str, within: Duration) -> Value {
            self.try_expect_client(kind, within)
                .await
                .unwrap_or_else(|| panic!("client did not send {kind} within {within:?}"))
        }

        pub async fn try_expect_client(&mut self, kind: &str, within: Duration) -> Option<Value> {
            let deadline = Instant::now() + within;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match tokio::time::timeout(remaining, self.from_client.recv()).await {
                    Ok(Some(v)) if v["type"] == kind => return Some(v),
                    Ok(Some(_)) => continue,
                    _ => return None,
                }
            }
        }
    }

    fn audio_delta(voiced: bool) -> Value {
        // 100 ms of 24 kHz PCM16, like GPT Live's real-time deltas.
        let samples: Vec<i16> = (0..2400)
            .map(|i| {
                if voiced {
                    ((i as f32 * 2.0 * std::f32::consts::PI * 220.0 / 24_000.0).sin() * 8000.0) as i16
                } else {
                    0
                }
            })
            .collect();
        let b64 = base64::engine::general_purpose::STANDARD;
        json!({"type": "session.output_audio.delta", "delta": b64.encode(samples_to_pcm_le_bytes(&samples))})
    }

    async fn handle_connection(stream: tokio::net::TcpStream, idx: usize, shared: Arc<Shared>) {
        let reply = shared.start_replies.get(idx).cloned().unwrap_or(StartReply::Started);
        if matches!(reply, StartReply::DropConnection) {
            drop(stream);
            return;
        }
        let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let (mut sink, mut source) = ws.split();
        let mut to_client = shared.to_client.lock().await;
        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        let mut started = false;
        loop {
            tokio::select! {
                msg = source.next() => {
                    let Some(Ok(Message::Text(txt))) = msg else {
                        if matches!(msg, Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_)))) {
                            continue;
                        }
                        break;
                    };
                    let val: Value = serde_json::from_str(&txt).unwrap();
                    let _ = shared.from_client.send(val.clone());
                    match val["type"].as_str().unwrap_or("") {
                        "session.start" => match reply.clone() {
                            StartReply::Started | StartReply::DropConnection => {
                                let started_evt = json!({"type": "session.started", "event_id": "event_start", "client_event_id": val["event_id"], "session": {"id": format!("live_mock_{idx}"), "model": "gpt-live-1.1"}});
                                let _ = sink.send(Message::Text(started_evt.to_string().into())).await;
                                started = true;
                            }
                            StartReply::ErrorThenClose(err) => {
                                let evt = json!({"type": "error", "event_id": "event_err", "error": err});
                                let _ = sink.send(Message::Text(evt.to_string().into())).await;
                                let _ = sink.send(Message::Close(None)).await;
                                break;
                            }
                            StartReply::CloseBeforeStart => {
                                let _ = sink.send(Message::Close(None)).await;
                                break;
                            }
                            StartReply::ErrorThenStart(err) => {
                                let evt = json!({"type": "error", "event_id": "event_err", "error": err});
                                let _ = sink.send(Message::Text(evt.to_string().into())).await;
                                let started_evt = json!({"type": "session.started", "event_id": "event_start", "client_event_id": val["event_id"], "session": {"id": format!("live_mock_{idx}"), "model": "gpt-live-1.1"}});
                                let _ = sink.send(Message::Text(started_evt.to_string().into())).await;
                                started = true;
                            }
                        },
                        "session.close" if shared.reply_to_close.load(Ordering::SeqCst) => {
                            let closed = json!({"type": "session.closed", "event_id": "event_closed", "reason": "close_requested", "session": {"id": "live_mock"}});
                            let _ = sink.send(Message::Text(closed.to_string().into())).await;
                            let _ = sink.send(Message::Close(None)).await;
                            break;
                        }
                        _ => {}
                    }
                }
                cmd = to_client.recv() => {
                    match cmd {
                        Some(Value::String(s)) if s == "__close_socket__" => {
                            let _ = sink.send(Message::Close(None)).await;
                            break;
                        }
                        Some(v) => {
                            let _ = sink.send(Message::Text(v.to_string().into())).await;
                        }
                        None => break,
                    }
                }
                _ = ticker.tick(), if started => {
                    let evt = audio_delta(shared.voiced.load(Ordering::SeqCst));
                    if sink.send(Message::Text(evt.to_string().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    }
}

use mock::{MockServer, StartReply};

struct Opts {
    allow_end_call: bool,
    interactive: bool,
    start_replies: Vec<StartReply>,
    /// Commands queued before the session starts.
    pre_commands: Vec<LiveCommand>,
    opening: &'static str,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            allow_end_call: true,
            interactive: false,
            start_replies: Vec::new(),
            pre_commands: Vec::new(),
            opening: "",
        }
    }
}

struct Harness {
    server: MockServer,
    mic_tx: mpsc::Sender<Vec<i16>>,
    cmd_tx: mpsc::Sender<LiveCommand>,
    stop_tx: watch::Sender<bool>,
    /// Non-audio events with their arrival time.
    events: mpsc::UnboundedReceiver<(Instant, LiveEvent)>,
}

impl Harness {
    async fn start(opts: Opts) -> Self {
        let mut server = MockServer::start(opts.start_replies).await;
        let mut p = params(opts.allow_end_call, opts.interactive);
        p.ws_url = server.url.clone();
        p.opening_commentary = opts.opening.to_string();
        let (mic_tx, mic_rx) = mpsc::channel(128);
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        for cmd in opts.pre_commands {
            cmd_tx.send(cmd).await.unwrap();
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let (collect_tx, collect_rx) = mpsc::unbounded_channel();
        // Drain events like calls.rs does, so audio frames never back up.
        tokio::spawn(async move {
            while let Some(ev) = event_rx.recv().await {
                if !matches!(ev, LiveEvent::OutputAudioFrame { .. } | LiveEvent::SpeakingState { .. }) {
                    let _ = collect_tx.send((Instant::now(), ev));
                }
            }
        });
        tokio::spawn(run_live_session(p, mic_rx, cmd_rx, stop_rx, event_tx));
        server.expect_client("session.start", Duration::from_secs(5)).await;
        Self {
            server,
            mic_tx,
            cmd_tx,
            stop_tx,
            events: collect_rx,
        }
    }

    async fn simple(allow_end_call: bool, interactive: bool) -> Self {
        Self::start(Opts {
            allow_end_call,
            interactive,
            ..Opts::default()
        })
        .await
    }

    /// Waits for an event matching `pred`, skipping others.
    async fn wait_event(&mut self, within: Duration, pred: impl Fn(&LiveEvent) -> bool) -> Option<(Instant, LiveEvent)> {
        let deadline = Instant::now() + within;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, self.events.recv()).await {
                Ok(Some((at, ev))) if pred(&ev) => return Some((at, ev)),
                Ok(Some(_)) => continue,
                _ => return None,
            }
        }
    }

    async fn stop(mut self) {
        let _ = self.stop_tx.send(true);
        self.server.expect_client("session.close", Duration::from_secs(3)).await;
        let ended = self.wait_event(Duration::from_secs(5), |e| matches!(e, LiveEvent::Ended)).await;
        assert!(ended.is_some(), "session should end after stop");
    }
}

fn is_hangup(e: &LiveEvent) -> bool {
    matches!(e, LiveEvent::AgentHangup { .. })
}

fn is_ended(e: &LiveEvent) -> bool {
    matches!(e, LiveEvent::Ended)
}

/// Agent says goodbye (audible audio + transcript), then goes silent while the server keeps
/// streaming silent deltas, exactly like the real API.
async fn speak_goodbye(h: &Harness) {
    h.server.set_voiced(true);
    h.server.send(output_transcript("event_bye1", " Bye"));
    tokio::time::sleep(Duration::from_millis(150)).await;
    h.server.send(output_transcript("event_bye2", "!"));
    tokio::time::sleep(Duration::from_millis(350)).await;
    h.server.set_voiced(false);
}

#[tokio::test]
async fn end_call_hangs_up_promptly_despite_continuous_silent_audio() {
    let mut h = Harness::simple(true, false).await;
    speak_goodbye(&h).await;
    // The model hands off end_call a bit after its goodbye (2–4 s in the probes).
    tokio::time::sleep(Duration::from_millis(500)).await;
    let requested = Instant::now();
    h.server.send(function_call_envelope("call_end", "end_call", "{\"reason\":\"user agreed\"}"));
    assert!(h.wait_event(Duration::from_secs(1), |e| matches!(e, LiveEvent::HangupPending)).await.is_some());

    // The mic keeps streaming; after end_call it must be replaced by silence.
    h.mic_tx.send(vec![1000i16; 480]).await.unwrap();
    let appended = h.server.expect_client("session.input_audio.append", Duration::from_secs(2)).await;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(appended["audio"].as_str().unwrap())
        .unwrap();
    assert_eq!(raw.len(), 960);
    assert!(raw.iter().all(|b| *b == 0), "mic audio after end_call must be silence");

    let (at, ev) = h.wait_event(Duration::from_secs(8), is_hangup).await.expect("agent hang-up");
    let waited = at.duration_since(requested);
    let LiveEvent::AgentHangup { reason } = ev else { unreachable!() };
    assert_eq!(reason, "end_call tool: user agreed");
    // Quiet window + margin after the request (the goodbye was already over), nowhere near the cap.
    assert!(waited >= Duration::from_millis(1500), "hung up too early: {waited:?}");
    assert!(waited < Duration::from_millis(4000), "hung up too late: {waited:?}");
    // Proper close: session.close, then the session ends.
    h.server.expect_client("session.close", Duration::from_secs(2)).await;
    assert!(h.wait_event(Duration::from_secs(4), is_ended).await.is_some());
}

#[tokio::test]
async fn end_call_waits_for_speech_that_continues_after_the_request() {
    let mut h = Harness::simple(true, false).await;
    let requested = Instant::now();
    h.server.send(function_call_envelope("call_end", "end_call", "{\"reason\":\"bye\"}"));
    // Like trig_short_run4: "Alright, hanging up." right after end_call.
    h.server.set_voiced(true);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    h.server.set_voiced(false);
    let voice_end = Instant::now();
    let (at, _) = h.wait_event(Duration::from_secs(8), is_hangup).await.expect("agent hang-up");
    assert!(at.duration_since(voice_end) >= Duration::from_millis(1300), "cut the speech off");
    assert!(at.duration_since(requested) < Duration::from_secs(5));
}

#[tokio::test]
async fn end_call_hard_cap_when_the_agent_never_stops_talking() {
    let mut h = Harness::simple(true, false).await;
    h.server.set_voiced(true);
    let requested = Instant::now();
    h.server.send(function_call_envelope("call_end", "end_call", "{\"reason\":\"bye\"}"));
    let (at, _) = h.wait_event(Duration::from_secs(16), is_hangup).await.expect("capped hang-up");
    let waited = at.duration_since(requested);
    assert!(waited >= HANGUP_MAX_WAIT - Duration::from_millis(100), "{waited:?}");
    assert!(waited < HANGUP_MAX_WAIT + Duration::from_secs(2), "{waited:?}");
}

/// One recorded run from the real probe logs trig_short_run1–4: events as (ms after the
/// user's "you can hang up" audio started, kind, transcript id, delta, probability), the
/// agent's audible audio as (start, end) ms (including speech after end_call), and when the
/// model really handed off end_call. Kind 'A' agent transcript, 'U' user transcript,
/// 'D' a call_finished trigger decision (those sessions had the trigger configured; Clood no
/// longer uses it and must simply ignore these events).
struct RecordedRun {
    events: &'static [(u64, char, &'static str, &'static str, f64)],
    voiced: &'static [(u64, u64)],
    end_call_ms: u64,
}
const RUN1: RecordedRun = RecordedRun {
    events: &[
        (2577, 'U', "", " Yes", 0.0), (3263, 'U', "", ", we're", 0.0), (3606, 'U', "", " done", 0.0),
        (3606, 'A', "JlbjJe", " Great", 0.0), (3696, 'D', "JlbjJe", "", 0.63),
        (3821, 'A', "g6WgYL", ",", 0.0), (3901, 'D', "g6WgYL", "", 0.01),
        (4603, 'U', "", " You", 0.0), (4812, 'U', "", " can", 0.0), (5266, 'U', "", " hang up", 0.0),
        (5402, 'U', "", " the", 0.0), (5616, 'U', "", " call", 0.0),
        (5869, 'A', "PmTO8d", " Sounds", 0.0), (5965, 'D', "PmTO8d", "", 0.02),
        (6114, 'U', "", " now", 0.0),
        (6317, 'A', "jbKwCL", " good", 0.0), (6390, 'D', "jbKwCL", "", 0.01),
        (6463, 'A', "AhAqFd", ".", 0.0), (6577, 'D', "AhAqFd", "", 0.01),
        (7029, 'A', "w1UBTI", " Bye", 0.0), (7143, 'D', "w1UBTI", "", 1.0),
        (7228, 'U', "", " Bye", 0.0),
        (7414, 'A', "XEWewr", "!", 0.0), (7625, 'D', "XEWewr", "", 0.96),
        (10021, 'A', "EYn7EY", " ", 0.0), (10210, 'A', "kybbNZ", "That's all", 0.0),
        (10399, 'A', "BE31Uk", " tidy.", 0.0), (10434, 'D', "kybbNZ", "", 0.37),
    ],
    voiced: &[(3765, 4163), (6263, 6863), (7463, 7962), (10163, 11157)],
    end_call_ms: 10463,
};

const RUN2: RecordedRun = RecordedRun {
    events: &[
        (2904, 'U', "", " Yes", 0.0), (3503, 'U', "", ", we're", 0.0), (4082, 'U', "", " done", 0.0),
        (4286, 'A', "ekOrVl", " Okay,", 0.0), (4683, 'D', "ekOrVl", "", 0.0),
        (4966, 'U', "", " You can", 0.0), (5364, 'U', "", " hang", 0.0), (5500, 'U', "", " up the", 0.0),
        (6029, 'U', "", " call", 0.0),
        (6033, 'A', "wV5O5g", " great.", 0.0), (6114, 'D', "wV5O5g", "", 0.06),
        (6234, 'U', "", " now", 0.0), (6466, 'U', "", ".", 0.0),
        (6466, 'A', "Vw7MZh", " Thanks", 0.0), (6573, 'D', "Vw7MZh", "", 0.36),
        (7244, 'A', "h02ebQ", " take", 0.0), (7411, 'D', "h02ebQ", "", 0.71),
        (7431, 'U', "", " Bye.", 0.0),
        (7478, 'A', "hrMUnR", " care.", 0.0), (7564, 'D', "hrMUnR", "", 1.0),
        (7811, 'A', "NB32WA", " Bye.", 0.0), (7882, 'D', "NB32WA", "", 1.0),
    ],
    voiced: &[(4462, 4762), (6161, 6567), (6763, 7263), (7562, 8062), (8262, 8662), (10453, 10553)],
    end_call_ms: 10036,
};

const RUN3: RecordedRun = RecordedRun {
    events: &[
        (2829, 'U', "", " Yes", 0.0), (3545, 'U', "", ", we're", 0.0), (3736, 'U', "", " done.", 0.0),
        (3739, 'A', "DnZc0H", " Great,", 0.0), (3911, 'D', "DnZc0H", "", 0.0),
        (4741, 'U', "", " You", 0.0), (4943, 'U', "", " can", 0.0), (5367, 'U', "", " hang up", 0.0),
        (5536, 'U', "", " the", 0.0),
        (5541, 'A', "NkY1CC", " Thanks!", 0.0), (5632, 'D', "NkY1CC", "", 0.09),
        (5792, 'U', "", " call", 0.0), (6216, 'U', "", " now.", 0.0),
        (6219, 'A', "5F2lhk", " Talk", 0.0), (6309, 'D', "5F2lhk", "", 0.98),
        (6570, 'A', "ZZNF4u", " soon.", 0.0), (6638, 'D', "ZZNF4u", "", 1.0),
        (7236, 'U', "", " Bye", 0.0),
        (8736, 'A', "Pu8jsV", " Bye.", 0.0), (8847, 'D', "Pu8jsV", "", 0.96),
    ],
    voiced: &[(4109, 4609), (5910, 6310), (6609, 7210), (9011, 9213)],
    end_call_ms: 9132,
};

const RUN4: RecordedRun = RecordedRun {
    events: &[
        (2832, 'U', "", " Yes", 0.0), (3388, 'U', "", ",we're", 0.0), (3914, 'U', "", " done", 0.0),
        (3914, 'A', "Syw4pn", " Great.", 0.0), (4032, 'D', "Syw4pn", "", 0.0),
        (4303, 'A', "j63ouq", " Thanks", 0.0), (4376, 'D', "j63ouq", "", 0.19),
        (4887, 'U', "", " You", 0.0), (5091, 'U', "", " can", 0.0), (5332, 'U', "", " hang", 0.0),
        (5533, 'U', "", " up", 0.0), (5766, 'U', "", " the", 0.0), (5905, 'U', "", " call", 0.0),
        (5905, 'A', "TXNN5W", " Sounds", 0.0), (5974, 'D', "TXNN5W", "", 0.68),
        (6071, 'A', "4wdbe1", " good.", 0.0), (6158, 'D', "4wdbe1", "", 0.28),
        (6300, 'U', "", " now.", 0.0),
        (6888, 'A', "ZPKxDX", " Bye.", 0.0), (6997, 'D', "ZPKxDX", "", 1.0),
        (7286, 'U', "", " Bye", 0.0),
    ],
    voiced: &[(4129, 4430), (4629, 5132), (6230, 6929), (7329, 7631), (9326, 9540), (9620, 9921), (10021, 10321), (10421, 10821)],
    end_call_ms: 9329,
};

/// Replays a recorded run (interleaved user transcripts, agent transcripts and trigger
/// decisions arriving while the goodbye audio streams, the real end_call timing and the
/// speech that followed it): the hang-up must come once the agent's voice has been quiet for
/// the window, never mid-sentence and never at the cap.
async fn replay_recorded_run(run: &'static RecordedRun) {
    let mut h = Harness::simple(true, false).await;
    let t0 = Instant::now();
    let mut script: Vec<(u64, Option<Value>, Option<bool>)> = run
        .events
        .iter()
        .map(|&(t, kind, id, delta, p)| {
            let id = format!("event_rec_{id}");
            let v = match kind {
                'A' => output_transcript(&id, delta),
                'U' => input_transcript(delta),
                _ => recorded_decision(&id, p),
            };
            (t, Some(v), None)
        })
        .collect();
    script.push((
        run.end_call_ms,
        Some(function_call_envelope("call_rec", "end_call", "{\"reason\":\"User explicitly asked to hang up and the assistant has said goodbye.\"}")),
        None,
    ));
    for &(a, b) in run.voiced {
        script.push((a, None, Some(true)));
        script.push((b, None, Some(false)));
    }
    script.sort_by_key(|e| e.0);
    let player = {
        let to_client = h.server.sender();
        let voiced = h.server.voiced_switch();
        tokio::spawn(async move {
            for (t, msg, voice) in script {
                tokio::time::sleep_until(t0 + Duration::from_millis(t)).await;
                if let Some(v) = msg {
                    let _ = to_client.send(v);
                }
                if let Some(on) = voice {
                    voiced.store(on, std::sync::atomic::Ordering::SeqCst);
                }
            }
        })
    };
    let last_voice_ms = run.voiced.iter().map(|v| v.1).max().unwrap().max(run.end_call_ms);
    let expected_ms = last_voice_ms + (HANGUP_QUIET_WINDOW + HANGUP_PLAYBACK_MARGIN).as_millis() as u64;
    let (at, ev) = h.wait_event(Duration::from_secs(20), is_hangup).await.expect("hang-up");
    let rel = at.duration_since(t0).as_millis() as u64;
    assert!(
        rel + 250 >= expected_ms && rel <= expected_ms + 1500,
        "hung up at {rel} ms, expected ≈{expected_ms} ms"
    );
    assert!(matches!(ev, LiveEvent::AgentHangup { reason } if reason.starts_with("end_call tool")));
    // No hang-up reminder or anything else was injected along the way.
    let mut injected = Vec::new();
    while let Ok(v) = h.server.from_client.try_recv() {
        let kind = v["type"].as_str().unwrap_or("").to_string();
        if kind.ends_with(".append") && kind != "session.input_audio.append" {
            injected.push(kind);
        }
    }
    assert!(injected.is_empty(), "{injected:?}");
    player.abort();
}

/// Trigger decision as recorded in the probe logs (Clood ignores them now).
fn recorded_decision(source_event_id: &str, probability: f64) -> Value {
    json!({
        "event_id": format!("event_{}", Uuid::new_v4().simple()),
        "type": "decision.event",
        "delegation_id": null,
        "trigger_id": "trg_1",
        "source_event_type": "session.output_transcript.delta",
        "source_event_id": source_event_id,
        "event": {"type": "decision.completed", "decision": {"model": "gpt-6-luna",
            "answers": [{"type": "predicate", "name": "call_finished", "probability": probability}]}}
    })
}

#[tokio::test]
async fn recorded_run1_hangs_up_after_the_post_end_call_filler() {
    // "That's all tidy." straddles end_call: wait for it.
    replay_recorded_run(&RUN1).await;
}

#[tokio::test]
async fn recorded_run2_hangs_up_after_the_mm_hmm() {
    replay_recorded_run(&RUN2).await;
}

#[tokio::test]
async fn recorded_run3_hangs_up_after_the_goodbye() {
    replay_recorded_run(&RUN3).await;
}

#[tokio::test]
async fn recorded_run4_waits_for_alright_hanging_up() {
    replay_recorded_run(&RUN4).await;
}

#[tokio::test]
async fn ask_agent_is_acknowledged_immediately_and_forwarded() {
    let mut h = Harness::simple(true, true).await;
    h.server.send(function_call_envelope(
        "call_d9c7",
        "ask_agent",
        "{\"request\":\"Find the status of the user's order number 42.\"}",
    ));
    let out = h.server.expect_client("response.item.create", Duration::from_secs(2)).await;
    assert_eq!(out["item"]["type"], "function_call_output");
    assert_eq!(out["item"]["call_id"], "call_d9c7");
    let output: Value = serde_json::from_str(out["item"]["output"].as_str().unwrap()).unwrap();
    assert_eq!(output["status"], "sent");
    h.server.expect_client("response.create", Duration::from_secs(2)).await;
    let (_, ev) = h
        .wait_event(Duration::from_secs(2), |e| matches!(e, LiveEvent::AgentRequest { .. }))
        .await
        .expect("request forwarded");
    let LiveEvent::AgentRequest { text } = ev else { unreachable!() };
    assert_eq!(text, "Find the status of the user's order number 42.");
    h.stop().await;
}

#[tokio::test]
async fn ask_agent_while_ending_is_answered_locally_and_not_forwarded() {
    let mut h = Harness::simple(true, true).await;
    h.server.send(function_call_envelope("call_end", "end_call", "{\"reason\":\"done\"}"));
    assert!(h.wait_event(Duration::from_secs(1), |e| matches!(e, LiveEvent::HangupPending)).await.is_some());
    h.server.send(function_call_envelope("call_late", "ask_agent", "{\"request\":\"one more thing\"}"));
    let out = h.server.expect_client("response.item.create", Duration::from_secs(2)).await;
    assert_eq!(out["item"]["call_id"], "call_late");
    assert!(out["item"]["output"].as_str().unwrap().contains("call is ending"));
    // No response.create: the backend must not be resumed into more speech after the goodbye.
    assert!(h.server.try_expect_client("response.create", Duration::from_millis(500)).await.is_none());
    let (_, ev) = h
        .wait_event(Duration::from_secs(4), |e| matches!(e, LiveEvent::AgentRequest { .. } | LiveEvent::AgentHangup { .. }))
        .await
        .unwrap();
    assert!(is_hangup(&ev), "the request must not be forwarded");
}

#[tokio::test]
async fn ask_agent_without_interactive_is_answered_as_unknown_tool() {
    let mut h = Harness::simple(true, false).await;
    h.server.send(function_call_envelope("call_x", "ask_agent", "{\"request\":\"x\"}"));
    let out = h.server.expect_client("response.item.create", Duration::from_secs(2)).await;
    assert!(out["item"]["output"].as_str().unwrap().contains("Unknown tool"));
    h.server.expect_client("response.create", Duration::from_secs(2)).await;
    assert!(h
        .wait_event(Duration::from_millis(500), |e| matches!(e, LiveEvent::AgentRequest { .. }))
        .await
        .is_none());
    h.stop().await;
}

#[tokio::test]
async fn injected_messages_report_delivery_and_rejection() {
    let mut h = Harness::simple(true, true).await;
    h.cmd_tx.send(commentary("msg_1", "Message from the calling agent: the build passed.")).await.unwrap();
    let evt = h.server.expect_client("session.commentary.append", Duration::from_secs(2)).await;
    assert!(evt.as_object().unwrap().contains_key("delegation_id"));
    assert!(evt["delegation_id"].is_null());
    assert_eq!(evt["content"], "Message from the calling agent: the build passed.");
    h.server.send(json!({"type": "session.commentary.appended", "event_id": "event_ack", "client_event_id": evt["event_id"], "start_ms": 1, "end_ms": 2}));
    let (_, ev) = h.wait_event(Duration::from_secs(2), |e| matches!(e, LiveEvent::MessageDelivered { .. })).await.unwrap();
    assert!(matches!(ev, LiveEvent::MessageDelivered { id } if id == "msg_1"));

    // Rejected by the server (e.g. over the 500-token limit): matched by client_event_id.
    h.cmd_tx.send(commentary("msg_2", "very long")).await.unwrap();
    let evt = h.server.expect_client("session.commentary.append", Duration::from_secs(2)).await;
    h.server.send(server_error(Some("string_above_max_length"), "content exceeds 500 tokens", evt["event_id"].as_str()));
    let (_, ev) = h.wait_event(Duration::from_secs(2), |e| matches!(e, LiveEvent::MessageNotDelivered { .. })).await.unwrap();
    assert!(matches!(ev, LiveEvent::MessageNotDelivered { id, reason } if id == "msg_2" && reason.contains("500 tokens")));
    h.stop().await;
}

#[tokio::test]
async fn messages_after_end_call_are_reported_not_delivered() {
    let mut h = Harness::simple(true, true).await;
    h.server.send(function_call_envelope("call_end", "end_call", "{\"reason\":\"done\"}"));
    assert!(h.wait_event(Duration::from_secs(1), |e| matches!(e, LiveEvent::HangupPending)).await.is_some());
    h.cmd_tx.send(commentary("msg_late", "late answer")).await.unwrap();
    let (_, ev) = h.wait_event(Duration::from_secs(2), |e| matches!(e, LiveEvent::MessageNotDelivered { .. })).await.unwrap();
    assert!(matches!(ev, LiveEvent::MessageNotDelivered { id, reason } if id == "msg_late" && reason.contains("ending")));
    assert!(h.server.try_expect_client("session.commentary.append", Duration::from_millis(300)).await.is_none());
    assert!(h.wait_event(Duration::from_secs(5), is_hangup).await.is_some());
}

#[tokio::test]
async fn non_fatal_errors_after_start_do_not_end_the_session() {
    let mut h = Harness::simple(true, false).await;
    // inject_run1 shape (code null), and a server error.
    h.server.send(server_error(None, "Unknown client or Decision delegation.", Some("inj_bad_id")));
    h.server.send(json!({"type": "error", "event_id": "event_e3", "error": {"type": "server_error", "code": "internal_error", "message": "Something went wrong"}}));
    h.server.send(output_transcript("event_after", " Still here"));
    let got = h
        .wait_event(Duration::from_secs(2), |e| matches!(e, LiveEvent::TranscriptDelta { delta, .. } if delta == " Still here"))
        .await;
    assert!(got.is_some(), "session must keep running after non-fatal errors");
    assert!(h.wait_event(Duration::from_millis(500), |e| matches!(e, LiveEvent::Error(_) | LiveEvent::Warning(_) | LiveEvent::Ended)).await.is_none());
    h.stop().await;
}

#[tokio::test]
async fn rejected_delegation_tells_the_model_and_warns_the_calling_agent() {
    let mut h = Harness::simple(true, true).await;
    h.server.send(server_error(Some("responses_validation_failed"), "Model gpt-6-luna is not available to this project.", None));
    let evt = h.server.expect_client("session.instructions.append", Duration::from_secs(2)).await;
    assert!(evt["delegation_id"].is_null());
    let content = evt["content"].as_str().unwrap();
    assert!(content.contains("cannot end the call yourself"));
    assert!(content.contains("cannot reach the calling agent"));
    let (_, ev) = h.wait_event(Duration::from_secs(2), |e| matches!(e, LiveEvent::Warning(_))).await.unwrap();
    let LiveEvent::Warning(w) = ev else { unreachable!() };
    assert!(w.contains("not available to this project") && w.contains("hang up by itself") && w.contains("pass requests to you"), "{w}");
    // Only once.
    h.server.send(server_error(Some("responses_validation_failed"), "again", None));
    assert!(h.server.try_expect_client("session.instructions.append", Duration::from_millis(500)).await.is_none());
    h.stop().await;
}

#[tokio::test]
async fn rejected_opening_line_is_surfaced() {
    let mut h = Harness::start(Opts { opening: "Greet the user.", ..Opts::default() }).await;
    let evt = h.server.expect_client("session.commentary.append", Duration::from_secs(2)).await;
    h.server.send(server_error(Some("string_above_max_length"), "content too long", evt["event_id"].as_str()));
    let (_, ev) = h.wait_event(Duration::from_secs(2), |e| matches!(e, LiveEvent::Warning(_))).await.unwrap();
    assert!(matches!(ev, LiveEvent::Warning(w) if w.contains("opening line")));
    h.stop().await;
}

#[tokio::test]
async fn server_ended_sessions_are_surfaced() {
    // An unexpected but orderly end: a warning, not a failure.
    let mut h = Harness::simple(true, false).await;
    h.server.send(json!({"type": "session.closed", "event_id": "e", "reason": "expired", "session": {"id": "x"}}));
    let (_, ev) = h.wait_event(Duration::from_secs(2), |e| matches!(e, LiveEvent::Warning(_) | LiveEvent::Error(_))).await.unwrap();
    assert!(matches!(&ev, LiveEvent::Warning(w) if w.contains("expired")), "{ev:?}");
    assert!(h.wait_event(Duration::from_secs(2), is_ended).await.is_some());

    // Safety filter: a failure.
    let mut h = Harness::simple(true, false).await;
    h.server.send(json!({"type": "session.closed", "event_id": "e", "reason": "content", "session": {"id": "x"}}));
    let (_, ev) = h.wait_event(Duration::from_secs(2), |e| matches!(e, LiveEvent::Error(_))).await.unwrap();
    assert!(matches!(ev, LiveEvent::Error(m) if m.contains("safety")));

    // Socket closed without session.closed.
    let mut h = Harness::simple(true, false).await;
    h.server.send(Value::String("__close_socket__".into()));
    let (_, ev) = h.wait_event(Duration::from_secs(2), |e| matches!(e, LiveEvent::Warning(_))).await.unwrap();
    assert!(matches!(ev, LiveEvent::Warning(w) if w.contains("closed unexpectedly")));
    assert!(h.wait_event(Duration::from_secs(2), is_ended).await.is_some());
}

#[tokio::test]
async fn close_wait_is_bounded_when_session_closed_never_arrives() {
    let mut h = Harness::simple(true, false).await;
    h.server.set_reply_to_close(false);
    let stopped = Instant::now();
    let _ = h.stop_tx.send(true);
    h.server.expect_client("session.close", Duration::from_secs(2)).await;
    let (at, _) = h.wait_event(Duration::from_secs(6), is_ended).await.expect("ends anyway");
    let waited = at.duration_since(stopped);
    assert!(waited >= CLOSE_WAIT - Duration::from_millis(100), "{waited:?}");
    assert!(waited < CLOSE_WAIT + Duration::from_secs(2), "{waited:?}");
}

#[tokio::test]
async fn stop_while_connecting_ends_quietly() {
    // Accepts TCP but never completes the WebSocket handshake.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let held = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(stream);
    });
    let mut p = params(true, false);
    p.ws_url = url;
    let (_mic_tx, mic_rx) = mpsc::channel(4);
    let (_cmd_tx, cmd_rx) = mpsc::channel(4);
    let (stop_tx, stop_rx) = watch::channel(false);
    let (event_tx, mut event_rx) = mpsc::channel(16);
    let task = tokio::spawn(run_live_session(p, mic_rx, cmd_rx, stop_rx, event_tx));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stopped = Instant::now();
    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task).await.expect("ends promptly").unwrap();
    assert!(stopped.elapsed() < Duration::from_secs(3));
    let mut events = Vec::new();
    while let Ok(ev) = event_rx.try_recv() {
        events.push(ev);
    }
    assert!(events.iter().all(|e| !matches!(e, LiveEvent::Error(_))), "{events:?}");
    assert!(matches!(events.last(), Some(LiveEvent::Ended)));
    held.abort();
}

#[tokio::test]
async fn transient_connect_failure_is_retried_and_queued_commands_survive() {
    let mut h = Harness::start(Opts {
        interactive: true,
        start_replies: vec![StartReply::DropConnection],
        pre_commands: vec![commentary("msg_1", "queued before start")],
        ..Opts::default()
    })
    .await;
    let evt = h.server.expect_client("session.commentary.append", Duration::from_secs(3)).await;
    assert_eq!(evt["content"], "queued before start");
    assert!(h.wait_event(Duration::from_millis(200), |e| matches!(e, LiveEvent::Error(_))).await.is_none());
    h.stop().await;
}

#[tokio::test]
async fn socket_closed_before_start_is_retried_once_and_keeps_queued_commands() {
    let mut h = Harness::start(Opts {
        interactive: true,
        start_replies: vec![StartReply::CloseBeforeStart],
        pre_commands: vec![commentary("msg_1", "queued before start")],
        ..Opts::default()
    })
    .await;
    let second = h.server.expect_client("session.start", Duration::from_secs(5)).await;
    assert_eq!(tool_names(&second), vec![ASK_AGENT_TOOL, END_CALL_TOOL], "same config, tools kept");
    let evt = h.server.expect_client("session.commentary.append", Duration::from_secs(2)).await;
    assert_eq!(evt["content"], "queued before start");
    assert!(h.wait_event(Duration::from_millis(200), |e| matches!(e, LiveEvent::Error(_))).await.is_none());
    h.stop().await;
}

#[tokio::test]
async fn transient_startup_failures_get_only_one_retry() {
    let mut h = Harness::start(Opts {
        start_replies: vec![StartReply::CloseBeforeStart, StartReply::CloseBeforeStart],
        ..Opts::default()
    })
    .await;
    let (_, ev) = h.wait_event(Duration::from_secs(6), |e| matches!(e, LiveEvent::Error(_))).await.expect("fails");
    assert!(matches!(ev, LiveEvent::Error(m) if m.contains("before the session started")));
    assert!(h.wait_event(Duration::from_secs(2), is_ended).await.is_some());
    // The first session.start was consumed by Harness::start; exactly one more was sent.
    assert!(h.server.try_expect_client("session.start", Duration::from_millis(500)).await.is_some());
    assert!(h.server.try_expect_client("session.start", Duration::from_millis(500)).await.is_none());
}

#[tokio::test]
async fn tools_rejected_before_start_are_handled_once_the_session_starts() {
    let mut h = Harness::start(Opts {
        interactive: true,
        start_replies: vec![StartReply::ErrorThenStart(json!({
            "type": "invalid_request_error", "code": "responses_validation_failed",
            "message": "Model gpt-6-luna is not available to this project."
        }))],
        ..Opts::default()
    })
    .await;
    let evt = h.server.expect_client("session.instructions.append", Duration::from_secs(2)).await;
    assert!(evt["content"].as_str().unwrap().contains("cannot end the call yourself"));
    let (_, ev) = h.wait_event(Duration::from_secs(2), |e| matches!(e, LiveEvent::Warning(_))).await.unwrap();
    assert!(matches!(ev, LiveEvent::Warning(w) if w.contains("not available to this project")));
    h.stop().await;
}

#[tokio::test]
async fn delegation_schema_rejection_retries_without_tools_and_keeps_queued_commands() {
    let mut h = Harness::start(Opts {
        interactive: true,
        start_replies: vec![StartReply::ErrorThenClose(json!({
            "type": "invalid_request_error", "code": "unknown_parameter",
            "message": "Unknown parameter: 'session.delegation.responses.reasoning'.",
            "param": "session.delegation.responses.reasoning"
        }))],
        pre_commands: vec![commentary("msg_1", "queued before start")],
        ..Opts::default()
    })
    .await;
    let second = h.server.expect_client("session.start", Duration::from_secs(5)).await;
    assert!(second["session"].get("delegation").is_none());
    let instructions = second["session"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("cannot be reached while this call is in progress"));
    let evt = h.server.expect_client("session.commentary.append", Duration::from_secs(2)).await;
    assert_eq!(evt["content"], "queued before start");
    h.stop().await;
}

#[tokio::test]
async fn unrelated_startup_error_fails_without_retry_and_reports_queued_messages() {
    let mut h = Harness::start(Opts {
        interactive: true,
        start_replies: vec![StartReply::ErrorThenClose(json!({
            "type": "invalid_request_error", "code": "invalid_api_key", "message": "Incorrect API key provided: sk-abc***xyz."
        }))],
        pre_commands: vec![commentary("msg_1", "never delivered")],
        ..Opts::default()
    })
    .await;
    let (_, ev) = h
        .wait_event(Duration::from_secs(5), |e| matches!(e, LiveEvent::Error(_)))
        .await
        .expect("startup failure reported");
    assert!(matches!(ev, LiveEvent::Error(msg) if msg.contains("Incorrect API key")));
    let (_, ev) = h.wait_event(Duration::from_secs(2), |e| matches!(e, LiveEvent::MessageNotDelivered { .. })).await.unwrap();
    assert!(matches!(ev, LiveEvent::MessageNotDelivered { id, .. } if id == "msg_1"));
    assert!(h.wait_event(Duration::from_secs(2), is_ended).await.is_some());
    // No second session.start (no silent retry without tools).
    assert!(h.server.try_expect_client("session.start", Duration::from_millis(500)).await.is_none());
}

mod smoke;
