//! The real program against a stand-in daemon on a private bus.

mod fake;

use fake::{Bus, Fake};
use std::io::{BufRead, BufReader};
use std::process::{Command, Output, Stdio};
use transcriber_core::config::{Config, DeliveryMode};
use transcriber_core::event::Event;
use transcriber_core::session::State;

fn transcriber(bus: &Bus, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_transcriber"));
    c.args(args)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("HOME", bus.dir.path())
        .env("XDG_CONFIG_HOME", bus.dir.path().join("config"))
        .env("XDG_DATA_HOME", bus.dir.path().join("data"))
        .env("TZ", "UTC");
    c
}

async fn run(bus: &Bus, args: &[&str]) -> Output {
    let mut c = transcriber(bus, args);
    tokio::task::spawn_blocking(move || c.output().unwrap()).await.unwrap()
}

/// Standard output of a command that must succeed.
async fn ok(bus: &Bus, args: &[&str]) -> String {
    let out = run(bus, args).await;
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// Exit status and standard error of one that must not.
async fn fails(bus: &Bus, args: &[&str]) -> (i32, String) {
    let out = run(bus, args).await;
    (out.status.code().unwrap(), String::from_utf8(out.stderr).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn recording() {
    let Some(bus) = Bus::start() else { return };
    let fake = Fake::with_defaults(&bus).await;
    ok(&bus, &["toggle"]).await;
    assert_eq!(ok(&bus, &["status"]).await, "Recording\n");
    let (code, why) = fails(&bus, &["start"]).await;
    assert_eq!((code, why.as_str()), (1, "transcriber: Already recording\n"));
    ok(&bus, &["cancel"]).await;
    ok(&bus, &["start"]).await;
    ok(&bus, &["stop"]).await;
    ok(&bus, &["stop"]).await;
    assert_eq!(fake.calls(), ["Toggle", "StartRecording", "Cancel", "StartRecording", "StopRecording", "StopRecording"]);
    let (code, why) = fails(&bus, &["recover"]).await;
    assert_eq!((code, why.as_str()), (1, "transcriber: There is no recording to recover\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn reading() {
    let Some(bus) = Bus::start() else { return };
    let fake = Fake::with_defaults(&bus).await;
    assert_eq!(ok(&bus, &["last"]).await, "Hello there.\n");
    assert_eq!(ok(&bus, &["devices"]).await, "Built-in\nUSB\n");
    assert_eq!(ok(&bus, &["retry", "12"]).await, "Hello there.\n");
    assert_eq!(fails(&bus, &["retry", "99"]).await.0, 1);

    let table = ok(&bus, &["history", "some", "words", "-n", "3"]).await;
    assert_eq!(fake.wait_for("QueryHistory").await, r#"QueryHistory "some words" 3 0"#);
    assert_eq!(table, "12  2026-12-21 00:53  Hello there.\n11  2026-12-21 00:46  [failed: Groq: 401]\n");
    let json: serde_json::Value = serde_json::from_str(&ok(&bus, &["history", "--json"]).await).unwrap();
    assert_eq!(json[0]["id"], 12);

    let out = run(&bus, &["test"]).await;
    assert_eq!(out.status.code(), Some(1), "one service is down");
    assert!(String::from_utf8(out.stdout).unwrap().contains("Offline  FAILED  no model"));
}

#[tokio::test(flavor = "multi_thread")]
async fn following() {
    let Some(bus) = Bus::start() else { return };
    let mut child = transcriber(&bus, &["status", "--json", "--follow"]).stdout(Stdio::piped()).spawn().unwrap();
    let (tx, mut lines) = tokio::sync::mpsc::unbounded_channel();
    let out = BufReader::new(child.stdout.take().unwrap());
    std::thread::spawn(move || {
        for line in out.lines().map_while(Result::ok) {
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            let _ = tx.send((v["state"].as_str().unwrap().to_string(), v["running"] == true, v["tooltip"].clone()));
        }
    });
    let mut next = async || {
        let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.recv()).await;
        line.expect("a line in time").expect("still running")
    };
    assert_eq!(next().await, ("Idle".into(), false, "Not running; starts when needed".into()));
    let mut how = Config::default().delivery_plan();
    how.mode = DeliveryMode::Clipboard;
    let fake = Fake::start(&bus, "Hi", how).await;
    assert_eq!(next().await, ("Idle".into(), true, "Idle".into()));
    ok(&bus, &["toggle"]).await;
    assert_eq!(next().await.0, "Recording");
    ok(&bus, &["toggle"]).await;
    assert_eq!(next().await.0, "Transcribing");
    assert_eq!(next().await.0, "Done");
    fake.emit(102, Event::State { state: State::Recording }).await;
    assert_eq!(next().await.0, "Recording");
    fake.emit(102, Event::Error { message: "No network".into() }).await;
    fake.emit(102, Event::State { state: State::Error }).await;
    assert_eq!(next().await, ("Error".into(), true, "Failed: No network".into()));
    fake.stop().await;
    assert_eq!(next().await, ("Idle".into(), false, "Not running; starts when needed".into()));
    child.kill().unwrap();
    child.wait().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_daemon() {
    let Some(bus) = Bus::start() else { return };
    let (code, why) = fails(&bus, &["toggle"]).await;
    assert_eq!(code, 3);
    assert!(why.contains("systemctl --user status transcriber-daemon"), "{why}");
    assert_eq!(ok(&bus, &["status"]).await, "Not running; starts when needed\n");
    let out = transcriber(&bus, &["toggle"]).env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nowhere").output().unwrap();
    assert_eq!(out.status.code(), Some(3));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_press_starts_the_daemon() {
    let Some(bus) = Bus::start() else { return };
    let started = bus.activatable();
    // Push-to-talk on a cold start: the release comes before the daemon is up.
    let press = transcriber(&bus, &["start"]).spawn().unwrap();
    while !started.exists() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let release = transcriber(&bus, &["stop"]).spawn().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let fake = Fake::with_defaults(&bus).await;
    for mut child in [press, release] {
        assert!(tokio::task::spawn_blocking(move || child.wait().unwrap()).await.unwrap().success());
    }
    assert_eq!(fake.calls(), ["StartRecording", "StopRecording"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn settings() {
    let Some(bus) = Bus::start() else { return };
    let path = bus.dir.path().join("config/transcriber/config.json");
    assert_eq!(ok(&bus, &["config", "path"]).await.trim(), path.to_str().unwrap());
    assert_eq!(run(&bus, &["config", "check"]).await.status.code(), Some(1), "no API key yet");
    assert!(!path.exists(), "checking creates nothing");

    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{ oops").unwrap();
    let (code, why) = fails(&bus, &["config", "check"]).await;
    assert!(code == 1 && why.contains("is not valid") && why.contains("line 1"), "{why}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ oops");

    let v1 = r#"{"provider":"groq","groq_api_key":"k","vocabulary":["AccuDose","Safehous"]}"#;
    std::fs::write(&path, v1).unwrap();
    assert_eq!(ok(&bus, &["config", "check"]).await, "No problems found\n");
    assert_eq!(ok(&bus, &["vocab", "list"]).await, "AccuDose\nSafehous\n");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), v1, "reading upgrades nothing");

    let fake = Fake::with_defaults(&bus).await;
    assert_eq!(fails(&bus, &["vocab", "remove", "Safehous", "Typo"]).await.0, 1);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), v1);
    ok(&bus, &["vocab", "remove", "safehous"]).await;
    assert_eq!(ok(&bus, &["vocab", "list"]).await, "AccuDose\n");
    ok(&bus, &["vocab", "add", "Two words", "Three"]).await;
    assert_eq!(fake.calls(), ["ReloadConfig", "AddVocabulary Two words,Three"]);
}

#[test]
fn completions() {
    for shell in ["bash", "zsh", "fish"] {
        let out = Command::new(env!("CARGO_BIN_EXE_transcriber")).args(["completions", shell]).output().unwrap();
        assert!(out.status.success() && String::from_utf8(out.stdout).unwrap().contains("recover"));
    }
}
