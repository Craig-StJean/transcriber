#!/usr/bin/env python3
"""The real daemon, overlay and command line together, in a Sway without a
screen, with a fake microphone and a fake provider. Everything runs on a
private bus and in a temporary directory, apart from the desktop it is started
from. Takes about 25 seconds.

    cargo build -p transcriber-daemon -p transcriber-overlay -p transcriber-cli
    nix shell nixpkgs#{pulseaudio,sway,foot,wl-clipboard,grim,wtype,dbus} -c python3 tests/end-to-end.py

Set SCREENSHOTS to a directory to keep pictures of the overlay. On a failure
the directory with all the logs is kept.
"""

import array
import json
import math
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import wave
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

BIN = Path(__file__).resolve().parent.parent / "target/debug"
RATE = 16_000
RAW, POLISHED = "this is the raw sentence", "This is the polished sentence."

requests = []  # (path, whether it carried FLAC)


class Provider(BaseHTTPRequestHandler):
    def do_GET(self):
        self.answer({"data": []})

    def do_POST(self):
        body = self.rfile.read(int(self.headers["content-length"]))
        requests.append((self.path, b"fLaC" in body))
        if self.path.endswith("/chat/completions"):
            self.answer({"choices": [{"message": {"content": POLISHED}, "finish_reason": "stop"}]})
        else:
            self.answer({"text": RAW})

    def answer(self, value):
        body = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


