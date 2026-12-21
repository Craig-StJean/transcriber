//! The real overlay in a real compositor without a screen, Sway, on a private
//! runtime directory and bus. Ignored by default because it needs programs a
//! build doesn't have:
//!
//! ```sh
//! nix shell nixpkgs#{sway,foot,wl-clipboard,grim,wtype} -c cargo test -p transcriber-overlay --test desktop -- --ignored
//! ```
//!
//! `overlay/tests/in-hyprland.sh` runs them in Hyprland instead. Set `SCREENSHOTS` to a directory to keep pictures of each state.

#[path = "../../cli/tests/fake/mod.rs"]
mod fake;

use fake::{Bus, Fake};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use transcriber_core::config::{Config, DeliveryMode};
use transcriber_core::event::{DeliveryPlan, DiscardReason, Event};
use transcriber_core::session::State;

struct Desktop {
    children: Vec<(String, Child)>,
    display:  String,
    swaysock: PathBuf,
    /// Hyprland's instance signature, when running inside that.
    hyprland: Option<String>,
    bus:      Bus,
}

fn inside_hyprland() -> bool {
    std::env::var("INSIDE").is_ok_and(|v| v == "Hyprland")
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(10), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

async fn pause(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

impl Desktop {
    fn start() -> Self {
        let mut d = Self::without_keyboard();
        // Something that stays plugged in, like the keyboard of a laptop.
        let keyboard = d.command("wtype").args(["-s", "3600000", "a"]).spawn().expect("wtype");
        d.children.push(("keyboard".into(), keyboard));
        d
    }

    fn without_keyboard() -> Self {
        let bus = Bus::start().expect("dbus-daemon");
        let run = bus.dir.path().to_path_buf();
        std::fs::write(run.join("sway.conf"), "output * resolution 1280x800\ndefault_border none\nxwayland disable\n").unwrap();
        let mut d = Self { children: vec![], display: String::new(), swaysock: run.join("sway.sock"), hyprland: None, bus };
        if inside_hyprland() {
            d.start_hyprland();
            return d;
        }
        let sway = d
            .command("sway")
            .arg("--config")
            .arg(run.join("sway.conf"))
            .env("WLR_BACKENDS", "headless")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_RENDERER", "pixman")
            .spawn()
            .expect("sway");
        d.children.push(("sway".into(), sway));
        eventually("sway to start", || d.swaysock.exists());
        d.wait_for_display();
        d
    }

    /// Switch to a display that wasn't there before.
    fn wait_for_display(&mut self) {
        let before = self.display.clone();
        eventually("a display", || {
            let names = std::fs::read_dir(self.bus.dir.path()).unwrap();
            let new = names
                .filter_map(|e| e.unwrap().file_name().into_string().ok())
                .find(|n| n.starts_with("wayland-") && !n.ends_with(".lock") && *n != before);
            self.display = new.unwrap_or_default();
            !self.display.is_empty()
        });
    }

    /// Hyprland can't run without a screen, so it gets a window in a KWin that
    /// has none.
    fn start_hyprland(&mut self) {
        // Failing to open that window, it would take over the real screen.
        assert!(!std::path::Path::new("/dev/input").exists(), "only run this through in-hyprland.sh");
        let run = self.bus.dir.path().to_path_buf();
        let kwin = self
            .command("kwin_wayland")
            .args(["--virtual", "--width", "1280", "--height", "800", "--no-lockscreen", "--socket", "wayland-k"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("kwin_wayland");
        self.children.push(("kwin".into(), kwin));
        self.wait_for_display();
        std::fs::write(
            run.join("hypr.lua"),
            r#"hl.monitor({ output = "", mode = "1280x800", position = "auto", scale = 1 })
            hl.config({ animations = { enabled = false }, xwayland = { enabled = false },
                misc = { disable_hyprland_logo = true } })"#,
        ).unwrap();
        let log = std::fs::File::create(run.join("hypr.log")).unwrap();
        let child = self
            .command("Hyprland")
            .arg("--config")
            .arg(run.join("hypr.lua"))
            .env("HYPRLAND_NO_SD_NOTIFY", "1")
            .env("HYPRLAND_NO_SD_VARS", "1")
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("Hyprland");
        self.children.push(("Hyprland".into(), child));
        self.wait_for_display();
        eventually("Hyprland's socket", || {
            let dir = std::fs::read_dir(run.join("hypr")).ok().and_then(|mut d| d.next());
            self.hyprland = dir.map(|e| e.unwrap().file_name().into_string().unwrap());
            self.hyprland.as_ref().is_some_and(|h| run.join("hypr").join(h).join(".socket.sock").exists())
        });
    }

    /// Cut off from the desktop the test is run from.
    fn command(&self, program: &str) -> Command {
        let dir = self.bus.dir.path();
        let mut c = Command::new(program);
        c.env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", dir)
            .env("XDG_RUNTIME_DIR", dir)
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("DBUS_SESSION_BUS_ADDRESS", &self.bus.address)
            .env("WAYLAND_DISPLAY", &self.display)
            .env("LC_ALL", "C.UTF-8")
            .env("GSK_RENDERER", "cairo")
            .env("GTK_A11Y", "none")
            .env("GDK_BACKEND", "wayland")
            .env("RUST_LOG", "debug,zbus=info")
            .stdin(Stdio::null());
        match &self.hyprland {
            Some(h) => c.env("HYPRLAND_INSTANCE_SIGNATURE", h),
            None    => c.env("SWAYSOCK", &self.swaysock),
        };
        for var in ["XDG_DATA_DIRS", "LD_LIBRARY_PATH", "FONTCONFIG_FILE"] {
            if let Ok(v) = std::env::var(var) {
                c.env(var, v);
            }
        }
        c
    }

    fn overlay(&mut self) {
        let child = self.command(env!("CARGO_BIN_EXE_transcriber-overlay")).spawn().unwrap();
        self.children.push(("overlay".into(), child));
    }

    /// Open a terminal that saves whatever is pasted or typed into it.
    fn window(&mut self, name: &str) {
        let out = self.bus.dir.path().join(name);
        let child = self
            .command("foot")
            .args(["--app-id", name, "sh", "-c"])
            .arg(format!("stty raw -echo; : > {0}; exec cat >> {0}", out.display()))
            .stderr(Stdio::null())
            .spawn()
            .expect("foot");
        self.children.push((name.into(), child));
        eventually(name, || out.exists() && self.focused() == name);
    }

    fn close(&mut self, name: &str) {
        let i = self.children.iter().position(|(n, _)| n == name).unwrap();
        let (_, mut child) = self.children.remove(i);
        child.kill().unwrap();
        child.wait().unwrap();
        eventually("the window to close", || !self.windows().contains(&format!("\"{name}\"")));
    }

    fn got(&self, name: &str) -> String {
        std::fs::read_to_string(self.bus.dir.path().join(name)).unwrap()
    }

    fn run(&self, program: &str, args: &[&str]) -> String {
        String::from_utf8(self.command(program).args(args).output().unwrap().stdout).unwrap()
    }

    /// Everything the compositor says about its windows, as JSON.
    fn windows(&self) -> String {
        match self.hyprland {
            Some(_) => self.run("hyprctl", &["-j", "clients"]),
            None    => self.run("swaymsg", &["-r", "-t", "get_tree"]),
        }
    }

    fn focus(&self, name: &str) {
        match self.hyprland {
            Some(_) => {
                self.run("hyprctl", &["dispatch", &format!("hl.dsp.focus({{ window = \"class:{name}\" }})")])
            }
            None    => self.run("swaymsg", &[&format!("[app_id={name}] focus")]),
        };
        eventually("focus", || self.focused() == name);
    }

    fn focused(&self) -> String {
        fn find(n: &serde_json::Value) -> Option<String> {
            if n["focused"] == true {
                return Some(n["app_id"].as_str().unwrap_or_default().to_string());
            }
            n["nodes"].as_array()?.iter().find_map(find)
        }
        if self.hyprland.is_some() {
            let v: serde_json::Value = serde_json::from_str(&self.run("hyprctl", &["-j", "activewindow"])).unwrap();
            return v["class"].as_str().unwrap_or_default().into();
        }
        find(&serde_json::from_str(&self.windows()).unwrap()).unwrap_or_default()
    }

    fn copy(&self, mime: &str, data: &str) {
        let file = self.bus.dir.path().join("to-copy");
        std::fs::write(&file, data).unwrap();
        let ok = self
            .command("wl-copy")
            .args(["--type", mime])
            .stdin(std::fs::File::open(file).unwrap())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(ok.success());
    }

    fn clipboard(&self) -> (String, String) {
        let run = |arg: &[&str]| {
            String::from_utf8_lossy(&self.command("wl-paste").args(arg).output().unwrap().stdout).into_owned()
        };
        let types = run(&["--list-types"]);
        (types.lines().next().unwrap_or_default().to_string(), run(&["--no-newline"]))
    }

    fn pixels(&self) -> Vec<u8> {
        self.command("grim").args(["-t", "ppm", "-g", "340,560 600x120", "-"]).output().unwrap().stdout
    }

    fn screenshot(&self, name: &str) {
        if let Ok(dir) = std::env::var("SCREENSHOTS") {
            self.command("grim").arg(PathBuf::from(dir).join(format!("{name}.png"))).status().unwrap();
        }
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        for (_, child) in self.children.iter_mut().rev() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn plan(mode: DeliveryMode) -> DeliveryPlan {
    DeliveryPlan { mode, ..Config::default().delivery_plan() }
}

const TEXT: &str = "Hello there, it's 5 o'clock — \"déjà vu\" (100%).";

/// Start recording and wait until the overlay has looked at the window.
async fn record(fake: &Fake, proxy: &transcriber_client::DaemonProxy<'static>, times: usize) {
    proxy.start_recording().await.unwrap();
    for _ in 0..500 {
        if fake.calls().iter().filter(|c| c.starts_with("SetSessionApp")).count() >= times {
            return;
        }
        pause(10).await;
    }
    panic!("the overlay never named the app: {:?}", fake.calls());
}

async fn ready(d: &mut Desktop) -> transcriber_client::DaemonProxy<'static> {
    let conn = d.bus.connect().await;
    d.overlay();
    let dbus = zbus::fdo::DBusProxy::new(&conn).await.unwrap();
    for _ in 0..500 {
        if dbus.name_has_owner("org.transcriber.Overlay".try_into().unwrap()).await.unwrap() {
            break;
        }
        pause(10).await;
    }
    // From owning its name to following the daemon.
    pause(2000).await;
    transcriber_client::proxy(&conn).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs sway, foot, wl-clipboard, grim and wtype"]
async fn pasting() {
    let mut d = Desktop::start();
    let fake = Fake::start(&d.bus, TEXT, plan(DeliveryMode::Paste)).await;
    let proxy = ready(&mut d).await;
    d.window("one");
    d.copy("image/png", "not really a picture");

    record(&fake, &proxy, 1).await;
    assert_eq!(fake.wait_for("SetSessionApp").await, "SetSessionApp 101 one");
    for i in 0..20 {
        fake.level(f64::from(i % 9) / 8.0).await;
        pause(60).await;
    }
    d.screenshot("recording");
    d.window("two");
    proxy.stop_recording().await.unwrap();
    // foot isn't a name we know once renamed, so it gets Ctrl+V, which a
    // terminal passes on as a control character without reading the clipboard.
    assert_eq!(fake.wait_for("ReportDelivery 101").await, "ReportDelivery 101 copied the window didn't take the paste");
    assert_eq!(d.focused(), "one");
    assert_eq!(d.got("one"), "\u{16}");
    assert_eq!(d.clipboard().1, TEXT);
    pause(300).await;
    d.screenshot("not-taken");

    // Now as a terminal.
    let mut how = plan(DeliveryMode::Paste);
    how.shift_paste_apps = vec!["one".into()];
    d.copy("image/png", "not really a picture");
    record(&fake, &proxy, 2).await;
    d.focus("two");
    let text = |how: &DeliveryPlan| Event::Text { text: TEXT.into(), history_id: None, how: how.clone() };
    fake.emit(102, text(&how)).await;
    fake.emit(102, Event::State { state: State::Done }).await;
    assert_eq!(fake.wait_for("ReportDelivery 102").await, "ReportDelivery 102 pasted");
    pause(200).await;
    d.screenshot("pasted");
    assert_eq!(d.got("one"), format!("\u{16}{TEXT}"));
    pause(1200).await;
    assert_eq!(d.clipboard(), ("image/png".into(), "not really a picture".into()));

    // The window goes away.
    record(&fake, &proxy, 3).await;
    d.close("one");
    fake.emit(103, text(&how)).await;
    fake.emit(103, Event::State { state: State::Done }).await;
    assert_eq!(
        fake.wait_for("ReportDelivery 103").await,
        "ReportDelivery 103 copied the window you started in is closed"
    );
    assert_eq!(d.got("two"), "");
    assert_eq!(d.clipboard().1, TEXT);
    pause(300).await;
    d.screenshot("closed");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs sway, foot, wl-clipboard, grim and wtype"]
async fn typing() {
    let mut d = Desktop::start();
    let long = format!("{TEXT} {}", "Съешь ещё этих мягких французских булок. The quick brown fox. ".repeat(6));
    let fake = Fake::start(&d.bus, &long, plan(DeliveryMode::Type)).await;
    let proxy = ready(&mut d).await;
    d.window("one");
    record(&fake, &proxy, 1).await;
    for chunk in ["Hello", "Hello there,", "Hello there,", "Hello"] {
        fake.emit(101, Event::Chunk { text: chunk.into() }).await;
    }
    pause(500).await;
    assert_eq!(d.got("one"), "Hello there,");
    proxy.stop_recording().await.unwrap();
    assert_eq!(fake.wait_for("ReportDelivery 101").await, "ReportDelivery 101 typed");
    pause(200).await;
    assert_eq!(d.got("one"), long);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs sway, foot, wl-clipboard, grim and wtype"]
async fn messages_and_restarts() {
    let mut d = Desktop::start();
    let fake = Fake::with_defaults(&d.bus).await;
    let proxy = ready(&mut d).await;
    d.window("one");

    let status = d.command(env!("CARGO_BIN_EXE_transcriber-overlay")).status().unwrap();
    assert!(status.success(), "a second overlay leaves at once");

    // Where the overlay appears, with nothing there yet.
    let empty = d.pixels();
    let overlay_shown = |d: &Desktop| d.pixels() != empty;
    record(&fake, &proxy, 1).await;
    eventually("the overlay to show", || overlay_shown(&d));
    fake.emit(101, Event::State { state: State::Polishing }).await;
    pause(300).await;
    d.screenshot("polishing");
    fake.emit(101, Event::Error { message: "Groq: 429 Too Many Requests. Rate limit reached for model \
        whisper-large-v3-turbo; see https://console.groq.com/docs/rate-limits/a/very/long/path/that/never/ends/at/all \
        and try again in 12 minutes.".into() }).await;
    fake.emit(101, Event::State { state: State::Error }).await;
    pause(400).await;
    d.screenshot("error");

    record(&fake, &proxy, 2).await;
    proxy.cancel().await.unwrap();
    pause(300).await;
    d.screenshot("cancelled");

    record(&fake, &proxy, 3).await;
    let session = 103;
    fake.emit(session, Event::Discarded { reason: DiscardReason::NoSpeech, recoverable: false }).await;
    fake.emit(session, Event::State { state: State::Idle }).await;
    pause(300).await;
    d.screenshot("no-speech");
    eventually("the message to go", || !overlay_shown(&d));

    // The daemon dies mid-recording and comes back.
    record(&fake, &proxy, 4).await;
    fake.stop().await;
    pause(300).await;
    d.screenshot("stopped");
    eventually("the message to go", || !overlay_shown(&d));
    let fake = Fake::with_defaults(&d.bus).await;
    record(&fake, &proxy, 1).await;
    eventually("the overlay to show again", || overlay_shown(&d));
    proxy.stop_recording().await.unwrap();
    assert_eq!(fake.wait_for("ReportDelivery").await, "ReportDelivery 101 copied");
    assert_eq!(d.clipboard().1, "Hello there.");
}

/// With the keyboard, the overlay handles Escape, and gives the keyboard back
/// before pasting.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs sway, foot, wl-clipboard, grim and wtype"]
async fn escape_and_an_exclusive_keyboard() {
    let mut d = Desktop::start();
    let config = d.bus.dir.path().join("config/transcriber");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.json"), r#"{"overlay":{"keyboard_mode":"exclusive"}}"#).unwrap();
    let mut how = plan(DeliveryMode::Paste);
    how.shift_paste_apps = vec!["one".into()];
    let fake = Fake::start(&d.bus, TEXT, how).await;
    let proxy = ready(&mut d).await;
    d.window("one");
    record(&fake, &proxy, 1).await;
    pause(500).await;
    d.run("wtype", &["-k", "Escape"]);
    fake.wait_for("Cancel").await;
    assert_eq!(d.got("one"), "");

    record(&fake, &proxy, 2).await;
    pause(500).await;
    proxy.stop_recording().await.unwrap();
    assert_eq!(fake.wait_for("ReportDelivery 102").await, "ReportDelivery 102 pasted");
    pause(200).await;
    assert_eq!(d.got("one"), TEXT);
}

/// Typed right after a paste, a plain letter must arrive as one: no modifier
/// may be left held.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs sway, foot, wl-clipboard, grim and wtype"]
async fn no_modifier_is_left_held() {
    let mut d = Desktop::start();
    let mut how = plan(DeliveryMode::Paste);
    how.shift_paste_apps = vec!["one".into()];
    let fake = Fake::start(&d.bus, "x", how).await;
    let proxy = ready(&mut d).await;
    d.window("one");
    record(&fake, &proxy, 1).await;
    proxy.stop_recording().await.unwrap();
    fake.wait_for("ReportDelivery 101").await;
    d.run("wtype", &["-k", "a"]);
    pause(200).await;
    assert_eq!(d.got("one"), "xa");
}

/// Many pastes in a row, each into a window that first has to be focused.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs sway, foot, wl-clipboard, grim and wtype"]
async fn every_paste_arrives() {
    many_pastes(Desktop::start()).await;
    many_pastes(Desktop::without_keyboard()).await;
}

async fn many_pastes(mut d: Desktop) {
    let mut how = plan(DeliveryMode::Paste);
    how.shift_paste_apps = vec!["one".into()];
    how.restore_clipboard = false;
    let fake = Fake::start(&d.bus, "x", how).await;
    let proxy = ready(&mut d).await;
    d.window("two");
    d.window("one");
    for i in 1..=40 {
        d.focus("one");
        record(&fake, &proxy, i).await;
        d.focus("two");
        proxy.stop_recording().await.unwrap();
        let session = 100 + i;
        let report = fake.wait_for(&format!("ReportDelivery {session}")).await;
        assert_eq!(report, format!("ReportDelivery {session} pasted"));
        eventually("the text", || d.got("one").len() == i);
    }
    assert_eq!(d.got("two"), "");
}
