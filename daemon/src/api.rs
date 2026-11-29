use std::time::Duration;

use anyhow::{anyhow, Result};
use reqwest::multipart;

/// A non-2xx response, with enough of the body kept to say *why*.
///
/// `error_for_status()` discards the body, and the body is where providers put
/// the only useful part ("file too large", "invalid model", quota details).
#[derive(Debug)]
pub struct ApiError {
    pub status:      reqwest::StatusCode,
    /// Response body, truncated to `BODY_LIMIT` characters.
    pub body:        String,
    /// Parsed `Retry-After` header (delta-seconds form only), if present.
    pub retry_after: Option<Duration>,
}

const BODY_LIMIT: usize = 500;

impl ApiError {
    /// Worth retrying: rate limits and server-side failures. Everything else
    /// (bad key, bad model, file too large) will fail identically next time.
    pub fn is_retryable(&self) -> bool {
        self.status == reqwest::StatusCode::TOO_MANY_REQUESTS || self.status.is_server_error()
    }

    /// Short form for the UI, e.g. "413 file too large". Prefers the
    /// provider's own message (OpenAI-style `error.message`, or a top-level
    /// `message`) over the generic reason phrase.
    pub fn short(&self) -> String {
        let detail = serde_json::from_str::<serde_json::Value>(&self.body)
            .ok()
            .and_then(|v| {
                v["error"]["message"].as_str()
                    .or_else(|| v["error"].as_str())
                    .or_else(|| v["message"].as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| self.status.canonical_reason().unwrap_or("error").to_lowercase());
        format!("{} {}", self.status.as_u16(), truncate(&detail, 160))
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}: {}", self.status, self.body)
    }
}

impl std::error::Error for ApiError {}

/// Turn a non-2xx response into an `ApiError`, passing successes through.
pub async fn check_status(response: reqwest::Response) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(Duration::from_secs_f64);
    let body = response.text().await.unwrap_or_default();
    Err(ApiError { status, body: truncate(body.trim(), BODY_LIMIT), retry_after }.into())
}

/// Short user-facing form of any request error: the provider's own message
/// for HTTP errors, a plain phrase for timeouts and connection failures.
/// The full error (with response body) is for logs and history.
pub fn error_detail(e: &anyhow::Error) -> String {
    if let Some(api) = e.downcast_ref::<ApiError>() {
        api.short()
    } else if let Some(re) = e.downcast_ref::<reqwest::Error>() {
        if re.is_timeout() {
            "request timed out".into()
        } else if re.is_connect() {
            "could not connect".into()
        } else {
            re.to_string()
        }
    } else {
        e.to_string()
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None         => s.to_string(),
    }
}

/// POST `wav_bytes` to an OpenAI-compatible `/audio/transcriptions` endpoint
/// and return the transcribed text.
///
/// `prompt` is Whisper's spelling/style hint (see `AppConfig::active_prompt`).
/// It is capped at 224 tokens upstream and silently truncated beyond that, so
/// callers should budget for the limit rather than relying on the API to say so.
///
/// With `verbose` the request asks for `verbose_json`, and segments Whisper
/// made up are dropped (see `drop_hallucinated_segments`). Not every
/// OpenAI-compatible server supports that format, so it is opt-in.
#[allow(clippy::too_many_arguments)]
pub async fn transcribe(
    client: &reqwest::Client,
    api_url: &str,
    api_key: &str,
    model: &str,
    language: Option<&str>,
    prompt: Option<&str>,
    verbose: bool,
    wav_bytes: Vec<u8>,
) -> Result<String> {
    let file_part = multipart::Part::bytes(wav_bytes)
        .file_name("audio.wav")
        .mime_str("audio/wav")?;

    let mut form = multipart::Form::new()
        .text("model", model.to_string())
        .part("file", file_part);

    if let Some(lang) = language {
        form = form.text("language", lang.to_string());
    }

    if let Some(p) = prompt.filter(|p| !p.is_empty()) {
        form = form.text("prompt", p.to_string());
    }

    if verbose {
        form = form.text("response_format", "verbose_json");
    }

    let response = client
        .post(api_url)
        .bearer_auth(api_key)
        .multipart(form)
        .send()
        .await?;
    let response = check_status(response)
        .await?
        .json::<serde_json::Value>()
        .await?;

    if let Some(text) = drop_hallucinated_segments(&response) {
        return Ok(text);
    }
    response["text"]
        .as_str()
        .map(|s| s.trim().to_string())
        .ok_or_else(|| anyhow!("missing 'text' field in API response: {response}"))
}

