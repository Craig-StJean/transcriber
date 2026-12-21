//! Offline transcription with whisper.cpp's command-line tool.

use std::collections::HashSet;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::process::Command;
use transcriber_core::config::data_dir;
use transcriber_core::text::truncate;

use super::http::Failure;
use super::Request;
use crate::audio::{codec, resample::resample};

/// Path of the tool, if it isn't `whisper-cli` on the PATH.
const TOOL_VAR: &str = "TRANSCRIBER_WHISPER_CLI";
/// The only rate the models know; older versions of the tool insist on it.
const RATE:     u32  = 16_000;

fn tool() -> PathBuf {
    std::env::var_os(TOOL_VAR).filter(|v| !v.is_empty()).map_or_else(|| "whisper-cli".into(), PathBuf::from)
}

/// A model name such as `base.en`, or a path to a model file.
fn model_path(model: &str) -> PathBuf {
    if model.contains('/') {
        return PathBuf::from(model);
    }
    data_dir().join("models").join(format!("ggml-{model}.bin"))
}

fn find_model(model: &str) -> Result<PathBuf, String> {
    let path = model_path(model);
    if path.is_file() {
        return Ok(path);
    }
    Err(if model.contains('/') {
        format!("there is no model at {model}")
    } else if model.is_empty() {
        "no model chosen; run: transcriber models download base.en".into()
    } else {
        format!("the model {model} isn't downloaded; run: transcriber models download {model}")
    })
}

fn not_installed() -> String {
    format!("whisper-cli isn't installed; install whisper.cpp, or set {TOOL_VAR} to its path")
}

/// Whether everything needed is there, for the connection test.
pub async fn check(model: &str) -> Result<(), String> {
    find_model(model)?;
    let mut probe = Command::new(tool());
    probe.arg("--help").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(5), probe.status()).await {
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Err(not_installed()),
        Ok(Err(e)) => Err(format!("whisper-cli could not be started: {e}")),
        _          => Ok(()),
    }
}

/// The audio, for as long as the tool needs it.
struct TempWav(PathBuf);

impl TempWav {
    fn write(bytes: &[u8]) -> std::io::Result<Self> {
        use std::io::Write;
        static N: AtomicU64 = AtomicU64::new(0);
        let name = format!("transcriber-{}-{}.wav", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        let temp = Self(std::env::temp_dir().join(name));
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp.0)?.write_all(bytes)?;
        Ok(temp)
    }
}

impl Drop for TempWav {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub async fn transcribe(r: &Request, limit: Duration) -> Result<String, Failure> {
    let model = find_model(&r.provider.transcribe_model).map_err(Failure::permanent)?;
    let clip  = r.clip.clone();
    let wav   = tokio::task::spawn_blocking(move || {
        TempWav::write(&codec::encode_wav(&resample(&clip.samples, clip.rate, RATE), RATE))
    })
    .await
    .expect("encoding doesn't panic")
    .map_err(|e| Failure::permanent(format!("could not write a temporary file: {e}")))?;

    let mut command = Command::new(tool());
    command
        .arg("--model").arg(model)
        .arg("--file").arg(&wav.0)
        .args(["--language", r.language.as_deref().unwrap_or("auto")])
        .args(["--threads", &threads().to_string()])
        .args(["--no-timestamps", "--no-prints"])
        .stdin(Stdio::null())
        // Cancelling drops this future, and the tool must not keep the
        // processor busy after that.
        .kill_on_drop(true);
    if let Some(prompt) = &r.prompt {
        command.args(["--prompt", prompt]);
    }
    let output = tokio::time::timeout(limit, command.output()).await.map_err(|_| Failure::timeout())?.map_err(|e| {
        Failure::permanent(if e.kind() == std::io::ErrorKind::NotFound { not_installed() } else { format!("whisper-cli could not be started: {e}") })
    })?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        let last = said.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no reason given");
        return Err(Failure::permanent(format!("whisper-cli failed: {}", truncate(last, 160))));
    }
    Ok(clean(&String::from_utf8_lossy(&output.stdout)))
}

