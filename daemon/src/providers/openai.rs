//! OpenAI-compatible servers: Groq, Gemini's compatibility layer, and
//! whatever the user runs.

use std::time::Duration;

use reqwest::multipart;
use serde_json::Value;
use transcriber_core::config::Kind;

use super::http::{fetch, Failure};

pub struct Transcription<'a> {
    pub url:      &'a str,
    pub key:      Option<&'a str>,
    pub model:    &'a str,
    pub language: Option<&'a str>,
    pub prompt:   Option<&'a str>,
    /// Ask for `verbose_json`, whose timestamps give made-up segments away.
    /// Not every compatible server has it.
    pub verbose:  bool,
    pub limit:    Duration,
}

impl Transcription<'_> {
    pub async fn send(&self, http: &reqwest::Client, audio: Vec<u8>, format: &str) -> Result<String, Failure> {
        let file = multipart::Part::bytes(audio).file_name(format!("audio.{format}")).mime_str(&format!("audio/{format}"))?;
        let mut form = multipart::Form::new().text("model", self.model.to_string()).part("file", file);
        for (name, value) in [("language", self.language), ("prompt", self.prompt), ("response_format", self.verbose.then_some("verbose_json"))] {
            if let Some(value) = value.filter(|v| !v.is_empty()) {
                form = form.text(name, value.to_string());
            }
        }
        let mut request = http.post(self.url).timeout(self.limit).multipart(form);
        if let Some(key) = self.key {
            request = request.bearer_auth(key);
        }
        transcript(&fetch(request).await?)
    }
}

