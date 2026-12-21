//! The real microphone.
//!
//! The default device is opened through ALSA, which PipeWire and PulseAudio
//! both provide and which follows the desktop's own choice. ALSA can't name
//! individual microphones behind those servers, so a chosen one is opened
//! through the PulseAudio protocol, which PipeWire also speaks.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Error, ErrorKind, FromSample, HostId, Sample, SampleFormat, SizedSample};

use super::resample::Resampler;
use super::{Feed, Microphone, Opened};

const OPEN_TIMEOUT: Duration = Duration::from_secs(4);

/// The length sound servers insist on, though they let their own user in
/// whatever the content.
const COOKIE_LEN: usize = 256;

pub struct SystemMicrophone;

/// Make sure the PulseAudio client finds a cookie to present. Without one it
/// sends an empty one, and the server hangs up. PipeWire never creates the
/// file, and the client doesn't look in `$XDG_CONFIG_HOME`.
pub fn provide_cookie(dir: &Path) {
    let var  = |name| std::env::var_os(name).map(PathBuf::from);
    let home = var("HOME").unwrap_or_default();
    let usual = [
        var("PULSE_COOKIE"),
        var("XDG_CONFIG_HOME").map(|d| d.join("pulse/cookie")),
        Some(home.join(".config/pulse/cookie")),
        Some(home.join(".pulse-cookie")),
    ];
    let found = usual.into_iter().flatten().find(|p| is_cookie(p));
    if let Some(path) = found.or_else(|| make_cookie(dir).ok()) {
        std::env::set_var("PULSE_COOKIE", path);
    }
}

fn is_cookie(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.len() == COOKIE_LEN as u64)
}

fn make_cookie(dir: &Path) -> std::io::Result<PathBuf> {
    let path = dir.join("pulse-cookie");
    if !is_cookie(&path) {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path)?;
        file.write_all(&[0; COOKIE_LEN])?;
    }
    Ok(path)
}

impl Microphone for SystemMicrophone {
    fn open(&self, wanted: Option<&str>, rate: u32, feed: Feed) -> Result<Opened, String> {
        let mut warning = None;
        if let Some(name) = wanted {
            match open_named(name, rate, &feed) {
                Ok(stream) => return Ok(Opened { stream: Box::new(stream), warning: None }),
                Err(e) => {
                    tracing::warn!("microphone \"{name}\" is not usable ({e}); using the default one");
                    warning = Some(format!("The microphone \"{name}\" isn't available. Recording from the default one."));
                }
            }
        }
        let stream = open_default(rate, &feed)?;
        Ok(Opened { stream: Box::new(stream), warning })
    }

    fn list(&self) -> Result<Vec<String>, String> {
        Ok(microphones(sound_server())?.into_iter().map(|(name, _)| name).collect())
    }
}

fn open_default(rate: u32, feed: &Feed) -> Result<cpal::Stream, String> {
    let mut problem = "no microphone found".to_string();
    for id in [HostId::Alsa, HostId::PulseAudio] {
        let Ok(host) = cpal::host_from_id(id) else { continue };
        let Some(device) = host.default_input_device() else { continue };
        match start(&device, id, rate, feed) {
            Ok(stream) => return Ok(stream),
            Err(e) => {
                tracing::info!("default microphone via {id:?}: {e}");
                problem = e;
            }
        }
    }
    Err(problem)
}

fn open_named(name: &str, rate: u32, feed: &Feed) -> Result<cpal::Stream, String> {
    let host = sound_server();
    let (_, device) = microphones(host)?
        .into_iter()
        .find(|(label, d)| label == name || d.id().is_ok_and(|id| id.id() == name))
        .ok_or("not connected")?;
    start(&device, host, rate, feed)
}

/// Where microphones have names, if there is such a thing here.
fn sound_server() -> HostId {
    if cpal::host_from_id(HostId::PulseAudio).is_ok() { HostId::PulseAudio } else { HostId::Alsa }
}

