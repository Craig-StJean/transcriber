//! What can go wrong with a request, in words fit for the user.

use std::time::Duration;

use reqwest::StatusCode;
use transcriber_core::text::truncate;

/// Never contains any part of a transcript, so it is safe to log and store.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    /// E.g. "401 invalid API key".
    pub message:     String,
    /// Might work if tried again.
    pub transient:   bool,
    /// It ran out of time rather than failing quickly.
    pub timed_out:   bool,
    pub status:      Option<u16>,
    pub retry_after: Option<Duration>,
}

impl Failure {
    pub fn permanent(message: impl Into<String>) -> Self {
        Self { message: message.into(), transient: false, timed_out: false, status: None, retry_after: None }
    }

    pub fn timeout() -> Self {
        Self { transient: true, timed_out: true, ..Self::permanent("timed out") }
    }

    /// A server that can't read the upload answers with one of these. Not
    /// the ones with a clear meaning of their own.
    pub fn may_be_the_format(&self) -> bool {
        matches!(self.status, Some(400 | 415 | 422 | 500))
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<reqwest::Error> for Failure {
    fn from(e: reqwest::Error) -> Self {
        if e.is_timeout() && !e.is_connect() {
            return Self::timeout();
        }
        if e.is_connect() || e.is_timeout() {
            return Self { transient: true, ..Self::permanent("could not connect") };
        }
        if e.is_builder() {
            return Self::permanent("the server URL is not valid");
        }
        if e.is_decode() {
            return Self::permanent("the reply made no sense");
        }
        Self { transient: true, ..Self::permanent("the connection broke") }
    }
}

/// Pass successes through. An error status keeps the provider's own message,
/// which is where the useful part is ("file too large", "invalid model").
async fn check(response: reqwest::Response) -> Result<reqwest::Response, Failure> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok()?.trim().parse::<f64>().ok())
        .and_then(|s| Duration::try_from_secs_f64(s).ok());
    let body = response.text().await.unwrap_or_default();
    Err(Failure {
        message: describe(status, &body),
        transient: status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error(),
        timed_out: false,
        status: Some(status.as_u16()),
        retry_after,
    })
}

/// "413 file too large": OpenAI's `error.message`, a plain `error` or
/// `message`, Deepgram's `err_msg`, or failing all that the standard phrase.
fn describe(status: StatusCode, body: &str) -> String {
    let said = serde_json::from_str::<serde_json::Value>(body).ok().and_then(|v| {
        [&v["error"]["message"], &v["error"], &v["message"], &v["err_msg"]].into_iter().find_map(|m| m.as_str().map(str::to_string))
    });
    let said = said.unwrap_or_else(|| status.canonical_reason().unwrap_or("error").to_lowercase());
    format!("{} {}", status.as_u16(), truncate(&said, 160))
}

/// Send and read a JSON reply.
pub async fn fetch(request: reqwest::RequestBuilder) -> Result<serde_json::Value, Failure> {
    let response = check(request.send().await?).await?;
    // The whole body first, so that a broken connection isn't taken for a
    // nonsensical reply.
    let bytes = response.bytes().await?;
    serde_json::from_slice(&bytes).map_err(|_| Failure::permanent("the reply made no sense"))
}

#[cfg(test)]
mod tests {
    use super::super::fake;
    use super::*;

    #[test]
    fn the_providers_own_words_are_used() {
        let said = |s, b| describe(StatusCode::from_u16(s).unwrap(), b);
        assert_eq!(said(413, r#"{"error":{"message":"file too large","type":"x"}}"#), "413 file too large");
        assert_eq!(said(400, r#"{"err_code":"Bad Request","err_msg":"unknown model"}"#), "400 unknown model");
        assert_eq!(said(502, "<html>"), "502 bad gateway");
    }

    #[tokio::test]
    async fn only_passing_troubles_are_transient() {
        let http = reqwest::Client::new();
        for (status, transient) in [(401, false), (413, false), (429, true), (503, true)] {
            let (url, _seen) = fake::serve(vec![(status, "{}".into())]).await;
            assert_eq!(fetch(http.get(url)).await.unwrap_err().transient, transient, "{status}");
        }
        let refused = fetch(http.get("http://127.0.0.1:9/")).await.unwrap_err();
        assert_eq!((refused.message.as_str(), refused.transient), ("could not connect", true));
    }

    #[tokio::test]
    async fn a_silent_server_times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let e = fetch(reqwest::Client::new().get(url).timeout(Duration::from_millis(50))).await.unwrap_err();
        assert!(e.timed_out && e.transient);
    }
}
