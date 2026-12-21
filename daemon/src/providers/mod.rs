//! The services that turn sound into text and text into better text.
//!
//! The engine only knows the two traits; `Services` implements them with the
//! real thing.

mod deepgram;
mod http;
mod openai;
pub mod whisper_cpp;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio::sync::mpsc;
use transcriber_core::config::{Kind, Provider};

use crate::audio::Clip;

pub use http::{fetch, Failure};

/// One clip to transcribe.
#[derive(Clone)]
pub struct Request {
    pub provider: Provider,
    pub clip:     Arc<Clip>,
    pub language: Option<String>,
    /// Whisper's `prompt`: spelling hints and preceding text.
    pub prompt:   Option<String>,
    /// The vocabulary, for services that take it as a list instead.
    pub terms:    Vec<String>,
}

/// A live connection's settings.
#[derive(Clone)]
pub struct StreamRequest {
    pub provider: Provider,
    pub rate:     u32,
    pub language: Option<String>,
    pub terms:    Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// Everything transcribed so far.
    Text(String),
    /// The service confirmed that all audio was transcribed.
    Finished,
    /// The connection broke; the text so far is incomplete.
    Broken(String),
}

pub trait Speech: Send + Sync {
    fn transcribe(&self, request: Request) -> BoxFuture<'static, Result<String, Failure>>;
    /// Transcribe audio as it arrives. The end of `audio` asks for the last
    /// words; dropping the returned receiver ends it at once.
    fn stream(&self, request: StreamRequest, audio: mpsc::UnboundedReceiver<Vec<i16>>) -> mpsc::UnboundedReceiver<StreamEvent>;
    /// Get a connection ready, so the first request doesn't wait for one.
    fn warm_up(&self, provider: &Provider);
}

pub trait Polisher: Send + Sync {
    /// The model's reply; an empty or cut-off one is a failure.
    fn polish(&self, provider: Provider, prompt: String, text: String) -> BoxFuture<'static, Result<String, Failure>>;
}

pub struct Services {
    http:         reqwest::Client,
    /// Servers that turned FLAC down but took WAV.
    flac_refused: Arc<Mutex<HashSet<String>>>,
}

impl Services {
    pub fn new() -> anyhow::Result<Self> {
        // Every request sets its own overall timeout.
        let http = reqwest::Client::builder()
            .user_agent(concat!("transcriber/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(5))
            .tcp_keepalive(Duration::from_secs(20))
            .build()?;
        Ok(Self { http, flac_refused: Arc::default() })
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }
}

/// How long a transcription may take: a fixed part, and one that grows with
/// the audio for the upload and for servers that are slow themselves.
fn time_limit(kind: Kind, secs: f32) -> Duration {
    let (fixed, per_sec) = match kind {
        Kind::Groq | Kind::Deepgram | Kind::Gemini => (15.0, 0.25),
        // Possibly a CPU on the local network.
        Kind::Openai                               => (30.0, 2.0),
        Kind::WhisperCpp                           => (60.0, 4.0),
    };
    Duration::from_secs_f32(fixed + per_sec * secs)
}

/// Encoding takes long enough to be kept off the async threads.
async fn encoded(clip: &Arc<Clip>, flac: bool) -> (Vec<u8>, &'static str) {
    let clip = clip.clone();
    tokio::task::spawn_blocking(move || match flac.then(|| clip.flac()).flatten() {
        Some(bytes) => (bytes.to_vec(), "flac"),
        None        => (clip.wav().to_vec(), "wav"),
    })
    .await
    .expect("encoding doesn't panic")
}

impl Speech for Services {
    fn transcribe(&self, r: Request) -> BoxFuture<'static, Result<String, Failure>> {
        let http    = self.http.clone();
        let refused = self.flac_refused.clone();
        Box::pin(async move {
            let limit = time_limit(r.provider.kind, r.clip.secs());
            let key   = r.provider.key().map_err(Failure::permanent)?;
            match r.provider.kind {
                Kind::Gemini     => Err(Failure::permanent("can't transcribe")),
                Kind::WhisperCpp => whisper_cpp::transcribe(&r, limit).await,
                Kind::Deepgram   => {
                    let url = deepgram::listen_url(&deepgram::base(&r.provider), &r.provider.transcribe_model, r.language.as_deref(), &r.terms)?;
                    let (bytes, format) = encoded(&r.clip, true).await;
                    deepgram::transcribe(&http, url, key.as_deref(), bytes, format, limit).await
                }
                Kind::Groq | Kind::Openai => {
                    let url  = r.provider.transcribe_url();
                    let call = openai::Transcription {
                        url:      &url,
                        key:      key.as_deref(),
                        model:    &r.provider.transcribe_model,
                        language: r.language.as_deref(),
                        prompt:   r.prompt.as_deref(),
                        verbose:  r.provider.kind.has_segments(),
                        limit,
                    };
                    let flac = !refused.lock().unwrap().contains(&url);
                    let (bytes, format) = encoded(&r.clip, flac).await;
                    let first = call.send(&http, bytes, format).await;
                    match first {
                        // Many local servers read nothing but WAV, and say so in their own ways.
                        Err(e) if format == "flac" && r.provider.kind == Kind::Openai && e.may_be_the_format() => {
                            let (bytes, format) = encoded(&r.clip, false).await;
                            let text = call.send(&http, bytes, format).await?;
                            tracing::info!("this server doesn't take FLAC; sending WAV from now on");
                            refused.lock().unwrap().insert(url);
                            Ok(text)
                        }
                        other => other,
                    }
                }
            }
        })
    }

    fn stream(&self, r: StreamRequest, audio: mpsc::UnboundedReceiver<Vec<i16>>) -> mpsc::UnboundedReceiver<StreamEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let base = deepgram::base(&r.provider);
            deepgram::stream(&base, &r, audio, tx).await;
        });
        rx
    }

    fn warm_up(&self, provider: &Provider) {
        if provider.kind == Kind::WhisperCpp || provider.problem().is_some() {
            return;
        }
        // Any answer will do: what counts is the open connection.
        let request = self.http.head(provider.models_url()).timeout(Duration::from_secs(5));
        tokio::spawn(async move {
            if let Err(e) = request.send().await {
                tracing::debug!("could not connect ahead of time: {}", e.without_url());
            }
        });
    }
}

