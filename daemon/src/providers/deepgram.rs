//! Deepgram: live over a WebSocket, or a finished recording in one request.
//! <https://developers.deepgram.com/reference/speech-to-text/listen-streaming>

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::Url;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use transcriber_core::config::Provider;

use super::http::{fetch, Failure};
use super::{StreamEvent, StreamRequest};
use crate::audio::codec::pcm_bytes;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// The last words normally take well under a second. Past this, sending the
/// whole recording again is quicker.
const FLUSH_TIMEOUT:   Duration = Duration::from_secs(5);
/// Deepgram hangs up after about 10 s without audio or a KeepAlive, and asks
/// for one every 3 to 5 s. It must be a text frame.
const KEEP_ALIVE:      Duration = Duration::from_secs(4);

pub fn base(p: &Provider) -> String {
    let models = p.models_url();
    models.strip_suffix("/models").unwrap_or(&models).to_string()
}

/// `/listen` with the options live and prerecorded requests share.
pub fn listen_url(base: &str, model: &str, language: Option<&str>, terms: &[String]) -> Result<Url, Failure> {
    let mut url = Url::parse(&format!("{base}/listen")).map_err(|_| Failure::permanent("the server URL is not valid"))?;
    let nova3 = model.starts_with("nova-3");
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("model", model).append_pair("smart_format", "true");
        match language {
            Some(l)                                 => { q.append_pair("language", l); }
            // Without either, Deepgram assumes English.
            None if nova3 || model.starts_with("nova-2") => { q.append_pair("language", "multi"); }
            None                                    => {}
        }
        // Older models reject the whole request over this parameter.
        if nova3 {
            for term in keyterms(terms) {
                q.append_pair("keyterm", term);
            }
        }
    }
    Ok(url)
}

/// As many terms as fit. Over 500 tokens in all is an error, and 100 terms
/// is what Deepgram says is useful.
fn keyterms(terms: &[String]) -> impl Iterator<Item = &str> {
    let mut budget = 500usize;
    terms.iter().map(|t| t.trim()).filter(|t| !t.is_empty()).take(100).take_while(move |t| {
        // Names split into many tokens, so count 2 characters each.
        let cost = t.chars().count().div_ceil(2) + 1;
        let fits = cost <= budget;
        budget = budget.saturating_sub(cost);
        fits
    })
}

/// Transcribe a finished recording.
pub async fn transcribe(
    http: &reqwest::Client, url: Url, key: Option<&str>, audio: Vec<u8>, format: &str, limit: Duration,
) -> Result<String, Failure> {
    let request = http
        .post(url)
        .timeout(limit)
        .header("Authorization", format!("Token {}", key.unwrap_or_default()))
        .header("Content-Type", format!("audio/{format}"))
        .body(audio);
    let reply = fetch(request).await?;
    reply["results"]["channels"][0]["alternatives"][0]["transcript"]
        .as_str()
        .map(|s| s.trim().to_string())
        .ok_or_else(|| Failure::permanent("the reply had no text in it"))
}

/// Transcribe `audio` as it arrives, until it ends or nobody listens to
/// `events` any more.
pub async fn stream(base: &str, r: &StreamRequest, audio: mpsc::UnboundedReceiver<Vec<i16>>, events: mpsc::UnboundedSender<StreamEvent>) {
    let last = tokio::select! {
        ended = run(base, r, audio, &events) => match ended {
            Ok(())   => StreamEvent::Finished,
            Err(why) => StreamEvent::Broken(why),
        },
        () = events.closed() => return,
    };
    let _ = events.send(last);
}