/// Every microphone with the name it goes by. Names are the readable ones the
/// desktop shows; twins get their technical name added.
fn microphones(host: HostId) -> Result<Vec<(String, cpal::Device)>, String> {
    let host = cpal::host_from_id(host).map_err(|e| e.to_string())?;
    let mut found: Vec<(String, String, cpal::Device)> = Vec::new();
    for device in host.input_devices().map_err(|e| e.to_string())? {
        let Ok(id) = device.id() else { continue };
        // What the speakers play, offered as a source.
        let id = id.id().to_string();
        if id.ends_with(".monitor") {
            continue;
        }
        let name = device.description().map(|d| d.name().trim().to_string()).unwrap_or_default();
        found.push((if name.is_empty() { id.clone() } else { name }, id, device));
    }
    let names: Vec<String> = found.iter().map(|(n, _, _)| n.clone()).collect();
    let twin = |n: &String| names.iter().filter(|m| *m == n).count() > 1;
    Ok(found.into_iter().map(|(n, id, d)| (if twin(&n) { format!("{n} ({id})") } else { n }, d)).collect())
}

/// How much audio to get at a time. Left to itself, a PulseAudio server sends
/// up to two seconds at once: recording would seem to start late, and the end
/// would still be with the server when the microphone closes. ALSA's own
/// choice is small, and overriding it upsets PipeWire.
fn piece(host: HostId, rate: u32) -> cpal::BufferSize {
    if host == HostId::PulseAudio { cpal::BufferSize::Fixed(rate / 50) } else { cpal::BufferSize::Default }
}

/// Start a stream of mono samples at `rate`.
///
/// Asks for exactly that first, which the sound servers convert for us. Bare
/// ALSA devices don't, so fall back to the device's own format and convert
/// here.
fn start(device: &cpal::Device, host: HostId, rate: u32, feed: &Feed) -> Result<cpal::Stream, String> {
    let wanted = cpal::StreamConfig { channels: 1, sample_rate: rate, buffer_size: piece(host, rate) };
    let to = feed.clone();
    let stream = device
        .build_input_stream(wanted, move |data: &[f32], _| to.audio(data.to_vec()), on_error(feed), Some(OPEN_TIMEOUT))
        .or_else(|e| {
            tracing::info!("no mono {rate} Hz from the microphone ({e}); converting from its own format");
            start_converting(device, host, rate, feed)
        })
        .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    let name = device.description().map(|d| d.name().to_string()).unwrap_or_default();
    tracing::info!("recording from \"{name}\"");
    Ok(stream)
}

fn start_converting(device: &cpal::Device, host: HostId, rate: u32, feed: &Feed) -> Result<cpal::Stream, Error> {
    let own    = device.default_input_config()?;
    let config = cpal::StreamConfig { buffer_size: piece(host, own.sample_rate()), ..own.config() };
    match own.sample_format() {
        SampleFormat::F32 => convert::<f32>(device, config, rate, feed),
        SampleFormat::I16 => convert::<i16>(device, config, rate, feed),
        SampleFormat::I32 => convert::<i32>(device, config, rate, feed),
        SampleFormat::U16 => convert::<u16>(device, config, rate, feed),
        other => Err(Error::with_message(ErrorKind::UnsupportedConfig, format!("unsupported sample format {other:?}"))),
    }
}

fn convert<T>(device: &cpal::Device, config: cpal::StreamConfig, rate: u32, feed: &Feed) -> Result<cpal::Stream, Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels.max(1));
    let mut resampler = Resampler::new(config.sample_rate, rate);
    let to = feed.clone();
    device.build_input_stream(
        config,
        move |data: &[T], _| {
            let mono: Vec<f32> = data
                .chunks(channels)
                .map(|frame| frame.iter().map(|&s| f32::from_sample(s)).sum::<f32>() / frame.len() as f32)
                .collect();
            to.audio(resampler.process(&mono));
        },
        on_error(feed),
        Some(OPEN_TIMEOUT),
    )
}

fn on_error(feed: &Feed) -> impl FnMut(Error) + Send + 'static {
    let feed = feed.clone();
    move |e| match e.kind() {
        // The stream carries on after these.
        ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged => tracing::debug!("microphone: {e}"),
        _ => feed.lost(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_made_up_cookie_has_the_right_length() {
        let dir  = tempfile::tempdir().unwrap();
        let path = make_cookie(&dir.path().join("new")).unwrap();
        assert!(is_cookie(&path));
        std::fs::write(&path, "short").unwrap();
        assert!(is_cookie(&make_cookie(path.parent().unwrap()).unwrap()));
    }
}
