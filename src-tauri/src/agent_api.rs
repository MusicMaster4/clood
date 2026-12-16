use axum::{
    extract::{
        rejection::{JsonRejection, QueryRejection},
        Path, Query, State,
    },
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use crate::calls::{
    validate_start_request, AgentEventsOutcome, AppState, CallRecord, PostAgentMessageError,
    StartCallRequest,
};

#[derive(Debug, Deserialize)]
struct ListQuery {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct WaitQuery {
    timeout_sec: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct EventsQuery {
    timeout_sec: Option<u64>,
    after: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct MessageBody {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    in_reply_to: Option<String>,
    #[serde(default)]
    progress: Option<bool>,
}

/// Default and bounds for the `/events` long-poll window.
const EVENTS_DEFAULT_TIMEOUT_SEC: u64 = 25;
const EVENTS_MIN_TIMEOUT_SEC: u64 = 1;
const EVENTS_MAX_TIMEOUT_SEC: u64 = 55;

fn error_json(status: StatusCode, message: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "ok": false, "error": message.into() })))
}

/// Adds `warnings` (when non-empty) and `invalidated` (when set) at the top level.
fn add_call_flags(body: &mut serde_json::Map<String, Value>, call: &CallRecord) {
    if !call.warnings.is_empty() {
        body.insert("warnings".into(), json!(call.warnings));
    }
    if let Some(tag) = &call.invalidated {
        body.insert("invalidated".into(), json!(tag));
    }
}

/// The final-call payload shared by `POST /calls` (wait), `/wait` and terminal `/events`.
fn finished_call_json(call: &CallRecord) -> serde_json::Map<String, Value> {
    let value = json!({
        "ok": true,
        "call_id": call.call_id,
        "status": call.status,
        "duration_sec": call.duration_sec,
        "transcript": call.transcript,
        "transcript_text": call.transcript_text,
        "error": call.error,
        "ended_by": call.ended_by,
        "call": call
    });
    let mut map = match value {
        Value::Object(map) => map,
        _ => unreachable!("json! object literal"),
    };
    add_call_flags(&mut map, call);
    map
}

async fn health() -> impl IntoResponse {
    Json(json!({
        "ok": true,
        "app": "clood",
        "version": env!("CARGO_PKG_VERSION"),
        "model": "gpt-live-1.1"
    }))
}

async fn api_status(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let st = state.status().await;
    let cfg = state.config.read().await.clone();
    let openai_configured = !cfg.openai_api_key.trim().is_empty();
    // The authenticated phone connection is the transport start_call uses.
    let ready = st.phone_connected && openai_configured && st.active_call.is_none();

    Json(json!({
        "ok": true,
        "ready_to_call": ready,
        "model": "gpt-live-1.1",
        "agent_name": cfg.agent_name,
        "voice": cfg.voice,
        "orb_color": cfg.orb_color,
        "tailscale": st.tailscale,
        "phone_connected": st.phone_connected,
        "phone_device_name": st.phone_device_name,
        "openai_configured": openai_configured,
        "active_call": st.active_call
    }))
}

async fn create_call(
    State(state): State<Arc<AppState>>,
    Json(req): Json<StartCallRequest>,
) -> impl IntoResponse {
    if let Err(err) = validate_start_request(&req) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": err })));
    }
    // Interactive calls are followed through /events, so they don't block by default.
    let wait = req.wait.unwrap_or(!req.interactive.unwrap_or(false));
    let max_wait = req.max_duration_sec.unwrap_or(900) + req.ring_timeout_sec.unwrap_or(45) + 30;

    let (record, _rx) = match state.start_call(req).await {
        Ok(pair) => pair,
        Err(err) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "ok": false, "error": err })),
            );
        }
    };

    if !wait {
        return (
            StatusCode::ACCEPTED,
            Json(json!({
                "ok": true,
                "call_id": record.call_id,
                "status": record.status,
                "call": record
            })),
        );
    }

    match state.wait_for_call(&record.call_id, max_wait).await {
        Ok(completed) => (
            StatusCode::OK,
            Json(Value::Object(finished_call_json(&completed))),
        ),
        Err(err) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({
                "ok": false,
                "call_id": record.call_id,
                "error": err
            })),
        ),
    }
}

async fn get_calls(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListQuery>,
) -> impl IntoResponse {
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let calls = state.list_calls(limit).await;
    Json(json!({ "ok": true, "calls": calls }))
}

