//! `transcriber models`: whisper.cpp models from Hugging Face.

use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use transcriber_core::config;

use crate::format::{print, size, table};

/// Pinned to one revision, so that a change upstream can't break downloads.
const REPOSITORY: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1";

pub struct Model {
    name:   &'static str,
    size:   u64,
    sha256: &'static str,
}

const fn model(name: &'static str, size: u64, sha256: &'static str) -> Model {
    Model { name, size, sha256 }
}

/// Sizes and hashes as published by Hugging Face for that revision. The q5
/// models are compressed: much smaller and nearly as good.
const MODELS: &[Model] = &[
    model("tiny",                77_691_713,    "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21"),
    model("tiny.en",             77_704_715,    "921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f"),
    model("base",                147_951_465,   "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe"),
    model("base.en",             147_964_211,   "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002"),
    model("small-q5_1",          190_085_487,   "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb"),
    model("small.en-q5_1",       190_098_681,   "bfdff4894dcb76bbf647d56263ea2a96645423f1669176f4844a1bf8e478ad30"),
    model("small",               487_601_967,   "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b"),
    model("small.en",            487_614_201,   "c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d"),
    model("medium-q5_0",         539_212_467,   "19fea4b380c3a618ec4723c3eef2eb785ffba0d0538cf43f8f235e7b3b34220f"),
    model("medium.en-q5_0",      539_225_533,   "76733e26ad8fe1c7a5bf7531a9d41917b2adc0f20f2e4f5531688a8c6cd88eb0"),
    model("medium",              1_533_763_059, "6c14d5adee5f86394037b4e4e8b59f1673b6cee10e3cf0b11bbdbee79c156208"),
    model("medium.en",           1_533_774_781, "cc37e93478338ec7700281a7ac30a10128929eb8f427dda2e865faa8f6da4356"),
    model("large-v3-turbo-q5_0", 574_041_195,   "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2"),
    model("large-v3-turbo",      1_624_555_275, "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69"),
    model("large-v3-q5_0",       1_081_140_203, "d75795ecff3f83b5faa89d1900604ad8c780abd5739fae406de19f23ecd98ad1"),
    model("large-v3",            3_095_033_483, "64d182b440b98d5203c4f9bd541544d84c605196c4f7b845dfa11fb23594d1e2"),
];

fn dir() -> PathBuf {
    config::data_dir().join("models")
}

fn file_name(name: &str) -> String {
    format!("ggml-{name}.bin")
}

fn find(name: &str) -> Result<&'static Model> {
    MODELS
        .iter()
        .find(|m| m.name == name)
        .with_context(|| format!("there is no model called \"{name}\". See: transcriber models list"))
}

/// Names of the models in `dir`, ours or not.
fn installed(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter_map(|f| Some(f.strip_prefix("ggml-")?.strip_suffix(".bin")?.to_string()))
        .collect();
    names.sort();
    names
}

pub fn list() {
    print(&render_list(&installed(&dir())));
}

fn render_list(installed: &[String]) -> String {
    let mark = |there: bool| if there { "installed" } else { "" };
    let mut rows: Vec<Vec<String>> = MODELS
        .iter()
        .map(|m| vec![m.name.into(), size(m.size), mark(installed.iter().any(|i| i == m.name)).into()])
        .collect();
    let others = installed.iter().filter(|i| !MODELS.iter().any(|m| m.name == **i));
    rows.extend(others.map(|i| vec![i.clone(), "?".into(), mark(true).into()]));
    format!(
        "{}\nBigger is more accurate and slower. \".en\" is English only; \"q5\" is compressed, nearly as good.\n",
        table(&rows)
    )
}

pub async fn download(name: &str) -> Result<()> {
    let model = find(name)?;
    let path = dir().join(file_name(name));
    if path.exists() {
        print(&format!("{name} is already installed\n"));
        return Ok(());
    }
    let client = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .user_agent("transcriber")
        .build()?;
    let part = path.with_extension("bin.part");
    tokio::select! {
        result = fetch(&client, REPOSITORY, model, &path, &part) => result?,
        _ = tokio::signal::ctrl_c() => {
            let _ = std::fs::remove_file(&part);
            bail!("stopped; nothing was installed");
        }
    }
    print(&format!("Installed {name}. To use it, choose Offline and this model in Transcriber Settings.\n"));
    Ok(())
}

/// Download to `part`, check it, and only then give it its real name: a model
/// that is there is complete.
async fn fetch(client: &reqwest::Client, base: &str, model: &Model, path: &Path, part: &Path) -> Result<()> {
    std::fs::create_dir_all(path.parent().context("no directory for models")?)?;
    // Not truncated until locked, in case another download is using it.
    let mut file = File::options().create(true).write(true).truncate(false).open(part)?;
    if file.try_lock().is_err() {
        bail!("{} is already being downloaded", model.name);
    }
    file.set_len(0)?;
    let result = async {
        let url = format!("{base}/{}", file_name(model.name));
        let mut response = client.get(&url).send().await?.error_for_status()?;
        let mut hash = Sha256::new();
        let mut progress = Progress::new(model);
        while let Some(chunk) = response.chunk().await? {
            progress.add(chunk.len() as u64);
            ensure!(progress.done <= model.size, "the file is larger than it should be");
            hash.update(&chunk);
            file.write_all(&chunk)?;
        }
        progress.finish();
        ensure!(progress.done == model.size, "the download ended early; try again");
        let got: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        ensure!(got == model.sha256, "the file is not the one expected (its checksum is wrong), so it was deleted");
        file.sync_all()?;
        std::fs::rename(part, path)?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(part);
    }
    result.with_context(|| format!("could not download {}", model.name))
}

