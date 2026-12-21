//! The interface as a client sees it, over a private connection without a bus.

use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value as Json;
use transcriber_client::DaemonProxy;
use zbus::connection::Builder;
use zbus::message::Type;
use zbus::MessageStream;

use super::*;
use crate::audio::speech::tests::{noise, speech};
use crate::engine::fake::{config, says, World};
use crate::history::Store;
use crate::providers::{Failure, StreamEvent};

struct Client {
    world:   World,
    proxy:   DaemonProxy<'static>,
    signals: MessageStream,
    _server: Connection,
}

async fn connect(cfg: transcriber_core::config::Config) -> Client {
    let (sink, outgoing) = outbox();
    let dir   = Arc::new(tempfile::tempdir().unwrap());
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let quiet = World::new(config());
    let world = World::with_sink(Ok(cfg), dir, store, quiet.log.clone(), sink);
    let (ours, theirs) = tokio::net::UnixStream::pair().unwrap();
    let interface = Interface::new(world.engine.clone(), reqwest::Client::new());
    let server = Builder::unix_stream(ours).server(zbus::Guid::generate()).unwrap().p2p().serve_at(OBJECT_PATH, interface).unwrap();
    let client = Builder::unix_stream(theirs).p2p();
    let (server, client) = tokio::try_join!(server.build(), client.build()).unwrap();
    let signals = MessageStream::from(&client);
    tokio::spawn(relay(server.clone(), outgoing));
    let proxy = transcriber_client::proxy(&client).await.unwrap();
    Client { world, proxy, signals, _server: server }
}

impl Client {
    /// Signals up to and including the property change to `state`, without
    /// levels: `Name(argument)`.
    async fn signals_until(&mut self, state: &str) -> Vec<String> {
        let mut got = Vec::new();
        let last = format!("CurrentState({state})");
        let collect = async {
            while got.last() != Some(&last) {
                let m = self.signals.next().await.unwrap().unwrap();
                if m.message_type() != Type::Signal {
                    continue;
                }
                let name = m.header().member().unwrap().to_string();
                let body = m.body();
                got.push(match name.as_str() {
                    "AudioLevel" | "HistoryChanged" => continue,
                    "PropertiesChanged" => {
                        let (_, changed, _): (String, HashMap<String, Value>, Vec<String>) = body.deserialize().unwrap();
                        format!("CurrentState({})", String::try_from(changed["CurrentState"].try_clone().unwrap()).unwrap())
                    }
                    "SessionEvent" => {
                        let (_, json): (u64, String) = body.deserialize().unwrap();
                        let json: Json = serde_json::from_str(&json).unwrap();
                        format!("{}({})", json["kind"].as_str().unwrap(), ["state", "text", "message", "reason"].iter().find_map(|k| json[k].as_str()).unwrap())
                    }
                    _ => format!("{name}({})", body.deserialize::<String>().unwrap()),
                });
            }
        };
        if tokio::time::timeout(Duration::from_secs(20), collect).await.is_err() {
            panic!("never came to {state}: {got:?}");
        }
        got
    }

    async fn record(&self, samples: &[i16]) {
        self.proxy.toggle().await.unwrap();
        self.world.mic.hears(samples);
        self.proxy.toggle().await.unwrap();
    }
}

fn state(name: &str) -> [String; 3] {
    [format!("state({name})"), format!("StateChanged({name})"), format!("CurrentState({name})")]
}

fn story(parts: &[&[String]]) -> Vec<String> {
    parts.concat()
}

fn pair(kind: &str, v1: &str, text: &str) -> [String; 2] {
    [format!("{kind}({text})"), format!("{v1}({text})")]
}