class World:
    def __init__(self, dir):
        self.dir = dir
        self.children = []
        self.env = {
            "PATH": os.environ["PATH"], "HOME": str(dir), "LC_ALL": "C.UTF-8",
            "XDG_RUNTIME_DIR": str(dir), "XDG_CONFIG_HOME": f"{dir}/config", "XDG_DATA_HOME": f"{dir}/data",
            "XDG_STATE_HOME": f"{dir}/state", "XDG_CACHE_HOME": f"{dir}/cache",
            "DBUS_SESSION_BUS_ADDRESS": f"unix:path={dir}/bus", "PULSE_SERVER": f"unix:{dir}/pulse.sock",
            "SWAYSOCK": f"{dir}/sway.sock", "WAYLAND_DISPLAY": "wayland-1",
            "GDK_BACKEND": "wayland", "GSK_RENDERER": "cairo", "GTK_A11Y": "none",
        }
        for name in ("XDG_DATA_DIRS", "LD_LIBRARY_PATH", "FONTCONFIG_FILE"):
            if name in os.environ:
                self.env[name] = os.environ[name]

    def spawn(self, name, *command, **env):
        log = open(self.dir / f"{name}.log", "a")
        child = subprocess.Popen(command, env={**self.env, **env}, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        self.children.append(child)
        return child

    def run(self, *command):
        return subprocess.run(command, env=self.env, capture_output=True, text=True, timeout=20)

    def cli(self, *args):
        return self.run(BIN / "transcriber", *args)

    def state(self):
        return json.loads(self.cli("status", "--json").stdout).get("state")

    def window(self, name):
        """A terminal that saves whatever is pasted into it."""
        out = self.dir / f"{name}.txt"
        self.spawn(name, "foot", "--app-id", name, "sh", "-c", f"stty raw -echo; : > {out}; exec cat >> {out}")
        until(f"the window {name}", out.exists)
        time.sleep(0.5)

    def pasted(self, name):
        return (self.dir / f"{name}.txt").read_text()

    def screenshot(self, name):
        if "SCREENSHOTS" in os.environ:
            self.run("grim", f"{os.environ['SCREENSHOTS']}/{name}.png")

    def ours(self, name):
        """Processes started here by D-Bus, which aren't our children."""
        for pid in filter(str.isdigit, os.listdir("/proc")):
            try:
                if Path(f"/proc/{pid}/comm").read_text().startswith(name[:15]):
                    if str(self.dir).encode() in Path(f"/proc/{pid}/environ").read_bytes():
                        yield int(pid)
            except OSError:
                pass  # Gone, or somebody else's.

    def start(self, url):
        dir = self.dir
        (dir / "config/transcriber").mkdir(parents=True)
        # Version 1 keys mixed with version 2, as a script may leave it.
        (dir / "config/transcriber/config.json").write_text(json.dumps({
            "provider": "custom", "custom_api_url": f"{url}/audio/transcriptions", "custom_model": "m",
            "postprocess_enabled": True, "postprocess_provider": "custom",
            "postprocess_custom_api_url": f"{url}/chat/completions", "postprocess_custom_model": "p",
            "vocabulary": ["AccuDose"],
            # The windows are terminals, but not by a name anyone would know.
            "delivery": {"mode": "paste", "shift_paste_apps": ["first", "sec*"]},
        }))
        (dir / "services").mkdir()
        (dir / "services/daemon.service").write_text(
            "[D-BUS Service]\nName=org.transcriber.Daemon\n"
            f'Exec=/bin/sh -c "exec {BIN}/transcriber-daemon >>{dir}/daemon.log 2>&1"\n')
        (dir / "bus.conf").write_text(
            f"<busconfig><type>session</type><listen>unix:path={dir}/bus</listen>"
            f"<servicedir>{dir}/services</servicedir><policy context='default'>"
            "<allow send_destination='*' eavesdrop='true'/><allow eavesdrop='true'/><allow own='*'/>"
            "</policy></busconfig>")
        self.spawn("dbus", "dbus-daemon", f"--config-file={dir}/bus.conf", "--nofork")
        until("the bus", (dir / "bus").exists)

        (dir / "pulse.pa").write_text(
            f"load-module module-native-protocol-unix socket={dir}/pulse.sock auth-anonymous=1\n"
            f"load-module module-null-sink sink_name=mic rate={RATE} channels=1\n")
        self.spawn("pulse", "pulseaudio", "-n", "-F", f"{dir}/pulse.pa", "--daemonize=no",
                   "--exit-idle-time=-1", "--use-pid-file=no")
        until("the sound server", (dir / "pulse.sock").exists)
        syllables = (int(6000 * math.sin(i / 9)) if i % 4160 < 3200 else 0 for i in range(RATE * 90))
        with wave.open(f"{dir}/speech.wav", "wb") as f:
            f.setparams((1, 2, RATE, 0, "NONE", ""))
            f.writeframes(array.array("h", syllables).tobytes())
        self.spawn("speech", "paplay", "--latency-msec=20", "--device=mic", f"{dir}/speech.wav")

        (dir / "sway.conf").write_text("output * resolution 1280x800\nxwayland disable\n")
        self.spawn("sway", "sway", "--config", f"{dir}/sway.conf",
                   WLR_BACKENDS="headless", WLR_LIBINPUT_NO_DEVICES="1", WLR_RENDERER="pixman")
        until("sway", lambda: (dir / "sway.sock").exists() and (dir / "wayland-1").exists())
        self.spawn("keyboard", "wtype", "-s", "3600000", "a")  # One that stays plugged in.

    def stop(self):
        for child in reversed(self.children):
            child.terminate()
        for child in self.children:
            try:
                child.wait(3)
            except subprocess.TimeoutExpired:
                child.kill()
        for pid in self.ours("transcriber-daemon"):
            os.kill(pid, signal.SIGTERM)


def until(what, done, limit=15):
    end = time.monotonic() + limit
    while not done():
        assert time.monotonic() < end, f"timed out: {what}"
        time.sleep(0.03)


def check(what, ok, detail=""):
    assert ok, f"{what}: {detail}"
    print(f"ok    {what}")


def story(w):
    # Not captured: the clipboard's owner would keep the pipe open.
    w.spawn("clipboard", "wl-copy", "--", "copied before")
    w.window("first")
    overlay = w.spawn("overlay", BIN / "transcriber-overlay")
    time.sleep(1.5)
    w.cli("status")
    check("asking for the status doesn't start the daemon", not (w.dir / "daemon.log").exists())

    r = w.cli("toggle")
    check("the first toggle starts the daemon and records", w.state() == "Recording", r.stderr)
    begun = time.monotonic()
    time.sleep(2.5)
    w.window("second")  # Wander off while talking.
    w.screenshot("recording")
    spoken = time.monotonic() - begun
    w.cli("toggle")
    until("the text", lambda: w.pasted("first") or w.pasted("second"))
    time.sleep(0.2)
    check("the text goes to the window it was started in", (w.pasted("first"), w.pasted("second")) == (POLISHED, ""),
          (w.pasted("first"), w.pasted("second")))
    w.screenshot("pasted")
    time.sleep(1.5)
    check("the clipboard is as it was", w.run("wl-paste", "-n").stdout == "copied before")

    row = json.loads(w.cli("history", "--json").stdout)[0]
    check("the history knows what happened",
          (row["delivery"], row["app"], row["text_original"]) == ("pasted", "first", RAW), row)
    check("nothing is missing from the recording", row["duration_ms"] / 1000 >= spoken, (row["duration_ms"], spoken))
    check("audio is sent and kept as FLAC", requests[0][1] and row["audio_path"].endswith(".flac"), requests)
    config = json.loads((w.dir / "config/transcriber/config.json").read_text())
    check("the settings were upgraded and backed up",
          config["version"] == 2 and (w.dir / "config/transcriber/config.v1.json").exists())

    texts = lambda: (w.pasted("first") + w.pasted("second")).count(POLISHED)
    w.cli("toggle")
    time.sleep(3)
    w.cli("cancel")
    time.sleep(0.5)
    w.screenshot("cancelled")
    w.cli("recover")
    until("the cancelled recording", lambda: texts() == 2)
    check("a cancelled recording can be recovered", True)
    time.sleep(1.5)

    w.cli("start")
    time.sleep(3)
    (daemon,) = w.ours("transcriber-daemon")
    os.kill(daemon, signal.SIGKILL)
    time.sleep(1)
    check("the overlay survives a crash of the daemon", overlay.poll() is None)
    r = w.cli("recover")
    until("the interrupted recording", lambda: texts() == 3)
    check("a recording survives a crash of the daemon", True, r.stderr)

    w.cli("start")
    w.cli("stop")
    time.sleep(1)
    check("the microphone isn't left on", w.state() != "Recording")


def main():
    server = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    dir = Path(tempfile.mkdtemp(prefix="transcriber-"))
    w = World(dir)
    try:
        w.start(f"http://127.0.0.1:{server.server_port}/v1")
        story(w)
    except AssertionError as e:
        sys.exit(f"FAIL  {e}\nLogs: {dir}")
    finally:
        w.stop()
    shutil.rmtree(dir, ignore_errors=True)


if __name__ == "__main__":
    main()
