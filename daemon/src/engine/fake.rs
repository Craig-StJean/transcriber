//! Stand-ins for the world outside the engine.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use tokio::sync::mpsc;
use transcriber_core::config::{Config, Provider};
use transcriber_core::event::Event;
use transcriber_core::session::SessionId;

use super::{append_terms, Engine, Parts, Settings, Sink};
use crate::audio::{Feed, Microphone, Opened};
use crate::cues::Cues;
use crate::history::Store;
use crate::providers::{Failure, Polisher, Request, Speech, StreamEvent, StreamRequest};

#[derive(Default)]
pub struct Mic {
    feed:        Mutex<Option<Feed>>,
    pub refuse:  Mutex<Option<String>>,
    pub warning: Mutex<Option<String>>,
}

impl Microphone for Mic {
    fn open(&self, _wanted: Option<&str>, _rate: u32, feed: Feed) -> Result<Opened, String> {
        if let Some(why) = self.refuse.lock().unwrap().clone() {
            return Err(why);
        }
        *self.feed.lock().unwrap() = Some(feed);
        Ok(Opened { stream: Box::new(()), warning: self.warning.lock().unwrap().clone() })
    }

    fn list(&self) -> Result<Vec<String>, String> {
        Ok(vec!["Headset".into()])
    }
}

impl Mic {
    /// Deliver audio in the usual small pieces, but all at once.
    pub fn hears(&self, samples: &[i16]) {
        let feed = self.feed.lock().unwrap().clone().expect("the microphone is open");
        for chunk in samples.chunks(320) {
            feed.audio(chunk.iter().map(|&s| f32::from(s) / 32_767.0).collect());
        }
    }

    pub fn breaks(&self) {
        self.feed.lock().unwrap().as_ref().unwrap().lost("unplugged".into());
    }
}

/// What to answer, and after how long.
pub type Answer = (u64, Result<String, Failure>);
type Script<T> = Mutex<Box<dyn FnMut(&T) -> Answer + Send>>;

pub fn says(text: &str) -> Answer {
    (0, Ok(text.into()))
}

pub fn unreachable() -> Failure {
    Failure { transient: true, ..Failure::permanent("could not connect") }
}

type Line = (mpsc::UnboundedReceiver<Vec<i16>>, mpsc::UnboundedSender<StreamEvent>);

pub struct Transcriber {
    pub script: Script<Request>,
    pub asked:  Mutex<Vec<Request>>,
    /// The other ends of a live connection.
    pub stream: Mutex<Option<Line>>,
}

impl Transcriber {
    pub fn new(script: impl FnMut(&Request) -> Answer + Send + 'static) -> Arc<Self> {
        Arc::new(Self { script: Mutex::new(Box::new(script)), asked: Mutex::default(), stream: Mutex::default() })
    }
}

impl Speech for Transcriber {
    fn transcribe(&self, r: Request) -> BoxFuture<'static, Result<String, Failure>> {
        let (delay, answer) = (self.script.lock().unwrap())(&r);
        self.asked.lock().unwrap().push(r);
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            answer
        })
    }

    fn stream(&self, _: StreamRequest, audio: mpsc::UnboundedReceiver<Vec<i16>>) -> mpsc::UnboundedReceiver<StreamEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.stream.lock().unwrap() = Some((audio, tx));
        rx
    }

    fn warm_up(&self, _: &Provider) {}
}

/// What the polisher was asked: system prompt and text.
pub type Polish = (String, String);

pub struct Editor {
    pub script: Script<Polish>,
    pub asked:  Mutex<Vec<Polish>>,
}

impl Polisher for Editor {
    fn polish(&self, _: Provider, prompt: String, text: String) -> BoxFuture<'static, Result<String, Failure>> {
        let asked = (prompt, text);
        let (delay, answer) = (self.script.lock().unwrap())(&asked);
        self.asked.lock().unwrap().push(asked);
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            answer
        })
    }
}

#[derive(Default)]
pub struct Beeps {
    pub start_ms: AtomicU32,
    pub done:     AtomicU32,
}

impl Cues for Beeps {
    fn start(&self) {
        std::thread::sleep(Duration::from_millis(u64::from(self.start_ms.load(Ordering::Relaxed))));
    }

    fn done(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }
}

pub struct Log {
    store:          Arc<Store>,
    pub events:     Mutex<Vec<(SessionId, Event)>>,
    pub notices:    Mutex<Vec<String>>,
    pub levels:     Mutex<Vec<f64>>,
    /// Whether each announced text was in the history by then.
    pub text_saved: Mutex<Vec<bool>>,
}

impl Sink for Log {
    fn event(&self, session: SessionId, event: Event) {
        if let Event::Text { text, history_id: Some(id), .. } = &event {
            let saved = self.store.get(*id).unwrap().is_some_and(|e| e.text == *text);
            self.text_saved.lock().unwrap().push(saved);
        }
        self.events.lock().unwrap().push((session, event));
    }

    fn level(&self, level: f64) {
        self.levels.lock().unwrap().push(level);
    }