async fn get_call(
    State(state): State<Arc<AppState>>,
    Path(call_id): Path<String>,
) -> impl IntoResponse {
    match state.get_call(&call_id).await {
        Some(call) => (StatusCode::OK, Json(json!({ "ok": true, "call": call }))),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "Call not found" })),
        ),
    }
}

async fn wait_call(
    State(state): State<Arc<AppState>>,
    Path(call_id): Path<String>,
    Query(query): Query<WaitQuery>,
) -> impl IntoResponse {
    let timeout_sec = query.timeout_sec.unwrap_or(1800).clamp(5, 3600);
    match state.wait_for_call(&call_id, timeout_sec).await {
        Ok(call) => (StatusCode::OK, Json(Value::Object(finished_call_json(&call)))),
        Err(err) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({ "ok": false, "error": err })),
        ),
    }
}

/// Long-poll for requests from the voice agent during an interactive call.
async fn call_events(
    State(state): State<Arc<AppState>>,
    Path(call_id): Path<String>,
    query: Result<Query<EventsQuery>, QueryRejection>,
) -> (StatusCode, Json<Value>) {
    let Ok(Query(query)) = query else {
        return error_json(
            StatusCode::BAD_REQUEST,
            "Invalid query: timeout_sec and after must be non-negative integers",
        );
    };
    let timeout_sec = query
        .timeout_sec
        .unwrap_or(EVENTS_DEFAULT_TIMEOUT_SEC)
        .clamp(EVENTS_MIN_TIMEOUT_SEC, EVENTS_MAX_TIMEOUT_SEC);
    match state
        .poll_agent_events(&call_id, Duration::from_secs(timeout_sec), query.after)
        .await
    {
        AgentEventsOutcome::NotFound => error_json(StatusCode::NOT_FOUND, "Call not found"),
        AgentEventsOutcome::Live {
            record,
            requests,
            next_after,
            timed_out,
            ending,
        } => {
            let mut body = match json!({
                "ok": true,
                "call_id": record.call_id,
                "status": record.status,
                "call_ended": false,
                "timed_out": timed_out,
                "ending": ending,
                "requests": requests,
                "next_after": next_after,
                "transcript_text": record.transcript_text
            }) {
                Value::Object(map) => map,
                _ => unreachable!("json! object literal"),
            };
            add_call_flags(&mut body, &record);
            (StatusCode::OK, Json(Value::Object(body)))
        }
        AgentEventsOutcome::Ended {
            record,
            requests,
            next_after,
        } => {
            let mut body = finished_call_json(&record);
            body.insert("call_ended".into(), json!(true));
            body.insert("timed_out".into(), json!(false));
            body.insert("requests".into(), json!(requests));
            body.insert("next_after".into(), json!(next_after));
            (StatusCode::OK, Json(Value::Object(body)))
        }
    }
}

/// Sends a message from the calling agent into a live interactive call.
async fn post_call_message(
    State(state): State<Arc<AppState>>,
    Path(call_id): Path<String>,
    body: Result<Json<MessageBody>, JsonRejection>,
) -> (StatusCode, Json<Value>) {
    let body = match body {
        Ok(Json(body)) => body,
        Err(rejection) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                format!("Invalid JSON body: {}", rejection.body_text()),
            )
        }
    };
    let text = body.text.unwrap_or_default();
    match state
        .post_agent_message(
            &call_id,
            &text,
            body.in_reply_to.as_deref(),
            body.progress.unwrap_or(false),
        )
        .await
    {
        Ok(posted) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "message_id": posted.message_id,
                "answered": posted.answered
            })),
        ),
        Err(PostAgentMessageError::BadRequest(msg)) => error_json(StatusCode::BAD_REQUEST, msg),
        Err(PostAgentMessageError::NotFound) => error_json(StatusCode::NOT_FOUND, "Call not found"),
        Err(PostAgentMessageError::NotActive(status)) => error_json(
            StatusCode::CONFLICT,
            format!("Call is not active (status: {status})"),
        ),
        Err(PostAgentMessageError::Busy) => error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many messages are queued for this call; retry in a few seconds",
        ),
    }
}

async fn hangup_call(
    State(state): State<Arc<AppState>>,
    Path(call_id): Path<String>,
) -> impl IntoResponse {
    match state.hangup_call(Some(&call_id)).await {
        Some(call) => (StatusCode::OK, Json(json!({ "ok": true, "call": call }))),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "No matching active call" })),
        ),
    }
}