/// Whisper decodes in 30-second windows. Given a window with no speech in it
/// (silence, or the last sliver of audio past a window boundary) it often
/// emits a stock phrase from its subtitle training data, "www.feyyaz.tv" or
/// "Thank you.", with no timestamps. The segment then spans the whole window
/// and so runs past the end of the audio, or covers exactly 30 s while
/// holding a handful of words. Real speech does neither, so a genuinely
/// spoken "thank you" keeps its own short timestamps and stays in.
///
/// Groq's `no_speech_prob` is 0 on these, so it can't be used instead.
///
/// Returns the transcript rebuilt from the kept segments, or `None` when the
/// response has no segments (plain `json`) or nothing was dropped.
fn drop_hallucinated_segments(response: &serde_json::Value) -> Option<String> {
    /// Seconds a segment may overrun the audio: timestamps are 20 ms
    /// granular, and a 30 s window is reported as 29.98 s.
    const OVERRUN_SLACK:     f64   = 0.5;
    const FULL_WINDOW_SECS:  f64   = 29.5;
    /// 30 s of real speech is 60+ words; the stock phrases are a few.
    const FULL_WINDOW_WORDS: usize = 15;

    let duration = response["duration"].as_f64()?;
    let segments = response["segments"].as_array()?;
    let mut dropped = false;
    let kept: Vec<&str> = segments
        .iter()
        .filter_map(|seg| {
            let text  = seg["text"].as_str()?;
            let start = seg["start"].as_f64()?;
            let end   = seg["end"].as_f64()?;
            let fake = end > duration + OVERRUN_SLACK
                || (end - start >= FULL_WINDOW_SECS && text.split_whitespace().count() < FULL_WINDOW_WORDS);
            if fake {
                tracing::info!("dropping hallucinated segment {start:.2}-{end:.2} s of {duration:.2} s: {text:?}");
                dropped = true;
                return None;
            }
            Some(text.trim())
        })
        .collect();
    dropped.then(|| kept.join(" ").trim().to_string())
}

/// Run `transcript` through an OpenAI-compatible chat-completions endpoint with
/// `system_prompt` as the system message, returning the assistant's reply.
pub async fn postprocess(
    client: &reqwest::Client,
    api_url: &str,
    api_key: &str,
    model: &str,
    system_prompt: &str,
    transcript: &str,
) -> Result<String> {
    if api_url.is_empty() {
        return Err(anyhow!("post-processing endpoint URL is empty"));
    }
    if api_key.is_empty() {
        return Err(anyhow!("post-processing API key is empty"));
    }

    let body = serde_json::json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user",   "content": transcript    },
        ],
    });

    let response = client
        .post(api_url)
        .bearer_auth(api_key)
        .json(&body)
        .send()
        .await?;
    let response = check_status(response)
        .await?
        .json::<serde_json::Value>()
        .await?;

    response["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.trim().to_string())
        .ok_or_else(|| anyhow!("missing 'choices[0].message.content' in response: {response}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(status: u16, body: &str) -> ApiError {
        ApiError {
            status: reqwest::StatusCode::from_u16(status).unwrap(),
            body: body.into(),
            retry_after: None,
        }
    }

    #[test]
    fn short_prefers_provider_message() {
        let e = err(413, r#"{"error":{"message":"file too large","type":"invalid_request_error"}}"#);
        assert_eq!(e.short(), "413 file too large");
        assert_eq!(err(502, "<html>").short(), "502 bad gateway");
    }

    #[test]
    fn retryable_statuses() {
        assert!(err(429, "").is_retryable());
        assert!(err(503, "").is_retryable());
        assert!(!err(401, "").is_retryable());
        assert!(!err(413, "").is_retryable());
    }

    fn seg(start: f64, end: f64, text: &str) -> serde_json::Value {
        serde_json::json!({ "start": start, "end": end, "text": text })
    }

    // Segment shapes below are from real Groq responses.

    #[test]
    fn a_trailing_subtitle_credit_is_dropped() {
        let r = serde_json::json!({
            "duration": 60.736,
            "segments": [seg(0.0, 26.0, " On the books page."), seg(57.02, 59.84, " Then the historical ones."),
                         seg(60.0, 89.98, " www.feyyaz.tv")],
        });
        assert_eq!(drop_hallucinated_segments(&r).as_deref(), Some("On the books page. Then the historical ones."));
    }

    #[test]
    fn a_window_of_silence_is_dropped_even_inside_the_audio() {
        let r = serde_json::json!({
            "duration": 70.0,
            "segments": [seg(0.0, 7.0, " Testing."), seg(30.0, 59.98, " Thank you."), seg(60.0, 64.0, " More.")],
        });
        assert_eq!(drop_hallucinated_segments(&r).as_deref(), Some("Testing. More."));
    }

    #[test]
    fn a_spoken_thank_you_is_kept() {
        let r = serde_json::json!({
            "duration": 13.2,
            "segments": [seg(0.0, 11.4, " That's all for now."), seg(11.4, 12.6, " Thank you.")],
        });
        assert_eq!(drop_hallucinated_segments(&r), None, "nothing dropped, so the API's own text is used");
    }

    #[test]
    fn plain_json_responses_are_left_alone() {
        assert_eq!(drop_hallucinated_segments(&serde_json::json!({ "text": "hi" })), None);
    }

    #[test]
    fn an_all_hallucinated_response_comes_back_empty() {
        let r = serde_json::json!({ "duration": 3.39, "segments": [seg(0.0, 29.98, " www.feyyaz.tv")] });
        assert_eq!(drop_hallucinated_segments(&r).as_deref(), Some(""));
    }

    #[test]
    fn truncate_is_char_safe() {
        assert_eq!(truncate("héllo", 2), "hé…");
        assert_eq!(truncate("hi", 5), "hi");
    }
}
