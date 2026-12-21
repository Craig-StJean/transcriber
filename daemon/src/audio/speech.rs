//! Telling speech from silence, for auto-stop, for cutting a recording at
//! pauses and for trimming what is uploaded.
//!
//! The detector is only ever a hint. What it calls silence may still be a
//! quiet voice, so nothing is thrown away on its word.

use std::collections::VecDeque;

use super::rms;

const FRAME_SECS: f32 = 0.03;

/// 30 ms, the usual analysis frame for speech.
pub fn frame_len(rate: u32) -> usize {
    (rate as usize * 3 / 100).max(1)
}

/// Speech on a noise-suppressed microphone starts around here (measured on
/// 129 real dictations).
const MIN_ON:  f32 = 0.004;
/// Lower than `MIN_ON`, so that a voice trailing off doesn't flicker.
const MIN_OFF: f32 = 0.0025;
/// The same two thresholds relative to background noise.
const ON_OVER_FLOOR:  f32 = 2.5;
const OFF_OVER_FLOOR: f32 = 1.6;
/// Uninterrupted loud speech must not pass for background noise.
const MAX_FLOOR: f32 = 0.02;
/// How far back to look for the noise floor, and how much is needed for it
/// to mean anything.
const FLOOR_WINDOW: usize = 167; // 5 s
const FLOOR_READY:  usize = 33;  // 1 s
/// Frames in a row that start speech (a click is shorter) and that end it
/// (the gap inside a word is shorter).
const ON_FRAMES:  usize = 4;
const OFF_FRAMES: usize = 5;

pub struct Detector {
    frame:    usize,
    partial:  Vec<i16>,
    recent:   VecDeque<f32>,
    speaking: bool,
    /// Frames in a row that argue for changing `speaking`.
    run:      usize,
    quiet:    usize,
    /// Speech frames in total.
    speech:   usize,
    heard:    bool,
}

impl Detector {
    pub fn new(rate: u32) -> Self {
        Self {
            frame:    frame_len(rate),
            partial:  Vec::new(),
            recent:   VecDeque::with_capacity(FLOOR_WINDOW),
            speaking: false,
            run:      0,
            quiet:    0,
            speech:   0,
            heard:    false,
        }
    }

    pub fn feed(&mut self, samples: &[i16]) {
        self.partial.extend_from_slice(samples);
        let whole = self.partial.len() / self.frame * self.frame;
        let levels: Vec<f32> = self.partial[..whole].chunks(self.frame).map(rms).collect();
        self.partial.drain(..whole);
        for level in levels {
            self.step(level);
        }
    }

    /// The quiet end of recent levels: people pause for breath, noise doesn't.
    fn floor(&self) -> f32 {
        if self.recent.len() < FLOOR_READY {
            return 0.0;
        }
        let mut sorted: Vec<f32> = self.recent.iter().copied().collect();
        let tenth = sorted.len() / 10;
        *sorted.select_nth_unstable_by(tenth, f32::total_cmp).1
    }

    fn step(&mut self, level: f32) {
        if self.recent.len() == FLOOR_WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back(level);
        let floor = self.floor().min(MAX_FLOOR);
        let on    = MIN_ON.max(floor * ON_OVER_FLOOR);
        let off   = MIN_OFF.max(floor * OFF_OVER_FLOOR);

        let against = if self.speaking { level < off } else { level >= on };
        self.run = if against { self.run + 1 } else { 0 };
        if !self.speaking {
            self.quiet += 1;
        }
        if self.run >= if self.speaking { OFF_FRAMES } else { ON_FRAMES } {
            self.speaking = !self.speaking;
            self.quiet = if self.speaking { 0 } else { self.run };
            self.run = 0;
        }
        if self.speaking {
            self.speech += 1;
            // Until the floor is known, steady noise looks like speech too.
            self.heard |= self.recent.len() >= FLOOR_READY && level >= on;
        }
    }

    /// Whether there has been speech. A recording too short to judge gets
    /// the benefit of the doubt.
    pub fn heard(&self) -> bool {
        self.heard || (self.recent.len() < FLOOR_READY && self.speech > 0)
    }

    /// Seconds of silence up to now; 0 while someone is speaking.
    pub fn quiet_secs(&self) -> f32 {
        if self.speaking { 0.0 } else { self.quiet as f32 * FRAME_SECS }
    }

    pub fn speech_secs(&self) -> f32 {
        self.speech as f32 * FRAME_SECS
    }
}