async fn run(
    base: &str, r: &StreamRequest, mut audio: mpsc::UnboundedReceiver<Vec<i16>>, events: &mpsc::UnboundedSender<StreamEvent>,
) -> Result<(), String> {
    let mut url = listen_url(&base.replacen("http", "ws", 1), &r.provider.transcribe_model, r.language.as_deref(), &r.terms).map_err(|e| e.message)?;
    url.query_pairs_mut()
        .append_pair("encoding", "linear16")
        .append_pair("sample_rate", &r.rate.to_string())
        .append_pair("channels", "1")
        .append_pair("endpointing", "300");
    let mut request = url.as_str().into_client_request().map_err(|e| describe(&e))?;
    let key = r.provider.key()?.unwrap_or_default();
    let auth = format!("Token {key}").parse().map_err(|_| "the API key has characters that can't be sent")?;
    request.headers_mut().insert("Authorization", auth);

    let (ws, _) = tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(request))
        .await
        .map_err(|_| "connecting timed out")?
        .map_err(|e| describe(&e))?;
    let (mut sink, mut replies) = ws.split();

    let mut text = String::new();
    let mut keep_alive = tokio::time::interval(KEEP_ALIVE);
    keep_alive.reset();
    let flushed = tokio::time::sleep(Duration::MAX);
    tokio::pin!(flushed);
    let mut closing = false;
    loop {
        tokio::select! {
            chunk = audio.recv(), if !closing => {
                let message = match chunk {
                    Some(samples) if samples.is_empty() => continue,
                    Some(samples) => Message::Binary(pcm_bytes(&samples).into()),
                    None => {
                        closing = true;
                        flushed.as_mut().reset(tokio::time::Instant::now() + FLUSH_TIMEOUT);
                        Message::Text(r#"{"type":"CloseStream"}"#.into())
                    }
                };
                sink.send(message).await.map_err(|e| describe(&e))?;
                keep_alive.reset();
            }
            _ = keep_alive.tick(), if !closing => {
                sink.send(Message::Text(r#"{"type":"KeepAlive"}"#.into())).await.map_err(|e| describe(&e))?;
            }
            () = &mut flushed, if closing => return Err("the last words never came".into()),
            reply = replies.next() => match reply {
                Some(Ok(Message::Text(json))) => match parse(&json) {
                    Reply::Words(words) => {
                        if !text.is_empty() {
                            text.push(' ');
                        }
                        text.push_str(&words);
                        let _ = events.send(StreamEvent::Text(text.clone()));
                    }
                    // Sent once everything has been transcribed.
                    Reply::Summary if closing => return Ok(()),
                    Reply::Error(e) => return Err(e),
                    Reply::Summary | Reply::Other => {}
                },
                Some(Ok(Message::Close(frame))) => {
                    let why = frame.map(|f| f.reason.to_string()).filter(|r| !r.is_empty());
                    return Err(why.unwrap_or_else(|| "the connection was closed".into()));
                }
                Some(Ok(_))  => {}
                Some(Err(e)) => return Err(describe(&e)),
                None         => return Err("the connection was closed".into()),
            }
        }
    }
}

#[derive(Debug, PartialEq)]
enum Reply {
    Words(String),
    Summary,
    Error(String),
    Other,
}

fn parse(json: &str) -> Reply {
    let Ok(v) = serde_json::from_str::<Value>(json) else { return Reply::Other };
    match v["type"].as_str() {
        // Interim results may still change, and typed text can't be taken back.
        Some("Results") if v["is_final"] == true => {
            match v["channel"]["alternatives"][0]["transcript"].as_str().map(str::trim) {
                Some(words) if !words.is_empty() => Reply::Words(words.to_string()),
                _ => Reply::Other,
            }
        }
        Some("Metadata") => Reply::Summary,
        Some("Error")    => Reply::Error(v["description"].as_str().or(v["message"].as_str()).unwrap_or("unknown error").to_string()),
        _ => Reply::Other,
    }
}

fn describe(e: &WsError) -> String {
    match e {
        WsError::Http(r) => match r.status().as_u16() {
            401 | 403 => format!("{} invalid API key", r.status().as_u16()),
            code      => format!("{code} the connection was refused"),
        },
        WsError::Io(_)   => "could not connect".into(),
        _                => "the connection broke".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake;
    use super::*;
    use tokio::net::TcpListener;
    use transcriber_core::config::Kind;

    fn terms(t: &[&str]) -> Vec<String> {
        t.iter().map(|s| s.to_string()).collect()
    }

    fn request() -> StreamRequest {
        StreamRequest {
            provider: Provider { kind: Kind::Deepgram, api_key: "k".into(), transcribe_model: "nova-3".into(), ..Provider::default() },
            rate:     16_000,
            language: Some("en".into()),
            terms:    terms(&["AccuDose"]),
        }
    }

    fn results(text: &str, last: bool) -> Message {
        Message::Text(serde_json::json!({
            "type": "Results", "is_final": last, "channel": { "alternatives": [{ "transcript": text }] }
        }).to_string().into())
    }

    /// Accept one connection and play the server's part with `script`.
    async fn server<F, Fut>(script: F) -> String
    where
        F: FnOnce(tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            script(tokio_tungstenite::accept_async(socket).await.unwrap()).await;
        });
        base
    }

    async fn all(mut rx: mpsc::UnboundedReceiver<StreamEvent>) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        while let Some(e) = rx.recv().await {
            out.push(e);
        }
        out
    }

    #[test]
    fn parameters_are_encoded_and_each_term_has_its_own() {
        let url = listen_url("https://api.deepgram.com/v1", "nova-3", Some("en"), &terms(&["AT&T", "Fly Home", " "])).unwrap();
        assert_eq!(
            url.as_str(),
            "https://api.deepgram.com/v1/listen?model=nova-3&smart_format=true&language=en&keyterm=AT%26T&keyterm=Fly+Home"
        );
        let older = listen_url("https://x/v1", "nova-2", None, &terms(&["AT&T"])).unwrap();
        assert!(!older.as_str().contains("keyterm") && older.as_str().contains("language=multi"));
    }

    #[test]
    fn the_term_list_stays_within_the_token_limit() {
        let many: Vec<String> = (0..300).map(|i| format!("Chattanooga{i}")).collect();
        let kept: Vec<_> = keyterms(&many).collect();
        assert!(kept.len() > 20 && kept.iter().map(|t| t.len() / 2 + 1).sum::<usize>() <= 500);
    }

    #[tokio::test]
    async fn a_stream_is_finished_only_when_the_summary_arrives() {
        let base = server(|mut ws| async move {
            let audio = ws.next().await.unwrap().unwrap();
            assert_eq!(audio.into_data().len(), 4);
            ws.send(results("not yet", false)).await.unwrap();
            ws.send(results("Hello there.", true)).await.unwrap();
            assert!(ws.next().await.unwrap().unwrap().to_text().unwrap().contains("CloseStream"));
            ws.send(results("Bye.", true)).await.unwrap();
            ws.send(Message::Text(r#"{"type":"Metadata"}"#.into())).await.unwrap();
        })
        .await;
        let (audio, audio_rx) = mpsc::unbounded_channel();
        let (tx, rx) = mpsc::unbounded_channel();
        audio.send(vec![1, 2]).unwrap();
        drop(audio);
        stream(&base, &request(), audio_rx, tx).await;
        assert_eq!(all(rx).await, [
            StreamEvent::Text("Hello there.".into()),
            StreamEvent::Text("Hello there. Bye.".into()),
            StreamEvent::Finished,
        ]);
    }

    #[tokio::test]
    async fn a_dropped_connection_is_not_success() {
        let base = server(|mut ws| async move {
            ws.next().await.unwrap().unwrap();
            ws.send(results("Hello", true)).await.unwrap();
            ws.close(None).await.unwrap();
        })
        .await;
        let (audio, audio_rx) = mpsc::unbounded_channel();
        let (tx, rx) = mpsc::unbounded_channel();
        audio.send(vec![1, 2]).unwrap();
        stream(&base, &request(), audio_rx, tx).await;
        let events = all(rx).await;
        assert_eq!(events[0], StreamEvent::Text("Hello".into()));
        assert!(matches!(events[1], StreamEvent::Broken(_)));
    }

    #[tokio::test]
    async fn silence_on_the_line_is_bridged_with_keep_alives() {
        let (told, mut heard) = mpsc::unbounded_channel();
        let base = server(move |mut ws| async move {
            told.send(ws.next().await.unwrap().unwrap()).unwrap();
        })
        .await;
        let (_audio, audio_rx) = mpsc::unbounded_channel();
        let (tx, _rx) = mpsc::unbounded_channel();
        let r = request();
        let sender = tokio::spawn(async move { stream(&base, &r, audio_rx, tx).await });
        let got = tokio::time::timeout(KEEP_ALIVE + Duration::from_secs(2), heard.recv()).await.unwrap().unwrap();
        assert_eq!(got, Message::Text(r#"{"type":"KeepAlive"}"#.into()));
        sender.abort();
    }

    #[tokio::test]
    async fn an_encrypted_connection_can_at_least_be_attempted() {
        // Fails on the missing certificate, but only after TLS was set up:
        // rustls panics instead if no crypto backend was chosen.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("https://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { drop(listener.accept().await) });
        let (_audio, audio_rx) = mpsc::unbounded_channel();
        let (tx, rx) = mpsc::unbounded_channel();
        stream(&base, &request(), audio_rx, tx).await;
        assert!(matches!(all(rx).await[..], [StreamEvent::Broken(_)]));
    }

    #[tokio::test]
    async fn a_finished_recording_goes_up_as_it_is() {
        let reply = r#"{"results":{"channels":[{"alternatives":[{"transcript":"All of it."}]}]}}"#;
        let (url, mut seen) = fake::serve(vec![(200, reply.into())]).await;
        let url = listen_url(&url, "nova-3", Some("en"), &[]).unwrap();
        let text = transcribe(&reqwest::Client::new(), url, Some("k"), b"fLaC...".to_vec(), "flac", Duration::from_secs(5)).await;
        assert_eq!(text.unwrap(), "All of it.");
        let got = seen.recv().await.unwrap();
        assert!(got.head.starts_with("POST /listen?model=nova-3"));
        assert!(got.head.contains("Token k") && got.head.contains("audio/flac"));
        assert_eq!(got.body, b"fLaC...");
    }
}