    fn history_changed(&self) {}

    fn notice(&self, text: &str) {
        self.notices.lock().unwrap().push(text.into());
    }
}

/// A settings file that may be broken.
pub struct File(pub Mutex<Result<Config, String>>);

impl Settings for File {
    fn load(&self) -> anyhow::Result<Config> {
        self.0.lock().unwrap().clone().map_err(anyhow::Error::msg)
    }

    fn add_terms(&self, terms: &[String]) -> anyhow::Result<Config> {
        let mut cfg = self.load()?;
        append_terms(&mut cfg, terms);
        *self.0.lock().unwrap() = Ok(cfg.clone());
        Ok(cfg)
    }
}

pub struct World {
    pub engine: Arc<Engine>,
    pub mic:    Arc<Mic>,
    pub speech: Arc<Transcriber>,
    pub editor: Arc<Editor>,
    pub beeps:  Arc<Beeps>,
    pub log:    Arc<Log>,
    pub file:   Arc<File>,
    pub store:  Arc<Store>,
    /// Deleted with the last world that uses it.
    _dir:       Arc<tempfile::TempDir>,
}

pub fn config() -> Config {
    let mut cfg = Config::default();
    cfg.providers.get_mut("groq").unwrap().api_key = "k".into();
    cfg.providers.get_mut("deepgram").unwrap().api_key = "k".into();
    cfg
}

impl World {
    pub fn new(cfg: Config) -> Self {
        Self::at(Ok(cfg), Arc::new(tempfile::tempdir().unwrap()))
    }

    pub fn at(cfg: Result<Config, String>, dir: Arc<tempfile::TempDir>) -> Self {
        let store  = Arc::new(Store::open(dir.path()).unwrap());
        let log    = Arc::new(Log {
            store: store.clone(), events: Mutex::default(), notices: Mutex::default(), levels: Mutex::default(), text_saved: Mutex::default(),
        });
        Self::with_sink(cfg, dir, store, log.clone(), log)
    }

    pub fn with_sink(cfg: Result<Config, String>, dir: Arc<tempfile::TempDir>, store: Arc<Store>, log: Arc<Log>, sink: Arc<dyn Sink>) -> Self {
        let mic    = Arc::new(Mic::default());
        let speech = Transcriber::new(|_| says("Hello there."));
        let editor = Arc::new(Editor { script: Mutex::new(Box::new(|_| says("Polished."))), asked: Mutex::default() });
        let beeps  = Arc::new(Beeps::default());
        let file   = Arc::new(File(Mutex::new(cfg)));
        let engine = Engine::new(Parts {
            mic: mic.clone(), speech: speech.clone(), polisher: editor.clone(), cues: beeps.clone(), sink,
            settings: file.clone(), store: store.clone(),
        });
        Self { engine, mic, speech, editor, beeps, log, file, store, _dir: dir }
    }

    pub fn on_speech(&self, f: impl FnMut(&Request) -> Answer + Send + 'static) {
        *self.speech.script.lock().unwrap() = Box::new(f);
    }

    pub fn on_polish(&self, f: impl FnMut(&Polish) -> Answer + Send + 'static) {
        *self.editor.script.lock().unwrap() = Box::new(f);
    }

    /// Wait for something to become true.
    pub async fn until(&self, what: &str, f: impl Fn(&Self) -> bool) {
        let start = Instant::now();
        while !f(self) {
            assert!(start.elapsed() < Duration::from_secs(60), "waited in vain for: {what}; events: {:?}", self.told());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub async fn until_state(&self, name: &str) {
        self.until(name, |w| w.told().iter().any(|e| e == name)).await;
    }

    /// The events so far in short: state names, and `text:…`, `error:…`,
    /// `chunk:…`, `cancelled+` (recoverable) or `no-speech`.
    pub fn told(&self) -> Vec<String> {
        self.log.events.lock().unwrap().iter().map(|(_, e)| match e {
            Event::State { state }                   => state.as_str().to_string(),
            Event::Chunk { text }                    => format!("chunk:{text}"),
            Event::Text { text, .. }                 => format!("text:{text}"),
            Event::Error { message }                 => format!("error:{message}"),
            Event::Discarded { reason, recoverable } => format!("{}{}", reason.as_str(), if *recoverable { "+" } else { "" }),
        }).collect()
    }

    pub fn forget(&self) {
        self.log.events.lock().unwrap().clear();
        self.speech.asked.lock().unwrap().clear();
    }

    /// Record `samples` from start to stop, without waiting for the text.
    pub async fn record(&self, samples: &[i16]) {
        self.engine.start().await.unwrap();
        self.mic.hears(samples);
        self.engine.stop(None, "test");
    }

    pub async fn settle(&self) {
        assert!(self.engine.settle(Duration::from_secs(60)).await, "never settled");
    }

    pub fn spooled(&self) -> usize {
        std::fs::read_dir(self.store.spool()).unwrap().count()
    }

    pub fn requests(&self) -> Vec<Request> {
        self.speech.asked.lock().unwrap().clone()
    }
}