/// Decides where a recording can be cut so that no word is split.
pub struct Cutter {
    min_len: usize,
    rate:    u32,
    start:   usize,
    /// `Detector::speech_secs` when the segment began.
    speech:  f32,
}

/// Shorter segments cost more requests and give Whisper less context.
pub const MIN_SEGMENT_SECS: f32 = 15.0;
/// Pauses this long come 17 times a minute in real dictation.
const PAUSE_SECS: f32 = 0.6;

impl Cutter {
    pub fn new(rate: u32) -> Self {
        Self { min_len: (rate as f32 * MIN_SEGMENT_SECS) as usize, rate, start: 0, speech: 0.0 }
    }

    /// The segment that ends now, if this is a good moment for a cut: its
    /// range and how many seconds of it were speech. `len` is the length of
    /// the recording so far.
    pub fn cut(&mut self, len: usize, detector: &Detector) -> Option<(std::ops::Range<usize>, f32)> {
        let speech = detector.speech_secs() - self.speech;
        if speech <= 0.0 || detector.quiet_secs() < PAUSE_SECS {
            return None;
        }
        // Halfway into the pause, so both sides keep some silence.
        let end = len.saturating_sub((self.rate as f32 * PAUSE_SECS / 2.0) as usize);
        if end < self.start + self.min_len {
            return None;
        }
        let range = self.start..end;
        self.start = end;
        self.speech = detector.speech_secs();
        Some((range, speech))
    }

    /// What is left after the last cut: where it starts and how many seconds
    /// of it were speech.
    pub fn rest(&self, detector: &Detector) -> (usize, f32) {
        (self.start, detector.speech_secs() - self.speech)
    }
}

/// Frames below this are dead air for trimming. Noise-suppressed microphones
/// read exact zero between words; an open laptop microphone's room noise sits
/// above it, which just means nothing gets trimmed.
const TRIM_RMS: f32 = 0.003;
/// Audio kept either side of the speech, so soft onsets and tails survive.
const TRIM_PAD_SECS: f32 = 0.4;
/// Below this there is no signal at all: a muted or absent microphone.
const NOTHING_RMS: f32 = 0.0003;

/// Whether the audio is digital silence or as good as.
pub fn is_blank(samples: &[i16], rate: u32) -> bool {
    samples.chunks(frame_len(rate)).all(|f| rms(f) < NOTHING_RMS)
}

/// The part of `samples` worth sending: without leading and trailing dead
/// air, or all of it if it is quiet throughout.
///
/// Whisper makes text up out of dead air: "Thank you.", or a subtitle credit
/// like "www.feyyaz.tv" when the audio ends just past one of its 30-second
/// windows. Not sending the silence removes most of the chances.
pub fn trim(samples: &[i16], rate: u32) -> &[i16] {
    let frame = frame_len(rate);
    let loud: Vec<bool> = samples.chunks(frame).map(|f| rms(f) >= TRIM_RMS).collect();
    let (Some(first), Some(last)) = (loud.iter().position(|&l| l), loud.iter().rposition(|&l| l)) else {
        return samples;
    };
    let pad   = (rate as f32 * TRIM_PAD_SECS) as usize;
    let start = (first * frame).saturating_sub(pad);
    let end   = ((last + 1) * frame + pad).min(samples.len());
    &samples[start..end]
}

/// The quietest place in the middle third, for splitting a recording that is
/// too large to send.
pub fn quietest_middle(samples: &[i16], rate: u32) -> usize {
    let window = frame_len(rate) * 10;
    let third  = samples.len() / 3;
    let best = samples[third..samples.len() - third]
        .chunks(window)
        .enumerate()
        .min_by(|(_, a), (_, b)| rms(a).total_cmp(&rms(b)))
        .map_or(0, |(i, c)| i * window + c.len() / 2);
    third + best
}

#[cfg(test)]
pub mod tests {
    use super::*;

    const RATE: u32 = 16_000;

    /// A buzz of the given loudness, wavering like syllables do: 200 ms loud,
    /// 60 ms near the noise floor.
    pub fn speech(secs: f32, level: f32, noise: f32) -> Vec<i16> {
        (0..(secs * RATE as f32) as usize)
            .map(|i| {
                let amp = if i % 4160 < 3200 { level } else { noise };
                super::super::to_i16(if i / 40 % 2 == 0 { amp } else { -amp })
            })
            .collect()
    }