/// Runs the local Agent HTTP API strictly on 127.0.0.1 (loopback only).
pub async fn run_agent_api(state: Arc<AppState>) {
    let port = state.config.read().await.api_port;
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let app = router(state);

    match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => {
            crate::logger::log(format!("agent API listening on {addr}"));
            let _ = axum::serve(listener, app).await;
        }
        Err(e) => crate::logger::log(format!("agent API could not bind {addr}: {e}")),
    }
}

fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/status", get(api_status))
        .route("/api/v1/calls", get(get_calls).post(create_call))
        .route("/api/v1/calls/{id}", get(get_call))
        .route("/api/v1/calls/{id}/wait", get(wait_call))
        .route("/api/v1/calls/{id}/events", get(call_events))
        .route("/api/v1/calls/{id}/messages", post(post_call_message))
        .route("/api/v1/calls/{id}/hangup", post(hangup_call))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::ConnectedPhone;
    use crate::tailscale::TailscaleInfo;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn connected_phone_is_ready_while_tailscale_is_starting() {
        let state = AppState::new();
        state.config.write().await.openai_api_key = "test-key".into();
        *state.tailscale.write().await = TailscaleInfo {
            ipv4: Some("100.64.0.1".into()),
            error: Some("Tailscale state: Starting".into()),
            ..Default::default()
        };

        let Json(before) = api_status(State(Arc::clone(&state))).await;
        assert_eq!(before["ready_to_call"], false);

        let (tx, _rx) = mpsc::channel(1);
        *state.phone.lock().await = Some(ConnectedPhone {
            conn_id: "test-connection".into(),
            device_name: "Test phone".into(),
            tx,
        });

        let Json(after) = api_status(State(state)).await;
        assert_eq!(after["tailscale"]["available"], false);
        assert_eq!(after["ready_to_call"], true);
    }

    // --- HTTP-level tests of the bridge endpoints (real router, real sockets) ----------

    use crate::calls::test_support::{
        ack_all_messages, fail_message_for_test, forget_waiter, mark_ending_for_test, seed_call,
    };
    use crate::calls::CallStatus;
    use crate::openai_live::LiveCommand;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::Instant;

    async fn serve(state: Arc<AppState>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router(state)).await;
        });
        addr
    }

    /// Minimal HTTP/1.1 client: returns (status, JSON body).
    async fn http(addr: SocketAddr, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8(raw).unwrap();
        let status: u16 = text.split_whitespace().nth(1).unwrap().parse().unwrap();
        let (head, payload) = text.split_once("\r\n\r\n").unwrap();
        let payload = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
            dechunk(payload)
        } else {
            payload.to_string()
        };
        (status, serde_json::from_str(&payload).unwrap_or(Value::String(payload)))
    }

    fn dechunk(mut s: &str) -> String {
        let mut out = String::new();
        while let Some((size, rest)) = s.split_once("\r\n") {
            let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
            if n == 0 {
                break;
            }
            out.push_str(&rest[..n]);
            s = &rest[n + 2..];
        }
        out
    }

    fn test_call_id(prefix: &str) -> String {
        format!("test_api_{prefix}_{}", uuid::Uuid::new_v4().simple())
    }

    #[test]
    fn start_call_request_accepts_interactive() {
        let req: StartCallRequest = serde_json::from_value(json!({"context": "x", "interactive": true, "wait": false})).unwrap();
        assert_eq!(req.interactive, Some(true));
        let req: StartCallRequest = serde_json::from_value(json!({"context": "x"})).unwrap();
        assert_eq!(req.interactive, None);
    }

    #[tokio::test]
    async fn events_and_messages_over_http() {
        let state = AppState::new();
        let call_id = test_call_id("flow");
        let (mut cmd_rx, _done) = seed_call(&state, &call_id, CallStatus::Active).await;
        let addr = serve(Arc::clone(&state)).await;
        let events = format!("/api/v1/calls/{call_id}/events");
        let messages = format!("/api/v1/calls/{call_id}/messages");

        // Nothing yet: holds for timeout_sec, then timed_out with empty requests.
        let started = Instant::now();
        let (code, body) = http(addr, "GET", &format!("{events}?timeout_sec=1"), None).await;
        assert_eq!(code, 200);
        assert!(started.elapsed() >= Duration::from_millis(900));
        assert_eq!(body["ok"], true);
        assert_eq!(body["call_id"], call_id.as_str());
        assert_eq!(body["status"], "active");
        assert_eq!(body["call_ended"], false);
        assert_eq!(body["timed_out"], true);
        assert_eq!(body["ending"], false);
        assert_eq!(body["requests"], json!([]));
        assert_eq!(body["next_after"], 0);
        assert!(body["transcript_text"].as_str().unwrap().contains("quick question about the deploy"));

        // A request arriving mid-poll wakes it up.
        let adder = Arc::clone(&state);
        let adder_id = call_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            adder.add_agent_request(&adder_id, "Is the recording complete?").await;
        });
        let started = Instant::now();
        let (code, body) = http(addr, "GET", &format!("{events}?timeout_sec=30"), None).await;
        assert_eq!(code, 200);
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(body["timed_out"], false);
        let req = &body["requests"][0];
        assert_eq!(req["request_id"], "req_1");
        assert_eq!(req["seq"], 1);
        assert_eq!(req["text"], "Is the recording complete?");
        assert_eq!(req["answered"], false);
        assert_eq!(req["reopened"], false);
        assert!(req["delivery_error"].is_null());
        assert!(req["timestamp_ms"].as_u64().unwrap() > 0);
        assert_eq!(body["next_after"], 1);

        // Idempotent re-delivery while unanswered (returns immediately).
        let (_, again) = http(addr, "GET", &events, None).await;
        assert_eq!(again["requests"][0]["request_id"], "req_1");
        // after=1: nothing newer → holds, then times out.
        let (_, newer) = http(addr, "GET", &format!("{events}?timeout_sec=1&after=1"), None).await;
        assert_eq!(newer["timed_out"], true);
        assert_eq!(newer["next_after"], 1);

        // Progress note.
        let (code, body) = http(addr, "POST", &messages, Some(json!({"text": "Checking now.", "in_reply_to": "req_1", "progress": true}))).await;
        assert_eq!(code, 200);
        assert_eq!(body, json!({"ok": true, "message_id": "msg_1", "answered": []}));
        let LiveCommand::Commentary { content, .. } = cmd_rx.try_recv().unwrap();
        assert!(content.starts_with("Progress note"));

        // Answer.
        let (code, body) = http(addr, "POST", &messages, Some(json!({"text": "Yes, 42 minutes, no gaps.", "in_reply_to": "req_1"}))).await;
        assert_eq!(code, 200);
        assert_eq!(body, json!({"ok": true, "message_id": "msg_2", "answered": ["req_1"]}));
        let LiveCommand::Commentary { content, .. } = cmd_rx.try_recv().unwrap();
        assert!(content.contains("\"Is the recording complete?\""));
        assert!(content.contains("Yes, 42 minutes, no gaps."));

        // Already answered → 200, answered [].
        let (code, body) = http(addr, "POST", &messages, Some(json!({"text": "Again.", "in_reply_to": "req_1"}))).await;
        assert_eq!(code, 200);
        assert_eq!(body["answered"], json!([]));
        cmd_rx.try_recv().unwrap();

        // Errors.
        let (code, body) = http(addr, "POST", &messages, Some(json!({"text": "x", "in_reply_to": "req_9"}))).await;
        assert_eq!((code, body), (400, json!({"ok": false, "error": "Unknown request id: req_9"})));
        let (code, body) = http(addr, "POST", &messages, Some(json!({"text": "  "}))).await;
        assert_eq!(code, 400);
        assert_eq!(body["ok"], false);
        let (code, body) = http(addr, "POST", &messages, Some(json!({}))).await;
        assert_eq!(code, 400);
        assert_eq!(body["ok"], false);
        let long = "palavra ".repeat(200);
        let (code, body) = http(addr, "POST", &messages, Some(json!({"text": long}))).await;
        assert_eq!(code, 400);
        assert!(body["error"].as_str().unwrap().contains("shorten"));
        let (code, body) = http(addr, "POST", "/api/v1/calls/call_nope/messages", Some(json!({"text": "hi"}))).await;
        assert_eq!((code, body), (404, json!({"ok": false, "error": "Call not found"})));
        let (code, body) = http(addr, "GET", "/api/v1/calls/call_nope/events?timeout_sec=1", None).await;
        assert_eq!((code, body), (404, json!({"ok": false, "error": "Call not found"})));
        let (code, _) = http(addr, "GET", &format!("{events}?after=-1"), None).await;
        assert_eq!(code, 400);

        // GPT Live acknowledged the messages; a second request stays unanswered; the call ends.
        ack_all_messages(&state, &call_id).await;
        state.add_agent_request(&call_id, "Also run the tests").await;
        let finisher = Arc::clone(&state);
        let finish_id = call_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            finisher.finish_call(&finish_id, CallStatus::Completed, None, false).await;
        });
        let started = Instant::now();
        let (code, body) = http(addr, "GET", &format!("{events}?timeout_sec=30&after=2"), None).await;
        assert_eq!(code, 200);
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(body["call_ended"], true);
        assert_eq!(body["status"], "completed");
        assert_eq!(body["requests"].as_array().unwrap().len(), 1);
        assert_eq!(body["requests"][0]["request_id"], "req_2");
        for key in ["duration_sec", "transcript", "transcript_text", "error", "ended_by", "call"] {
            assert!(body.get(key).is_some(), "terminal payload is missing {key}");
        }
        let agent_messages = body["call"]["agent_messages"].as_array().unwrap();
        assert_eq!(agent_messages.len(), 5);
        assert_eq!(agent_messages[0]["direction"], "to_agent");
        assert_eq!(agent_messages[0]["answered"], true);
        assert_eq!(agent_messages[1]["direction"], "to_call");
        assert_eq!(agent_messages[1]["progress"], true);
        assert_eq!(agent_messages[2]["in_reply_to"], "req_1");
        assert_eq!(agent_messages[2]["delivery"], "delivered");
        assert!(agent_messages[0].get("delivery").is_none(), "delivery is only for to_call entries");
        assert_eq!(body["call"]["interactive"], true);

        // Messages after the end: 409.
        let (code, body) = http(addr, "POST", &messages, Some(json!({"text": "late"}))).await;
        assert_eq!((code, body), (409, json!({"ok": false, "error": "Call is not active (status: completed)"})));

        // Persisted record (app restarted): still answers the terminal payload.
        forget_waiter(&state, &call_id).await;
        let (code, body) = http(addr, "GET", &events, None).await;
        assert_eq!(code, 200);
        assert_eq!(body["call_ended"], true);
        assert_eq!(body["requests"][0]["request_id"], "req_2");
        let (code, body) = http(addr, "GET", &format!("/api/v1/calls/{call_id}/wait?timeout_sec=5"), None).await;
        assert_eq!(code, 200);
        assert_eq!(body["call"]["agent_messages"].as_array().unwrap().len(), 5);

        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn interactive_calls_do_not_block_by_default_and_opening_is_bounded() {
        let state = AppState::new();
        state.config.write().await.openai_api_key = "test-key".into();
        let (tx, _phone_rx) = mpsc::channel(8);
        *state.phone.lock().await = Some(ConnectedPhone {
            conn_id: "c".into(),
            device_name: "Phone".into(),
            tx,
        });
        let addr = serve(Arc::clone(&state)).await;

        let long = "x".repeat(crate::calls::MAX_OPENING_LINE_CHARS + 1);
        let (code, body) = http(addr, "POST", "/api/v1/calls", Some(json!({"context": "c", "opening_line": long, "interactive": true}))).await;
        assert_eq!(code, 400);
        assert!(body["error"].as_str().unwrap().contains("opening_line is too long"));

        let started = Instant::now();
        let (code, body) = http(addr, "POST", "/api/v1/calls", Some(json!({"context": "c", "interactive": true}))).await;
        assert_eq!(code, 202, "{body}");
        assert!(started.elapsed() < Duration::from_secs(2));
        let call_id = body["call_id"].as_str().unwrap().to_string();
        assert_eq!(body["status"], "ringing");
        assert_eq!(body["call"]["interactive"], true);
        state.hangup_call(Some(&call_id)).await;
        *state.phone.lock().await = None;
        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn warnings_and_invalidation_are_top_level() {
        let state = AppState::new();
        let addr = serve(Arc::clone(&state)).await;

        let call_id = test_call_id("warn");
        let (_cmd_rx, _done) = seed_call(&state, &call_id, CallStatus::Active).await;
        let (event_tx, event_rx) = mpsc::channel(4);
        let bridge = tokio::spawn(Arc::clone(&state).run_live_event_bridge_for_test(call_id.clone(), event_rx));
        event_tx.send(crate::openai_live::LiveEvent::Warning("GPT Live ended the session itself (reason: expired)".into())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (_, live) = http(addr, "GET", &format!("/api/v1/calls/{call_id}/events?timeout_sec=1"), None).await;
        assert_eq!(live["warnings"][0], "GPT Live ended the session itself (reason: expired)");
        event_tx.send(crate::openai_live::LiveEvent::Ended).await.unwrap();
        bridge.await.unwrap();
        let (_, body) = http(addr, "GET", &format!("/api/v1/calls/{call_id}/wait?timeout_sec=5"), None).await;
        assert_eq!(body["warnings"].as_array().unwrap().len(), 1);
        assert!(body.get("invalidated").is_none());
        let _ = state.delete_call(&call_id);

        let call_id = test_call_id("invalid");
        let (_cmd_rx, _done) = seed_call(&state, &call_id, CallStatus::Active).await;
        state.add_agent_request(&call_id, "Delete the branch").await;
        state.handle_phone_hangup(&call_id, Some("redial_10m")).await;
        let (_, events) = http(addr, "GET", &format!("/api/v1/calls/{call_id}/events"), None).await;
        assert_eq!(events["call_ended"], true);
        assert_eq!(events["invalidated"], "redial_10m");
        assert_eq!(events["requests"], json!([]));
        assert!(events.get("warnings").is_none());
        let (_, wait) = http(addr, "GET", &format!("/api/v1/calls/{call_id}/wait?timeout_sec=5"), None).await;
        assert_eq!(wait["invalidated"], "redial_10m");
        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn undelivered_answer_is_visible_in_events() {
        let state = AppState::new();
        let call_id = test_call_id("undelivered");
        let (_cmd_rx, _done) = seed_call(&state, &call_id, CallStatus::Active).await;
        let addr = serve(Arc::clone(&state)).await;
        let events = format!("/api/v1/calls/{call_id}/events");
        state.add_agent_request(&call_id, "Is it done?").await;
        http(addr, "GET", &events, None).await;
        let (code, _) = http(addr, "POST", &format!("/api/v1/calls/{call_id}/messages"), Some(json!({"text": "Yes.", "in_reply_to": "req_1"}))).await;
        assert_eq!(code, 200);
        // The voice agent starts hanging up and the answer is dropped.
        mark_ending_for_test(&state, &call_id).await;
        fail_message_for_test(&state, &call_id, "msg_1", "the call is ending").await;
        let (code, body) = http(addr, "GET", &events, None).await;
        assert_eq!(code, 200);
        assert_eq!(body["status"], "active");
        assert_eq!(body["ending"], true);
        assert_eq!(body["requests"][0]["request_id"], "req_1");
        assert_eq!(body["requests"][0]["reopened"], true);
        assert_eq!(body["requests"][0]["delivery_error"], "the call is ending");
        let (code, body) = http(addr, "POST", &format!("/api/v1/calls/{call_id}/messages"), Some(json!({"text": "Yes."}))).await;
        assert_eq!((code, body), (409, json!({"ok": false, "error": "Call is not active (status: ending)"})));
        state.finish_call(&call_id, CallStatus::Completed, None, false).await;
        let (_, body) = http(addr, "GET", &events, None).await;
        assert_eq!(body["call_ended"], true);
        assert_eq!(body["requests"][0]["reopened"], true);
        assert_eq!(body["requests"][0]["delivery_error"], "the call is ending");
        let _ = state.delete_call(&call_id);
    }

    #[tokio::test]
    async fn ringing_call_events_hold_and_messages_conflict() {
        let state = AppState::new();
        let call_id = test_call_id("ringing");
        let _keep = seed_call(&state, &call_id, CallStatus::Ringing).await;
        let addr = serve(Arc::clone(&state)).await;
        let (code, body) = http(addr, "GET", &format!("/api/v1/calls/{call_id}/events?timeout_sec=0"), None).await;
        assert_eq!(code, 200);
        assert_eq!(body["status"], "ringing");
        assert_eq!(body["timed_out"], true);
        let (code, body) = http(addr, "POST", &format!("/api/v1/calls/{call_id}/messages"), Some(json!({"text": "hi"}))).await;
        assert_eq!((code, body), (409, json!({"ok": false, "error": "Call is not active (status: ringing)"})));
        state.finish_call(&call_id, CallStatus::Missed, None, false).await;
        let (_, body) = http(addr, "GET", &format!("/api/v1/calls/{call_id}/events"), None).await;
        assert_eq!(body["call_ended"], true);
        assert_eq!(body["status"], "missed");
        assert_eq!(body["requests"], json!([]));
        let _ = state.delete_call(&call_id);
    }
}
