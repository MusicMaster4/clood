//! Optional real-API smoke check of the Rust live-session path.
//!
//! Costs money, so it is `#[ignore]`d. Budget: these two sessions, each hard-capped at
//! 60 s, synthetic audio only. Run explicitly:
//!   CLOOD_PROBE_WAV_DIR=<dir with u2_hangup.wav, u5_order.wav> \
//!     cargo test --lib real_api_smoke -- --ignored --nocapture --test-threads=1
//! The API key is read in-process from the Clood config and never printed.

use super::*;
use crate::calls::{frame_agent_message, AgentMessage, AgentMessageDirection};
use std::collections::VecDeque;
use std::sync::Arc;

/// Hard cap per real-API session.
const SESSION_CAP: Duration = Duration::from_secs(45);
const BASE: &str = "You are Clood, a friendly phone assistant. Speak English.";

fn wav(name: &str) -> Vec<i16> {
    let dir = std::env::var("CLOOD_PROBE_WAV_DIR").expect("set CLOOD_PROBE_WAV_DIR");
    let raw = std::fs::read(std::path::Path::new(&dir).join(format!("{name}.wav"))).unwrap();
    // PCM16 24 kHz mono: samples follow the "data" chunk header.
    let pos = raw.windows(4).position(|w| w == b"data").unwrap();
    pcm_le_bytes_to_samples(&raw[pos + 8..])
}

struct Live {
    clip_tx: mpsc::UnboundedSender<Vec<i16>>,
    cmd_tx: mpsc::Sender<LiveCommand>,
    stop_tx: watch::Sender<bool>,
    events: mpsc::UnboundedReceiver<(Instant, LiveEvent)>,
    last_voice: Arc<std::sync::Mutex<Instant>>,
    t0: Instant,
    transcript: String,
}

impl Live {
    async fn start(allow_end_call: bool, interactive: bool, instructions: &str, opening: &str) -> Self {
        let key = crate::config::real_api_key_for_smoke_tests();
        assert!(!key.trim().is_empty(), "no API key configured");
        let p = LiveSessionParams {
            api_key: ApiKey::new(key),
            voice: "marin".into(),
            instructions: instructions.into(),
            opening_commentary: opening.into(),
            codec: AudioCodec::Adpcm24k,
            allow_end_call,
            interactive,
            ws_url: OPENAI_LIVE_WS_URL.into(),
            log_tag: "smoke".into(),
        };
        let (mic_tx, mic_rx) = mpsc::channel(128);
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (event_tx, mut event_rx) = mpsc::channel(256);
        let (collect_tx, collect_rx) = mpsc::unbounded_channel();
        let (clip_tx, mut clip_rx) = mpsc::unbounded_channel::<Vec<i16>>();
        let t0 = Instant::now();
        let last_voice = Arc::new(std::sync::Mutex::new(t0));
        let lv = Arc::clone(&last_voice);
        tokio::spawn(async move {
            while let Some(ev) = event_rx.recv().await {
                match &ev {
                    LiveEvent::OutputAudioFrame { wire_bytes } => {
                        if f32::from(wire_bytes[1]) / 255.0 > VOICE_LEVEL_THRESHOLD {
                            *lv.lock().unwrap() = Instant::now();
                        }
                    }
                    LiveEvent::SpeakingState { .. } => {}
                    _ => {
                        let _ = collect_tx.send((Instant::now(), ev));
                    }
                }
            }
        });
        // Real-time mic: 20 ms frames, silence unless a clip is playing.
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            let mut current: VecDeque<i16> = VecDeque::new();
            loop {
                tick.tick().await;
                while let Ok(clip) = clip_rx.try_recv() {
                    current.extend(clip);
                }
                let frame: Vec<i16> = (0..480).map(|_| current.pop_front().unwrap_or(0)).collect();
                if mic_tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(run_live_session(p, mic_rx, cmd_rx, stop_rx, event_tx));
        Self {
            clip_tx,
            cmd_tx,
            stop_tx,
            events: collect_rx,
            last_voice,
            t0,
            transcript: String::new(),
        }
    }

    fn t(&self, at: Instant) -> f32 {
        at.duration_since(self.t0).as_secs_f32()
    }

    fn remaining(&self) -> Duration {
        (self.t0 + SESSION_CAP).saturating_duration_since(Instant::now())
    }

    /// Pumps events until `pred` matches (or `within` / the session cap elapses).
    async fn until(
        &mut self,
        within: Duration,
        pred: impl Fn(&LiveEvent, &str) -> bool,
    ) -> Option<(Instant, LiveEvent)> {
        let deadline = Instant::now() + within.min(self.remaining());
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(Some((at, ev))) = tokio::time::timeout(left, self.events.recv()).await else {
                return None;
            };
            match &ev {
                LiveEvent::TranscriptDelta { speaker, delta } => {
                    let label = if speaker == "agent" { "A" } else { "U" };
                    self.transcript.push_str(&format!("[{label}]{delta}"));
                }
                other => println!("  {:6.2}s event {other:?}", self.t(at)),
            }
            if pred(&ev, &self.transcript) {
                return Some((at, ev));
            }
        }
    }

