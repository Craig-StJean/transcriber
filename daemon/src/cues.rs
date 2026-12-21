//! Short sounds on start and finish.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// Both calls return once the sound has been played.
pub trait Cues: Send + Sync {
    fn start(&self);
    fn done(&self);
}

const RATE:    u32 = 44_100;
const VOLUME:  f32 = 0.25;
const TONE_MS: u64 = 80;

pub struct Tones;

impl Cues for Tones {
    fn start(&self) {
        play([880.0, 1320.0]);
    }

    fn done(&self) {
        play([1320.0, 880.0]);
    }
}

fn play(tones: [f32; 2]) {
    if let Err(e) = try_play(tones) {
        tracing::warn!("could not play a sound: {e}");
    }
}

fn try_play(tones: [f32; 2]) -> Result<(), cpal::Error> {
    let host = cpal::host_from_id(cpal::HostId::Alsa)?;
    let Some(device) = host.default_output_device() else { return Ok(()) };
    let config = cpal::StreamConfig { channels: 2, sample_rate: RATE, buffer_size: cpal::BufferSize::Default };
    let played = Arc::new(AtomicUsize::new(0));
    let count  = played.clone();
    let stream = device.build_output_stream(
        config,
        move |data: &mut [f32], _| {
            for frame in data.chunks_mut(2) {
                frame.fill(sample(&tones, count.fetch_add(1, Ordering::Relaxed)));
            }
        },
        |e| tracing::debug!("cue: {e}"),
        Some(Duration::from_secs(1)),
    )?;
    stream.play()?;
    // What has been handed over still has to come out of the speakers.
    let total = RATE as usize * TONE_MS as usize / 1000 * tones.len();
    let give_up = Instant::now() + Duration::from_millis(500);
    while played.load(Ordering::Relaxed) < total && Instant::now() < give_up {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(40));
    Ok(())
}

fn sample(tones: &[f32], i: usize) -> f32 {
    let len = RATE as usize * TONE_MS as usize / 1000;
    let Some(freq) = tones.get(i / len) else { return 0.0 };
    let at   = i % len;
    // Fade out over the last fifth, so the tone doesn't end in a click.
    let fade = ((len - at) as f32 / (len as f32 * 0.2)).min(1.0);
    (std::f32::consts::TAU * freq * at as f32 / RATE as f32).sin() * VOLUME * fade
}
