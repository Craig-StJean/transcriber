//! A stand-in for the daemon with made-up history, for working on the
//! settings app without a microphone or any provider. Run it on a private bus,
//! with XDG_CONFIG_HOME pointing somewhere harmless:
//!
//!     dbus-run-session -- sh -c 'fake_daemon & transcriber-settings'
//!
//! `FAKE_ENTRIES` is how many history entries to begin with (120) and
//! `FAKE_VERSION` the version to report. `org.transcriber.Fake` on the same
//! object makes things happen: `Add(text)`, `Error(message)`.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};
use transcriber_core::config;
use transcriber_core::dbus::{OBJECT_PATH, SERVICE_NAME};
use transcriber_core::event::Event;
use transcriber_core::session::State;
use transcriber_core::vocabulary;
use zbus::fdo::Error::Failed;
use zbus::object_server::{InterfaceRef, SignalEmitter};
use zbus::{fdo, interface};

const TEXTS: [&str; 6] = [
    "Can you move the meeting to Thursday afternoon? I have a dentist appointment on Wednesday that I can't shift.",
    "Rename the pump controller module and update the tests.",
    "Thanks, that looks good to me.",
    "The settings window should remember which page was open. While you're at it, check that the list keeps its \
     place when a new entry arrives, because it's annoying to be thrown back to the top in the middle of reading \
     something further down.",
    "Add <b>bold</b> & \"quotes\" to the escaping test.",
    "Remind me to order the 3/4 inch fittings for the accu dose rig before Friday.",
];
const APPS: [&str; 4] = ["com.mitchellh.ghostty", "firefox", "org.mozilla.Thunderbird", "code"];

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
}

fn entry(id: i64, timestamp: i64, text: &str) -> Value {
    let n = id as usize;
    let delivery = ["pasted", "pasted", "typed", "copied", "failed"][n % 5];
    json!({
        "id": id, "timestamp": timestamp, "text": text,
        "text_original": n.is_multiple_of(3).then(|| text.to_lowercase().replace([',', '.', '?'], "")),
        "status": "ok", "error": null, "audio_path": audio(), "duration_ms": 1800 + 97 * text.len(),
        "app": APPS.get(n % APPS.len()), "provider": "Groq",
        "delivery": delivery,
    })
}

/// Some file that exists, so that the app offers to play it.
fn audio() -> String {
    config::config_path().to_string_lossy().into_owned()
}

fn history(count: i64) -> Vec<Value> {
    let mut all: Vec<Value> = (1..=count)
        .rev()
        .map(|id| entry(id, now() - (count - id) * (count - id) * 90 - 20, TEXTS[id as usize % TEXTS.len()]))
        .collect();
    let mut spoil = |at: usize, status: &str, error: Option<&str>| {
        if let Some(e) = all.get_mut(at) {
            e["status"] = status.into();
            e["error"] = error.into();
            e["text"] = "".into();
            e["text_original"] = Value::Null;
            e["delivery"] = Value::Null;
        }
    };
    spoil(1, "failed", Some("Groq: 401 invalid API key. Check the key under Providers."));
    spoil(3, "interrupted", None);
    spoil(4, "cancelled", None);
    all
}

struct Fake {
    entries: Mutex<Vec<Value>>,
}

fn failed(e: impl std::fmt::Display) -> fdo::Error {
    Failed(e.to_string())
}

impl Fake {
    fn edit(&self, id: i64, f: impl FnOnce(&mut Value)) -> fdo::Result<()> {
        let mut all = self.entries.lock().unwrap();
        f(all.iter_mut().find(|e| e["id"] == id).ok_or_else(|| failed("there is no such entry"))?);
        Ok(())
    }
}

#[interface(name = "org.transcriber.Daemon")]
impl Fake {
    async fn query_history(&self, query: &str, limit: u32, before_id: i64) -> String {
        let query = query.to_lowercase();
        let all = self.entries.lock().unwrap();
        let page: Vec<&Value> = all
            .iter()
            .filter(|e| before_id == 0 || e["id"].as_i64() < Some(before_id))
            .filter(|e| e["text"].as_str().is_some_and(|t| t.to_lowercase().contains(&query)))
            .take(limit as usize)
            .collect();
        serde_json::to_string(&page).unwrap()
    }

    async fn retry_transcription(
        &self,
        id: i64,
        _wav: &str,
        #[zbus(signal_emitter)] to: SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let text = "This time it worked.";
        self.edit(id, |e| {
            e["text"] = text.into();
            e["status"] = "ok".into();
            e["error"] = Value::Null;
        })?;
        Self::history_changed(&to).await?;
        Ok(text.into())
    }