impl Polisher for Services {
    fn polish(&self, provider: Provider, prompt: String, text: String) -> BoxFuture<'static, Result<String, Failure>> {
        let http = self.http.clone();
        Box::pin(async move {
            let key = provider.key().map_err(Failure::permanent)?;
            openai::polish(&http, &provider.chat_url(), key.as_deref(), provider.kind, &provider.polish_model, &prompt, &text).await
        })
    }
}

/// A server on this machine that answers each request with the next of
/// `replies` and hands over what it was sent.
#[cfg(test)]
pub mod fake {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    pub struct Seen {
        pub head: String,
        pub body: Vec<u8>,
    }

    impl Seen {
        pub fn body_text(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }
    }

    pub async fn serve(replies: Vec<(u16, String)>) -> (String, mpsc::UnboundedReceiver<Seen>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            for (status, reply) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut data = Vec::new();
                let (mut head_end, mut want) = (0, usize::MAX);
                while data.len() < want {
                    let mut buf = [0u8; 65_536];
                    let n = socket.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if head_end == 0 {
                        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            head_end = at + 4;
                            let head = String::from_utf8_lossy(&data[..at]).to_lowercase();
                            let len = head.lines().find_map(|l| l.strip_prefix("content-length: ")).map_or(0, |l| l.parse().unwrap());
                            want = head_end + len;
                        }
                    }
                }
                let _ = tx.send(Seen {
                    head: String::from_utf8_lossy(&data[..head_end]).into_owned(),
                    body: data[head_end..].to_vec(),
                });
                let answer = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = socket.write_all(answer.as_bytes()).await;
            }
        });
        (url, rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(url: &str) -> Request {
        Request {
            provider: Provider { kind: Kind::Openai, url: format!("{url}/v1"), transcribe_model: "m".into(), ..Provider::default() },
            clip:     Arc::new(Clip::new(vec![100; 8000], 16_000)),
            language: Some("en".into()),
            prompt:   Some("AccuDose".into()),
            terms:    vec!["AccuDose".into()],
        }
    }

    #[tokio::test]
    async fn a_keyless_server_gets_flac_and_no_authorization() {
        let (url, mut seen) = fake::serve(vec![(200, r#"{"text":" Hello. "}"#.into())]).await;
        let text = Services::new().unwrap().transcribe(request(&url)).await.unwrap();
        assert_eq!(text, "Hello.");
        let got = seen.recv().await.unwrap();
        assert!(got.head.starts_with("POST /v1/audio/transcriptions "));
        assert!(!got.head.to_lowercase().contains("authorization"));
        assert!(got.body.windows(4).any(|w| w == b"fLaC"));
        assert!(got.body_text().contains("AccuDose"));
    }

    #[tokio::test]
    async fn a_server_that_refuses_flac_gets_wav_from_then_on() {
        let ok = || (200, r#"{"text":"ok"}"#.to_string());
        let (url, mut seen) = fake::serve(vec![(415, "{}".into()), ok(), ok()]).await;
        let services = Services::new().unwrap();
        assert_eq!(services.transcribe(request(&url)).await.unwrap(), "ok");
        assert_eq!(services.transcribe(request(&url)).await.unwrap(), "ok");
        let mut wavs = Vec::new();
        while let Ok(got) = seen.try_recv() {
            wavs.push(got.body.windows(4).any(|w| w == b"RIFF"));
        }
        assert_eq!(wavs, [false, true, true]);
    }

    #[test]
    fn long_recordings_get_more_time() {
        assert!(time_limit(Kind::Groq, 5.0) < Duration::from_secs(20));
        assert!(time_limit(Kind::Groq, 600.0) > Duration::from_secs(120));
    }
}