    /// Waits until the agent has spoken and then been quiet for `quiet`.
    async fn wait_agent_quiet(&mut self, quiet: Duration, within: Duration) {
        let deadline = Instant::now() + within.min(self.remaining());
        loop {
            let _ = self.until(Duration::from_millis(200), |_, _| false).await;
            let last = *self.last_voice.lock().unwrap();
            if (last > self.t0 && last.elapsed() >= quiet) || Instant::now() >= deadline {
                return;
            }
        }
    }

    async fn say(&mut self, name: &str) {
        let clip = wav(name);
        let dur = Duration::from_secs_f32(clip.len() as f32 / 24_000.0);
        println!("  {:6.2}s user says {name} ({:.1}s)", self.t(Instant::now()), dur.as_secs_f32());
        self.clip_tx.send(clip).unwrap();
        let _ = self.until(dur, |_, _| false).await;
    }

    async fn finish(mut self) {
        let _ = self.stop_tx.send(true);
        let _ = self
            .until(Duration::from_secs(5), |e, _| matches!(e, LiveEvent::Ended))
            .await;
        println!("  transcript: {}", self.transcript);
    }
}

#[tokio::test]
#[ignore = "real GPT Live API (costs money); run explicitly with --ignored"]
async fn real_api_smoke_1_hangup() {
    let instructions = format!("{BASE}\n\nCall context provided by the calling agent:\nAsk the user whether they want pizza or sushi for dinner tonight. That is the only question.\n\nImportant: You cannot browse the internet or search the web. Keep answers crisp and conversational.");
    let mut live = Live::start(
        true,
        false,
        &instructions,
        "The user just answered the phone. Greet them naturally, briefly state why you are calling based on the context in your instructions, and ask for their input.",
    )
    .await;
    live.wait_agent_quiet(Duration::from_millis(1500), Duration::from_secs(15)).await;
    live.say("u2_hangup").await;
    let hung = live
        .until(Duration::from_secs(30), |e, _| matches!(e, LiveEvent::AgentHangup { .. }))
        .await;
    let last_voice = *live.last_voice.lock().unwrap();
    match &hung {
        Some((at, LiveEvent::AgentHangup { reason })) => println!(
            "RESULT hang-up at {:.2}s via [{reason}], {:.2}s after the agent's last audible frame",
            live.t(*at),
            at.saturating_duration_since(last_voice).as_secs_f32()
        ),
        _ => println!("RESULT no agent hang-up within the cap"),
    }
    live.finish().await;
    let (at, _) = hung.expect("the agent should hang up");
    // The model itself takes 2–4.6 s after its goodbye to call end_call (probe logs; 2.66 s
    // in the first real run), then our quiet window + margin adds 1.6 s. The old code waited
    // for the 15 s cap.
    assert!(at.saturating_duration_since(last_voice) < Duration::from_secs(8));
}

#[tokio::test]
#[ignore = "real GPT Live API (costs money); run explicitly with --ignored"]
async fn real_api_smoke_2_interactive() {
    let instructions = format!("{BASE}\n\nCall context provided by the calling agent:\nThe user may have questions about their online orders. You don't know anything about the orders yourself.\n\nImportant: You cannot browse the internet or search the web. Keep answers crisp and conversational.");
    let mut live = Live::start(
        true,
        true,
        &instructions,
        "The user just answered the phone. Greet them, say you're Clood, and ask how you can help.",
    )
    .await;
    live.wait_agent_quiet(Duration::from_millis(1500), Duration::from_secs(12)).await;
    live.say("u5_order").await;
    let req = live
        .until(Duration::from_secs(15), |e, _| matches!(e, LiveEvent::AgentRequest { .. }))
        .await;
    let Some((_, LiveEvent::AgentRequest { text })) = req else {
        live.finish().await;
        panic!("no ask_agent request");
    };
    println!("RESULT ask_agent request: {text}");
    live.wait_agent_quiet(Duration::from_millis(1200), Duration::from_secs(8)).await;
    let request = AgentMessage {
        direction: AgentMessageDirection::ToAgent,
        id: "req_1".into(),
        text,
        timestamp_ms: 0,
        in_reply_to: None,
        answered: false,
        progress: false,
        delivery: None,
        delivery_error: None,
        reopened: false,
    };
    let content = frame_agent_message(&[request], "Order 42 shipped yesterday and arrives Thursday.", false);
    live.cmd_tx
        .send(LiveCommand::Commentary {
            id: "msg_1".into(),
            content,
        })
        .await
        .unwrap();
    let relayed = live
        .until(Duration::from_secs(15), |_, transcript| {
            transcript.rsplit("[U]").next().is_some_and(|tail| tail.contains("Thursday"))
        })
        .await;
    println!("RESULT answer relayed: {}", relayed.is_some());
    live.finish().await;
    assert!(relayed.is_some(), "the injected answer should be spoken");
}