    async fn repolish_entry(&self, id: i64, #[zbus(signal_emitter)] to: SignalEmitter<'_>) -> fdo::Result<String> {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if config::load().map_err(failed)?.polisher().is_none_or(|(_, p)| p.problem().is_some()) {
            return Err(failed("the polishing provider isn't set up"));
        }
        let mut text = String::new();
        self.edit(id, |e| {
            let raw = e["text_original"].as_str().unwrap_or(e["text"].as_str().unwrap_or_default()).to_string();
            text = format!("{raw} (polished)");
            e["text_original"] = raw.into();
            e["text"] = text.clone().into();
        })?;
        Self::history_changed(&to).await?;
        Ok(text)
    }

    async fn correct_entry(
        &self,
        id: i64,
        text: &str,
        #[zbus(signal_emitter)] to: SignalEmitter<'_>,
    ) -> fdo::Result<Vec<String>> {
        let mut before = String::new();
        self.edit(id, |e| {
            before = e["text"].as_str().unwrap_or_default().to_string();
            e["text"] = text.into();
        })?;
        Self::history_changed(&to).await?;
        Ok(vocabulary::suggest(&before, text, &config::load().map_err(failed)?.vocabulary.terms))
    }

    async fn delete_history_entry(&self, id: i64, #[zbus(signal_emitter)] to: SignalEmitter<'_>) -> fdo::Result<()> {
        self.entries.lock().unwrap().retain(|e| e["id"] != id);
        Ok(Self::history_changed(&to).await?)
    }

    async fn clear_history(&self, #[zbus(signal_emitter)] to: SignalEmitter<'_>) -> fdo::Result<()> {
        self.entries.lock().unwrap().clear();
        Ok(Self::history_changed(&to).await?)
    }

    async fn add_vocabulary(&self, terms: Vec<String>) -> fdo::Result<()> {
        config::update(|c| {
            for t in &terms {
                if !c.vocabulary.terms.contains(t) {
                    c.vocabulary.terms.push(t.clone());
                }
            }
        })
        .map(drop)
        .map_err(failed)
    }

    async fn list_microphones(&self) -> Vec<String> {
        vec!["Built-in Audio Analog Stereo".into(), "Blue Yeti".into()]
    }

    async fn test_connections(&self) -> fdo::Result<String> {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let cfg = config::load().map_err(failed)?;
        let polisher = cfg.polisher().filter(|_| cfg.polish.enabled);
        let results: Vec<Value> = [("Transcription", cfg.transcriber()), ("Fallback", cfg.fallback_transcriber()), ("Polishing", polisher)]
            .into_iter()
            .filter_map(|(role, found)| found.map(|(id, p)| (role, id, p)))
            .map(|(role, id, p)| {
                let problem = p.problem();
                json!({"name": format!("{role} ({})", p.label(id)), "ok": problem.is_none(), "detail": problem.unwrap_or_default()})
            })
            .collect();
        Ok(serde_json::to_string(&results).unwrap())
    }

    async fn reload_config(&self) -> fdo::Result<()> {
        config::load().map(drop).map_err(failed)
    }

    #[zbus(property)]
    async fn current_state(&self) -> String {
        "Idle".into()
    }

    #[zbus(property)]
    async fn version(&self) -> String {
        std::env::var("FAKE_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").into())
    }

    #[zbus(signal)]
    async fn session_event(to: &SignalEmitter<'_>, session: u64, event: String) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn history_changed(to: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Makes things happen on request.
struct Puppet {
    daemon: InterfaceRef<Fake>,
}

#[interface(name = "org.transcriber.Fake")]
impl Puppet {
    async fn add(&self, text: &str) -> fdo::Result<()> {
        {
            let fake = self.daemon.get().await;
            let mut all = fake.entries.lock().unwrap();
            let id = all.first().and_then(|e| e["id"].as_i64()).unwrap_or(0) + 1;
            all.insert(0, entry(id, now(), text));
        }
        Ok(Fake::history_changed(self.daemon.signal_emitter()).await?)
    }

    async fn error(&self, message: &str) -> fdo::Result<()> {
        let to = self.daemon.signal_emitter();
        for e in [Event::Error { message: message.into() }, Event::State { state: State::Error }] {
            Fake::session_event(to, 1, e.to_json()).await?;
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() -> zbus::Result<()> {
    let count = std::env::var("FAKE_ENTRIES").ok().and_then(|n| n.parse().ok()).unwrap_or(120);
    let fake = Fake { entries: Mutex::new(history(count)) };
    let conn = zbus::connection::Builder::session()?.serve_at(OBJECT_PATH, fake)?.build().await?;
    let daemon = conn.object_server().interface::<_, Fake>(OBJECT_PATH).await?;
    conn.object_server().at(OBJECT_PATH, Puppet { daemon }).await?;
    conn.request_name(SERVICE_NAME).await?;
    std::future::pending().await
}
