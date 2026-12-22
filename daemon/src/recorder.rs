//! Recording: one thread per session that takes in the microphone's samples,
//! writes them to disk, listens for speech and says when to stop.
//!
//! It counts time in samples, not by the clock, so a busy machine doesn't
//! change what counts as a pause.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use crate::audio::speech::{Cutter, Detector};
use crate::audio::spool::Spool;
use crate::audio::{rms, to_i16, Feed, Input, Microphone};
use crate::cues::Cues;

/// Speech goes on for a moment after the key is pressed, and the sound
/// server still holds some of it.
pub const TAIL: Duration = Duration::from_millis(200);
/// A microphone that opened but has sent nothing for this long is broken.
const NO_AUDIO:   Duration = Duration::from_secs(2);
/// Once it did work, allow for a Bluetooth headset changing profiles.
const STALLED:    Duration = Duration::from_secs(5);
/// Longest the start sound may keep the microphone muted.
const MAX_CUE:    Duration = Duration::from_millis(500);
const LEVELS_PER_SEC: u32  = 30;

pub struct Plan {
    pub microphone: Option<String>,
    pub rate:       u32,
    /// Silence that ends the recording, counted once speech was heard.
    pub auto_stop:  Option<f32>,
    pub max_secs:   Option<u32>,
    /// Report segments of at least this many seconds as they are finished.
    pub cut:        Option<f32>,
    /// Pass everything on as it comes in; the end of the channel is the end
    /// of the recording.
    pub stream:     Option<UnboundedSender<Vec<i16>>>,
    pub spool:      PathBuf,
    pub cues:       Option<Arc<dyn Cues>>,
}

pub enum Report {
    Opened { warning: Option<String> },
    OpenFailed(String),
    /// Root mean square, about 30 times a second.
    Level(f32),
    Segment(Segment),
    /// Time to stop, and why. Recording goes on until told.
    WantsStop(&'static str),
    Finished(Recording),
}

/// A stretch of the recording that ends in a pause.
pub struct Segment {
    pub samples:     Vec<i16>,
    pub speech_secs: f32,
}

#[derive(Default)]
pub struct Recording {
    pub samples:     Vec<i16>,
    pub rate:        u32,
    /// Length when it was asked to stop, before the tail.
    pub at_stop:     usize,
    /// Whether the detector noticed speech. Only a hint.
    pub heard:       bool,
    /// Start of the part after the last reported segment.
    pub rest:        usize,
    pub rest_speech: f32,
    /// Why the microphone stopped working, if it did.
    pub lost:        Option<String>,
}

/// The engine's hold on a recording.
#[derive(Clone)]
pub struct Control {
    tx:       mpsc::Sender<Input>,
    recorded: Arc<AtomicU64>,
    finished: Arc<AtomicBool>,
    rate:     u32,
}

impl Control {
    pub fn stop(&self) {
        let _ = self.tx.send(Input::Stop { tail: TAIL });
    }

    pub fn abandon(&self) {
        let _ = self.tx.send(Input::Abandon);
    }

    pub fn secs(&self) -> f32 {
        self.recorded.load(Ordering::Relaxed) as f32 / self.rate as f32
    }

    /// The microphone is closed and the file complete.
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
}

/// Start recording. Reports end with `OpenFailed` or `Finished`.
pub fn start(plan: Plan, mic: Arc<dyn Microphone>, reports: UnboundedSender<Report>) -> Control {
    let (tx, rx) = mpsc::channel();
    let control = Control { tx: tx.clone(), recorded: Arc::default(), finished: Arc::default(), rate: plan.rate };
    let (recorded, finished) = (control.recorded.clone(), control.finished.clone());
    std::thread::Builder::new()
        .name("recorder".into())
        .spawn(move || {
            let last = run(plan, &*mic, Feed(tx), &rx, &reports, &recorded);
            finished.store(true, Ordering::Release);
            let _ = reports.send(last);
        })
        .expect("threads can be started");
    control
}

struct State<'a> {
    plan:       &'a Plan,
    reports:    &'a UnboundedSender<Report>,
    recorded:   &'a AtomicU64,
    samples:    Vec<i16>,
    spool:      Option<Spool>,
    detector:   Detector,
    cutter:     Cutter,
    /// Samples since the last level report.
    unreported: Vec<i16>,
    asked:      bool,
}