/// One line of text, without the notes it makes about sounds that aren't
/// speech.
fn clean(output: &str) -> String {
    output
        .replace("[BLANK_AUDIO]", " ")
        .replace("[ Silence ]", " ")
        .replace("[SILENCE]", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Physical cores, since the maths doesn't gain from hyperthreading, but
/// never so many that the desktop stutters.
fn threads() -> usize {
    let logical  = std::thread::available_parallelism().map_or(4, usize::from);
    let physical = std::fs::read_to_string("/proc/cpuinfo").map(|s| physical_cores(&s)).unwrap_or(0);
    let cores = if physical > 0 { physical } else { logical / 2 };
    cores.min(logical).clamp(1, 8)
}

fn physical_cores(cpuinfo: &str) -> usize {
    let mut cores = HashSet::new();
    let mut socket = "";
    for line in cpuinfo.lines() {
        match line.split_once(':').map(|(k, v)| (k.trim(), v.trim())) {
            Some(("physical id", v)) => socket = v,
            Some(("core id", v))     => { cores.insert((socket, v)); }
            _ => {}
        }
    }
    cores.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Clip;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use transcriber_core::config::Provider;

    #[test]
    fn cores_are_counted_once() {
        let info = "physical id : 0\ncore id : 0\n\nphysical id : 0\ncore id : 1\n\nphysical id : 0\ncore id : 0\n";
        assert_eq!(physical_cores(info), 2);
        assert!((1..=8).contains(&threads()));
    }

    #[test]
    fn notes_about_silence_are_not_text() {
        assert_eq!(clean(" [BLANK_AUDIO]\n"), "");
        assert_eq!(clean(" One.\n Two.\n"), "One. Two.");
    }

    // One test, because the environment variable is shared by the process.
    #[tokio::test]
    async fn runs_the_tool_and_explains_what_is_missing() {
        let dir   = tempfile::tempdir().unwrap();
        let model = dir.path().join("model.bin");
        let args  = dir.path().join("args");
        let pid   = dir.path().join("pid");
        let tool  = dir.path().join("tool");
        let install = |script: String| {
            // Renamed into place: a script still open for writing can't run.
            let new = dir.path().join("new");
            std::fs::write(&new, script).unwrap();
            std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::rename(&new, &tool).unwrap();
        };
        let request = |model: &str| Request {
            provider: Provider { transcribe_model: model.into(), ..Provider::builtin("offline") },
            clip:     Arc::new(Clip::new(vec![5; 4800], 48_000)),
            language: None,
            prompt:   Some("AccuDose".into()),
            terms:    vec![],
        };
        let model_name = model.to_str().unwrap();
        let limit = Duration::from_secs(10);

        let e = transcribe(&request("tiny.xx"), limit).await.unwrap_err();
        assert!(e.message.contains("transcriber models download tiny.xx"), "{e}");
        std::fs::write(&model, "").unwrap();
        std::env::set_var(TOOL_VAR, dir.path().join("absent"));
        let e = transcribe(&request(model_name), limit).await.unwrap_err();
        assert!(e.message.contains("isn't installed"), "{e}");
        assert!(check(model_name).await.is_err());

        std::env::set_var(TOOL_VAR, &tool);
        install(format!("#!/bin/sh\necho \"$@\" > {}\necho ' Hello.'\n", args.display()));
        assert_eq!(transcribe(&request(model_name), limit).await.unwrap(), "Hello.");
        let said = std::fs::read_to_string(&args).unwrap();
        assert!(said.contains("--language auto") && said.contains("--prompt AccuDose"), "{said}");
        let wav = said.split(' ').find(|a| a.ends_with(".wav")).unwrap();
        assert!(!std::path::Path::new(wav).exists(), "temporary audio left behind");
        assert!(check(model_name).await.is_ok());

        install("#!/bin/sh\necho 'bad model' >&2\nexit 3\n".into());
        assert_eq!(transcribe(&request(model_name), limit).await.unwrap_err().message, "whisper-cli failed: bad model");

        install(format!("#!/bin/sh\necho $$ > {}\nexec sleep 60\n", pid.display()));
        let r = request(model_name);
        let running = tokio::spawn(async move { transcribe(&r, limit).await });
        while std::fs::read_to_string(&pid).unwrap_or_default().trim().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        running.abort();
        let proc = format!("/proc/{}/cmdline", std::fs::read_to_string(&pid).unwrap().trim());
        for _ in 0..200 {
            // A killed child that nobody has waited for yet has no command line.
            if std::fs::read(&proc).map_or(true, |c| c.is_empty()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the tool outlived its cancelled request");
    }
}