fn transcript(reply: &Value) -> Result<String, Failure> {
    if let Some(text) = without_invented_segments(reply) {
        return Ok(text);
    }
    reply["text"].as_str().map(|s| s.trim().to_string()).ok_or_else(|| Failure::permanent("the reply had no text in it"))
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
/// reply has no segments (plain `json`) or nothing was dropped.
fn without_invented_segments(reply: &Value) -> Option<String> {
    /// Seconds a segment may overrun the audio: timestamps are 20 ms
    /// granular, and a 30 s window is reported as 29.98 s.
    const OVERRUN_SLACK:     f64   = 0.5;
    const FULL_WINDOW_SECS:  f64   = 29.5;
    /// 30 s of real speech is 60+ words; the stock phrases are a few.
    const FULL_WINDOW_WORDS: usize = 15;

    let duration = reply["duration"].as_f64()?;
    let segments = reply["segments"].as_array()?;
    let mut dropped = 0;
    let kept: Vec<&str> = segments
        .iter()
        .filter_map(|seg| {
            let text  = seg["text"].as_str()?;
            let start = seg["start"].as_f64()?;
            let end   = seg["end"].as_f64()?;
            let fake = end > duration + OVERRUN_SLACK
                || (end - start >= FULL_WINDOW_SECS && text.split_whitespace().count() < FULL_WINDOW_WORDS);
            if fake {
                tracing::info!("dropping an invented segment at {start:.2}-{end:.2} s of {duration:.2} s");
                dropped += 1;
                return None;
            }
            Some(text.trim())
        })
        .collect();
    (dropped > 0).then(|| kept.join(" ").trim().to_string())
}

/// Far beyond any `polish.timeout_secs`; the caller enforces that one.
const POLISH_LIMIT: Duration = Duration::from_secs(120);

pub async fn polish(
    http: &reqwest::Client, url: &str, key: Option<&str>, kind: Kind, model: &str, prompt: &str, text: &str,
) -> Result<String, Failure> {
    let mut request = http.post(url).timeout(POLISH_LIMIT).json(&polish_body(kind, model, prompt, text));
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    polished(&fetch(request).await?)
}

fn polish_body(kind: Kind, model: &str, prompt: &str, text: &str) -> Value {
    let mut body = serde_json::json!({
        "model": model,
        "messages": [
            { "role": "system", "content": prompt },
            { "role": "user",   "content": text   },
        ],
    });
    match kind {
        Kind::Groq => {
            // Groq's default of 1024 tokens would cut a long dictation short.
            // Its rate limits count what is asked for, so ask for no more
            // than about twice the text plus room to think.
            body["max_completion_tokens"] = (1024 + text.chars().count() * 2 / 3).into();
            if model.contains("gpt-oss") {
                body["reasoning_effort"] = "low".into();
            }
        }
        // Proofreading needs no deep thought, and thinking is most of the wait.
        Kind::Gemini if model.contains("gemini-3") => body["reasoning_effort"] = "low".into(),
        _ => {}
    }
    body
}

fn polished(reply: &Value) -> Result<String, Failure> {
    let choice = &reply["choices"][0];
    if choice["finish_reason"] == "length" {
        return Err(Failure::permanent("the reply was cut off"));
    }
    let text = choice["message"]["content"].as_str().unwrap_or_default();
    // Some local servers leave the model's thoughts in.
    let text = text.rsplit_once("</think>").map_or(text, |(_, rest)| rest).trim();
    if text.is_empty() {
        return Err(Failure::permanent("the reply was empty"));
    }
    Ok(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::super::fake;
    use super::*;
    use serde_json::json;

    fn seg(start: f64, end: f64, text: &str) -> Value {
        json!({ "start": start, "end": end, "text": text })
    }

    // Segment shapes below are from real Groq responses.

    #[test]
    fn a_trailing_subtitle_credit_is_dropped() {
        let r = json!({
            "duration": 60.736,
            "segments": [seg(0.0, 26.0, " On the books page."), seg(57.02, 59.84, " Then the historical ones."),
                         seg(60.0, 89.98, " www.feyyaz.tv")],
        });
        assert_eq!(transcript(&r).unwrap(), "On the books page. Then the historical ones.");
    }

    #[test]
    fn a_window_of_silence_is_dropped_even_inside_the_audio() {
        let r = json!({
            "duration": 70.0,
            "segments": [seg(0.0, 7.0, " Testing."), seg(30.0, 59.98, " Thank you."), seg(60.0, 64.0, " More.")],
        });
        assert_eq!(transcript(&r).unwrap(), "Testing. More.");
    }

    #[test]
    fn a_spoken_thank_you_is_kept() {
        let r = json!({
            "duration": 13.2,
            "text": " That's all for now. Thank you.",
            "segments": [seg(0.0, 11.4, " That's all for now."), seg(11.4, 12.6, " Thank you.")],
        });
        assert_eq!(transcript(&r).unwrap(), "That's all for now. Thank you.");
    }

    #[test]
    fn an_all_invented_reply_is_empty_and_no_text_is_an_error() {
        let r = json!({ "duration": 3.39, "text": " www.feyyaz.tv", "segments": [seg(0.0, 29.98, " www.feyyaz.tv")] });
        assert_eq!(transcript(&r).unwrap(), "");
        assert!(transcript(&json!({ "secret words": 1 })).is_err_and(|e| !e.message.contains("secret")));
    }

    #[test]
    fn empty_and_cut_off_replies_are_failures() {
        let reply = |content: Value, reason: &str| polished(&json!({ "choices": [{ "message": { "content": content }, "finish_reason": reason }] }));
        assert_eq!(reply("Hi.".into(), "stop").unwrap(), "Hi.");
        assert_eq!(reply("<think>hm</think>\n Hi.".into(), "stop").unwrap(), "Hi.");
        assert!(reply("  ".into(), "stop").is_err());
        assert!(reply(Value::Null, "stop").is_err());
        assert!(reply("Half a sen".into(), "length").is_err());
        assert!(polished(&json!({})).is_err());
    }

    #[test]
    fn long_texts_get_room_for_a_long_reply() {
        let text = "word ".repeat(2000);
        assert!(polish_body(Kind::Groq, "openai/gpt-oss-120b", "", &text)["max_completion_tokens"].as_u64().unwrap() > 5000);
        assert!(polish_body(Kind::Openai, "m", "", &text).get("reasoning_effort").is_none());
    }

    #[tokio::test]
    async fn a_keyless_server_can_polish() {
        let reply = json!({ "choices": [{ "message": { "content": "Done." }, "finish_reason": "stop" }] }).to_string();
        let (url, mut seen) = fake::serve(vec![(200, reply)]).await;
        let got = polish(&reqwest::Client::new(), &url, None, Kind::Openai, "m", "Fix it.", "dun").await.unwrap();
        assert_eq!(got, "Done.");
        assert!(!seen.recv().await.unwrap().head.to_lowercase().contains("authorization"));
    }
}