impl State<'_> {
    fn take(&mut self, audio: &[f32]) {
        let chunk: Vec<i16> = audio.iter().map(|&s| to_i16(s)).collect();
        if let Some(Err(e)) = self.spool.as_mut().map(|s| s.write(&chunk)) {
            // The recording still exists in memory.
            tracing::error!("could not write the recording to disk: {e}");
            self.spool = None;
        }
        self.detector.feed(&chunk);
        self.samples.extend_from_slice(&chunk);
        self.recorded.store(self.samples.len() as u64, Ordering::Relaxed);

        self.unreported.extend_from_slice(&chunk);
        if self.unreported.len() >= (self.plan.rate / LEVELS_PER_SEC) as usize {
            let _ = self.reports.send(Report::Level(rms(&self.unreported)));
            self.unreported.clear();
        }
        if self.plan.cut.is_some() {
            if let Some((range, speech_secs)) = self.cutter.cut(self.samples.len(), &self.detector) {
                let _ = self.reports.send(Report::Segment(Segment { samples: self.samples[range].to_vec(), speech_secs }));
            }
        }
        if let Some(stream) = &self.plan.stream {
            let _ = stream.send(chunk);
        }

        let quiet = self.plan.auto_stop.is_some_and(|secs| self.detector.heard() && self.detector.quiet_secs() >= secs);
        let full  = self.plan.max_secs.is_some_and(|secs| self.samples.len() as u64 >= u64::from(secs) * u64::from(self.plan.rate));
        if !self.asked && (quiet || full) {
            self.asked = true;
            let _ = self.reports.send(Report::WantsStop(if quiet { "silence" } else { "maximum length" }));
        }
    }
}

fn run(plan: Plan, mic: &dyn Microphone, feed: Feed, rx: &mpsc::Receiver<Input>, reports: &UnboundedSender<Report>, recorded: &AtomicU64) -> Report {
    // The sound plays while the microphone opens, and what the microphone
    // hears of it is left out.
    let cue_over  = Arc::new(AtomicBool::new(plan.cues.is_none()));
    let cue_limit = Instant::now() + MAX_CUE;
    if let Some(cues) = plan.cues.clone() {
        let over = cue_over.clone();
        std::thread::spawn(move || {
            cues.start();
            over.store(true, Ordering::Release);
        });
    }

    let opened = match mic.open(plan.microphone.as_deref(), plan.rate, feed) {
        Ok(opened) => opened,
        Err(e)     => return Report::OpenFailed(e),
    };
    let _ = reports.send(Report::Opened { warning: opened.warning });

    let spool = Spool::create(&plan.spool, plan.rate)
        .map_err(|e| tracing::error!("could not create {}: {e}", plan.spool.display()))
        .ok();
    let mut st = State {
        reports,
        recorded,
        samples:    Vec::with_capacity(plan.rate as usize * 60),
        spool,
        detector:   Detector::new(plan.rate),
        cutter:     Cutter::new(plan.rate, plan.cut.unwrap_or_default()),
        unreported: Vec::new(),
        asked:      false,
        plan:       &plan,
    };

    let started = Instant::now();
    let mut last_audio: Option<Instant> = None;
    let mut stop: Option<(Instant, usize)> = None;
    let mut lost = None;
    let mut muted = true;
    let mut take = |st: &mut State, audio: &[f32]| {
        muted = muted && !cue_over.load(Ordering::Acquire) && Instant::now() < cue_limit;
        if !muted {
            st.take(audio);
        }
    };
    loop {
        let wait = stop.map_or(Duration::from_millis(100), |(at, _)| at.saturating_duration_since(Instant::now()));
        match rx.recv_timeout(wait) {
            Ok(Input::Audio(audio)) => {
                last_audio = Some(Instant::now());
                take(&mut st, &audio);
            }
            Ok(Input::Stop { tail }) => { stop.get_or_insert((Instant::now() + tail, st.samples.len())); }
            Ok(Input::Lost(why))     => { lost = Some(why); break; }
            Ok(Input::Abandon)       => break,
            Err(_)                   => {}
        }
        if stop.is_some_and(|(at, _)| Instant::now() >= at) {
            break;
        }
        let (since, limit) = last_audio.map_or((started, NO_AUDIO), |t| (t, STALLED));
        if since.elapsed() >= limit {
            lost = Some(if last_audio.is_some() { "it stopped sending audio" } else { "it opened, but sends no audio" }.to_string());
            break;
        }
    }
    drop(opened.stream);
    // What was heard before the microphone closed but not yet looked at.
    while let Ok(input) = rx.try_recv() {
        if let Input::Audio(audio) = input {
            last_audio = Some(Instant::now());
            take(&mut st, &audio);
        }
    }
    if last_audio.is_none() && lost.is_none() && started.elapsed() > Duration::from_secs(1) {
        lost = Some("it opened, but sends no audio".into());
    }

    let State { samples, spool, detector, cutter, .. } = st;
    if let Some(Err(e)) = spool.map(Spool::finish) {
        tracing::warn!("could not finish {}: {e}", plan.spool.display());
    }
    let (rest, rest_speech) = cutter.rest(&detector);
    Report::Finished(Recording {
        at_stop: stop.map_or(samples.len(), |(_, len)| len),
        rate: plan.rate,
        heard: detector.heard(),
        rest,
        rest_speech,
        lost,
        samples,
    })
}
