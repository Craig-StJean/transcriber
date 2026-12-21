//! Sound: capturing it, finding speech in it, storing and encoding it.

pub mod capture;
pub mod codec;
pub mod resample;
pub mod speech;
pub mod spool;

use std::any::Any;
use std::sync::mpsc::Sender;
use std::sync::OnceLock;

/// Where a microphone delivers what it hears. Called from the audio callback,
/// so all it does is hand the samples to the recorder thread.
#[derive(Clone)]
pub struct Feed(pub Sender<Input>);

/// What the recorder thread reacts to.
pub enum Input {
    /// Mono samples at the requested rate, -1 to 1.
    Audio(Vec<f32>),
    /// The device stopped working.
    Lost(String),
    /// Finish after recording for `tail` longer.
    Stop { tail: std::time::Duration },
    /// Finish at once.
    Abandon,
}

impl Feed {
    pub fn audio(&self, samples: Vec<f32>) {
        let _ = self.0.send(Input::Audio(samples));
    }

    pub fn lost(&self, why: String) {
        let _ = self.0.send(Input::Lost(why));
    }
}

/// An open microphone; dropping `stream` closes it.
pub struct Opened {
    pub stream:  Box<dyn Any>,
    /// Something the user should know, e.g. that another microphone is used.
    pub warning: Option<String>,
}

pub trait Microphone: Send + Sync {
    /// Open the microphone called `wanted`, or the default one. Blocks; the
    /// result stays on the calling thread.
    fn open(&self, wanted: Option<&str>, rate: u32, feed: Feed) -> Result<Opened, String>;
    /// Names that `open` accepts.
    fn list(&self) -> Result<Vec<String>, String>;
}

/// Mono 16-bit audio, with its encodings made on first use and kept, since
/// retries and fallbacks send the same bytes again.
pub struct Clip {
    pub samples: Vec<i16>,
    pub rate:    u32,
    wav:         OnceLock<Vec<u8>>,
    flac:        OnceLock<Option<Vec<u8>>>,
}

impl Clip {
    pub fn new(samples: Vec<i16>, rate: u32) -> Self {
        Self { samples, rate, wav: OnceLock::new(), flac: OnceLock::new() }
    }

    pub fn secs(&self) -> f32 {
        self.samples.len() as f32 / self.rate.max(1) as f32
    }

    pub fn wav(&self) -> &[u8] {
        self.wav.get_or_init(|| codec::encode_wav(&self.samples, self.rate))
    }

    /// `None` if it can't be encoded; use `wav` then.
    pub fn flac(&self) -> Option<&[u8]> {
        self.flac
            .get_or_init(|| {
                codec::encode_flac(&self.samples, self.rate)
                    .map_err(|e| tracing::warn!("could not encode FLAC, using WAV: {e}"))
                    .ok()
            })
            .as_deref()
    }
}

pub fn to_i16(s: f32) -> i16 {
    // `as` saturates, so a clipping input stays at the rails.
    (s * f32::from(i16::MAX)) as i16
}

/// Root mean square on a -1 to 1 scale.
pub fn rms(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    ((sum / samples.len() as f64).sqrt() / 32_768.0) as f32
}