/// Percentage on standard error, when someone is watching.
struct Progress {
    name:  &'static str,
    total: u64,
    done:  u64,
    drawn: Option<Instant>,
    shown: bool,
}

impl Progress {
    fn new(model: &Model) -> Self {
        let shown = std::io::stderr().is_terminal();
        if !shown {
            eprintln!("Downloading {} ({})", model.name, size(model.size));
        }
        Self { name: model.name, total: model.size, done: 0, drawn: None, shown }
    }

    fn add(&mut self, bytes: u64) {
        self.done += bytes;
        if self.shown && self.drawn.is_none_or(|t| t.elapsed() > Duration::from_millis(100)) {
            self.drawn = Some(Instant::now());
            self.draw();
        }
    }

    fn draw(&self) {
        let percent = self.done * 100 / self.total.max(1);
        eprint!("\rDownloading {}: {percent}% of {}  ", self.name, size(self.total));
    }

    fn finish(&self) {
        if self.shown {
            self.draw();
            eprintln!();
        }
    }
}

pub fn remove(name: &str) -> Result<()> {
    remove_from(&dir(), name)?;
    let cfg = crate::settings::read().ok().flatten().unwrap_or_default();
    let uses = |p: Option<(&str, &config::Provider)>| {
        p.is_some_and(|(_, p)| p.kind == config::Kind::WhisperCpp && p.transcribe_model == name)
    };
    if uses(cfg.transcriber()) || uses(cfg.fallback_transcriber()) {
        eprintln!("transcriber: the settings still use {name}; choose another model there");
    }
    Ok(())
}

fn remove_from(dir: &Path, name: &str) -> Result<()> {
    // Checked against what is there, so a name can't point elsewhere.
    ensure!(installed(dir).iter().any(|i| i == name), "{name} is not installed");
    std::fs::remove_file(dir.join(file_name(name)))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // SHA-256 of "hello".
    const HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    /// Only speaks to `serve`. Checking certificates would need some
    /// installed, which a build sandbox doesn't have.
    fn client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().danger_accept_invalid_certs(true).build().unwrap()
    }

    /// Serve one response and return the server's address.
    async fn serve(response: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"GET /ggml-test.bin "));
            s.write_all(response.as_bytes()).await.unwrap();
        });
        address
    }

    async fn fetch_test(response: &'static str, size: u64, sha256: &'static str) -> (Result<()>, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models").join("ggml-test.bin");
        let base = serve(response).await;
        let model = model("test", size, sha256);
        let result = fetch(&client(), &base, &model, &path, &path.with_extension("bin.part")).await;
        let left = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        (result, left)
    }

    #[tokio::test]
    async fn a_good_download_is_installed() {
        let ok = "HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello";
        let (result, left) = fetch_test(ok, 5, HELLO).await;
        result.unwrap();
        assert_eq!(left, ["ggml-test.bin"]);
    }

    #[tokio::test]
    async fn anything_else_leaves_nothing_behind() {
        let ok = "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\nhello";
        for (response, size, sha, why) in [
            (ok, 5, "00", "checksum"),
            (ok, 9, HELLO, "ended early"),
            (ok, 3, HELLO, "larger"),
            ("HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n", 5, HELLO, "404"),
        ] {
            let (result, left) = fetch_test(response, size, sha).await;
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains(why), "{error}");
            assert!(left.is_empty(), "{left:?}");
        }
    }

    #[tokio::test]
    async fn two_downloads_of_one_model_dont_mix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ggml-test.bin");
        let part = path.with_extension("bin.part");
        let other = File::create(&part).unwrap();
        other.lock().unwrap();
        let e = fetch(&client(), "http://127.0.0.1:1", &model("test", 5, HELLO), &path, &part).await;
        assert!(e.unwrap_err().to_string().contains("already being downloaded"));
        assert!(part.exists());
    }

    #[test]
    fn only_installed_models_can_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["ggml-base.en.bin", "ggml-mine.bin", "ggml-tiny.bin.part"] {
            File::create(dir.path().join(f)).unwrap();
        }
        assert_eq!(installed(dir.path()), ["base.en", "mine"]);
        let list = render_list(&installed(dir.path()));
        assert!(list.contains("base.en              148 MB  installed"), "{list}");
        assert!(list.contains("mine                 ?       installed"), "{list}");
        assert!(remove_from(dir.path(), "../x").is_err());
        remove_from(dir.path(), "mine").unwrap();
        assert_eq!(installed(dir.path()), ["base.en"]);
    }

    #[test]
    fn the_catalogue_is_well_formed() {
        for m in MODELS {
            assert!(m.sha256.len() == 64 && m.sha256.chars().all(|c| c.is_ascii_hexdigit()), "{}", m.name);
        }
        // What a new configuration asks for must be on offer.
        assert!(find(&config::Provider::builtin("offline").transcribe_model).is_ok());
        assert!(find("huge").is_err());
    }
}