#[tokio::test(flavor = "multi_thread")]
async fn success_in_both_vocabularies() {
    let mut cfg = config();
    cfg.polish.enabled = true;
    cfg.polish.min_words = 0;
    let mut c = connect(cfg).await;
    c.record(&speech(1.0, 0.05, 0.0)).await;
    assert_eq!(c.signals_until("Done").await, story(&[
        &state("Recording"), &state("Transcribing"), &state("PostProcessing"),
        &pair("text", "TranscriptionReady", "Polished."), &state("Done"),
    ]));
    assert_eq!(c.proxy.current_state().await.unwrap(), "Done");
    assert_eq!(c.proxy.last_text().await.unwrap(), "Polished.");

    // Retrying, polishing and correcting are silent: scripts paste whatever
    // TranscriptionReady brings.
    let rows: Json = serde_json::from_str(&c.proxy.query_history("", 5, 0).await.unwrap()).unwrap();
    let id = rows[0]["id"].as_i64().unwrap();
    c.proxy.retry_transcription(id, "/etc/passwd").await.unwrap();
    c.proxy.repolish_entry(id).await.unwrap();
    c.proxy.correct_entry(id, "Corrected.").await.unwrap();
    c.proxy.cancel().await.unwrap();
    assert_eq!(c.signals_until("Idle").await, state("Idle"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_is_explained_before_the_state_changes() {
    let mut c = connect(config()).await;
    c.world.on_speech(|_| (0, Err(Failure::permanent("401 invalid API key"))));
    c.record(&speech(1.0, 0.05, 0.0)).await;
    assert_eq!(c.signals_until("Error").await, story(&[
        &state("Recording"), &state("Transcribing"),
        &pair("error", "ErrorOccurred", "Groq: 401 invalid API key"), &state("Error"),
    ]));
}

#[tokio::test(flavor = "multi_thread")]
async fn endings_without_text_say_why() {
    let mut c = connect(config()).await;
    c.record(&noise(1.0, 0.0)).await;
    assert_eq!(c.signals_until("Idle").await, story(&[
        &state("Recording"), &state("Transcribing"),
        &pair("discarded", "SessionDiscarded", "no-speech"), &state("Idle"),
    ]));
    c.proxy.start_recording().await.unwrap();
    assert!(c.proxy.start_recording().await.is_err());
    c.proxy.cancel().await.unwrap();
    assert_eq!(c.signals_until("Idle").await, story(&[
        &state("Recording"), &pair("discarded", "SessionDiscarded", "cancelled"), &state("Idle"),
    ]));
}

#[tokio::test(flavor = "multi_thread")]
async fn live_text_is_sent_both_ways_and_once_more_at_the_end() {
    let mut cfg = config();
    cfg.transcription.provider = "deepgram".into();
    cfg.delivery.mode = transcriber_core::config::DeliveryMode::Type;
    let mut c = connect(cfg).await;
    c.proxy.toggle().await.unwrap();
    c.world.mic.hears(&speech(1.0, 0.05, 0.0));
    let (_audio, events) = c.world.speech.stream.lock().unwrap().take().unwrap();
    events.send(StreamEvent::Text("One.".into())).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    c.proxy.toggle().await.unwrap();
    events.send(StreamEvent::Finished).unwrap();
    assert_eq!(c.signals_until("Done").await, story(&[
        &state("Recording"), &pair("chunk", "TranscriptionChunk", "One."), &state("Streaming"),
        &pair("text", "TranscriptionReady", "One."), &state("Done"),
    ]));
}

#[tokio::test(flavor = "multi_thread")]
async fn every_method_of_the_client_works() {
    let mut c = connect(config()).await;
    c.world.on_speech(|_| says("open accu dose"));
    c.record(&speech(1.0, 0.05, 0.0)).await;
    c.signals_until("Done").await;
    let p = &c.proxy;
    assert_eq!(p.version().await.unwrap(), env!("CARGO_PKG_VERSION"));
    let rows: Json = serde_json::from_str(&p.query_history("ACCU", 5, 0).await.unwrap()).unwrap();
    let id = rows[0]["id"].as_i64().unwrap();
    let keys: Vec<&str> = rows[0].as_object().unwrap().keys().map(String::as_str).collect();
    let mut want = vec!["id", "timestamp", "text", "text_original", "status", "error", "audio_path", "duration_ms", "app", "provider", "delivery"];
    want.sort_unstable();
    assert_eq!(keys, want);
    assert_eq!(p.correct_entry(id, "Now open AccuDose").await.unwrap(), ["AccuDose"]);
    p.add_vocabulary(&["AccuDose"]).await.unwrap();
    p.set_session_app(1, "x").await.unwrap();
    p.report_delivery(1, "pasted", "").await.unwrap();
    assert_eq!(p.list_microphones().await.unwrap(), ["Headset"]);
    p.reload_config().await.unwrap();
    assert!(p.recover_last().await.is_err());
    let checks: Json = serde_json::from_str(&p.test_connections().await.unwrap()).unwrap();
    assert!(checks[0]["name"].is_string());

    let old: String = p.inner().call("GetHistory", &(5u32,)).await.unwrap();
    let old: Json = serde_json::from_str(&old).unwrap();
    assert_eq!(old[0]["status"], "ok");
    assert!(old[0]["wav_path"].as_str().unwrap().ends_with(".flac"));
    p.delete_history_entry(id).await.unwrap();
    p.clear_history().await.unwrap();
    assert_eq!(p.query_history("", 5, 0).await.unwrap(), "[]");
}

#[test]
fn version_1_sees_two_outcomes() {
    let entry = Entry {
        id: 1, timestamp: 2, text: String::new(), text_original: None, status: "cancelled".into(), error: None, audio_path: None,
        duration_ms: None, app: None, provider: None, delivery: None,
    };
    let old = v1_entry(entry);
    assert_eq!((&old["status"], &old["error"]), (&json!("failed"), &json!("cancelled")));
    assert_eq!(old.as_object().unwrap().len(), 7);
}

#[test]
fn calls_take_effect_in_the_order_they_were_made() {
    // The runtime is what keeps them in order, so use the real one.
    let rounds = async {
        let Client { world: _world, proxy, mut signals, _server } = connect(config()).await;
        // Unread signals would hold up the connection.
        tokio::spawn(async move { while signals.next().await.is_some() {} });
        for round in 0..300 {
            proxy.inner().call_noreply("StartRecording", &()).await.unwrap();
            proxy.inner().call_noreply("StopRecording", &()).await.unwrap();
            // Answered after the two before it have at least begun.
            assert_ne!(proxy.current_state().await.unwrap(), "Recording", "round {round}");
            proxy.cancel().await.unwrap();
        }
    };
    crate::runtime().unwrap().block_on(async { tokio::time::timeout(Duration::from_secs(30), rounds).await.expect("no hang") });
}