    pub fn noise(secs: f32, level: f32) -> Vec<i16> {
        (0..(secs * RATE as f32) as usize)
            .map(|i| super::super::to_i16(if i / 7 % 2 == 0 { level } else { -level }))
            .collect()
    }

    fn after(parts: &[Vec<i16>]) -> Detector {
        let mut d = Detector::new(RATE);
        for chunk in parts.concat().chunks(333) {
            d.feed(chunk);
        }
        d
    }

    #[test]
    fn quiet_speech_is_heard_and_a_pause_is_measured() {
        let d = after(&[noise(1.0, 0.0), speech(3.0, 0.006, 0.0005), noise(2.0, 0.0005)]);
        assert!(d.heard());
        assert!((d.quiet_secs() - 2.0).abs() < 0.2, "{}", d.quiet_secs());
    }

    #[test]
    fn steady_noise_is_not_speech_but_a_voice_over_it_is() {
        assert!(!after(&[noise(6.0, 0.012)]).heard());
        let d = after(&[noise(2.0, 0.012), speech(3.0, 0.08, 0.012), noise(2.0, 0.012)]);
        assert!(d.heard());
        assert!(d.quiet_secs() > 1.5);
    }

    #[test]
    fn speech_from_the_very_first_moment_is_heard() {
        let d = after(&[speech(4.0, 0.05, 0.01)]);
        assert!(d.heard() && d.speech_secs() > 2.0);
        assert!(after(&[speech(0.6, 0.05, 0.01)]).heard(), "too short to know the noise floor");
    }

    #[test]
    fn a_click_is_not_speech() {
        assert!(!after(&[noise(2.0, 0.0), noise(0.05, 0.3), noise(2.0, 0.0)]).heard());
    }

    #[test]
    fn cuts_fall_in_pauses_once_a_segment_is_long_enough() {
        let mut d = Detector::new(RATE);
        let mut c = Cutter::new(RATE);
        let audio = [
            speech(5.0, 0.05, 0.0), noise(1.0, 0.0),                          // too early to cut
            speech(11.0, 0.05, 0.0), noise(0.3, 0.0), speech(2.0, 0.05, 0.0), // too short a pause
            noise(1.0, 0.0), speech(3.0, 0.05, 0.0),
        ].concat();
        let (mut len, mut cuts) = (0, Vec::new());
        for chunk in audio.chunks(320) {
            d.feed(chunk);
            len += chunk.len();
            cuts.extend(c.cut(len, &d));
        }
        assert_eq!(cuts.len(), 1);
        let at = cuts[0].0.end as f32 / RATE as f32;
        assert!(at > 19.3 && at < 20.3, "cut at {at}, outside the pause");
        assert_eq!(c.rest(&d).0, cuts[0].0.end);
        assert!(c.rest(&d).1 > 1.0);
    }

    #[test]
    fn silence_alone_is_never_cut_off() {
        let mut d = Detector::new(RATE);
        d.feed(&noise(20.0, 0.0));
        assert!(Cutter::new(RATE).cut(20 * RATE as usize, &d).is_none());
    }

    #[test]
    fn trim_keeps_speech_plus_padding() {
        // Lengths are whole 30 ms frames (480 samples) so the cut is exact.
        let s = [vec![0i16; 480 * 64], vec![1600; 480 * 20], vec![0; 480 * 100]].concat();
        let pad = (RATE as f32 * TRIM_PAD_SECS) as usize;
        let t = trim(&s, RATE);
        assert_eq!(t.len(), 480 * 20 + 2 * pad);
        assert_eq!((t[pad - 1], t[pad]), (0, 1600));
    }

    #[test]
    fn quiet_audio_is_kept_whole_and_only_real_silence_is_blank() {
        let quiet = noise(1.0, 0.001);
        assert_eq!(trim(&quiet, RATE).len(), quiet.len());
        assert!(!is_blank(&quiet, RATE));
        assert!(is_blank(&[0; 16_000], RATE));
        assert!(is_blank(&[], RATE));
    }

    #[test]
    fn an_oversized_recording_is_split_where_it_is_quiet() {
        let s = [speech(5.0, 0.05, 0.05), noise(0.8, 0.0), speech(4.0, 0.05, 0.05)].concat();
        let at = quietest_middle(&s, RATE) as f32 / RATE as f32;
        assert!(at > 5.0 && at < 5.8, "{at}");
    }
}
