//! From sound to text: whole recordings, segments while recording goes on,
//! and polishing. Knows nothing of sessions; dropping a future cancels it.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::sync::mpsc;
use transcriber_core::config::{Config, Kind, Provider};
use transcriber_core::text::join_segments;
use transcriber_core::vocabulary::{estimate_tokens, is_prompt_echo, whisper_prompt, TOKEN_LIMIT};

use crate::audio::speech::{is_blank, quietest_middle, trim};
use crate::audio::Clip;
use crate::providers::{Failure, Polisher, Request, Speech};
use crate::recorder::Segment;

/// Groq rejects files over 25 MB, and others are modelled on the same API.
const MAX_UPLOAD: usize = 24_000_000;

/// A transcript and who made it.
#[derive(Debug, Clone, PartialEq)]
pub struct Transcript {
    pub text:     String,
    pub provider: String,
}

// ── Whole recordings ─────────────────────────────────────────────────────────

/// Transcribe a recording with the configured provider, or failing that the
/// fallback. An empty text means nobody spoke. Errors are for the user.
pub async fn transcribe(speech: &Arc<dyn Speech>, cfg: &Config, samples: &[i16], rate: u32) -> Result<Transcript, String> {
    let clip = Arc::new(Clip::new(trim(samples, rate).to_vec(), rate));
    let main = cfg.transcriber().ok_or_else(|| format!("There is no provider called \"{}\". Choose one in Settings.", cfg.transcription.provider))?;
    let fallback = cfg.fallback_transcriber();
    let mut errors = Vec::new();
    for (id, provider) in std::iter::once(main).chain(fallback) {
        let label = provider.label(id);
        let result = match provider.problem() {
            Some(problem) => Err(Failure::permanent(problem)),
            None          => with_retries(speech, cfg, provider, clip.clone(), fallback.is_none()).await,
        };
        match result {
            Ok(text) => return Ok(Transcript { text, provider: label }),
            Err(e) => {
                tracing::warn!("{label} could not transcribe: {e}");
                errors.push(format!("{label}: {e}"));
            }
        }
    }
    Err(errors.join(". "))
}

/// Try again after passing troubles. `patient` when there is nothing to fall
/// back to.
async fn with_retries(speech: &Arc<dyn Speech>, cfg: &Config, provider: &Provider, clip: Arc<Clip>, patient: bool) -> Result<String, Failure> {
    let (mut tries, longest_wait) = if patient { (3, Duration::from_secs(10)) } else { (2, Duration::from_secs(1)) };
    let mut pause = Duration::from_millis(300);
    loop {
        let e = match sized(speech, cfg, provider, clip.clone()).await {
            Ok(text) => return Ok(text),
            Err(e)   => e,
        };
        if e.timed_out {
            // That was a long wait already. One more try is worth it if there
            // is no other way: connections die silently when a laptop sleeps
            // or changes networks.
            tries = if patient { tries.min(2) } else { 1 };
        }
        tries -= 1;
        let wait = e.retry_after.unwrap_or(pause);
        if !e.transient || tries == 0 || wait > longest_wait {
            return Err(e);
        }
        tracing::info!("transcribing failed ({e}); trying again");
        tokio::time::sleep(wait).await;
        pause *= 2;
    }
}

/// Split what is too large to upload.
fn sized<'a>(speech: &'a Arc<dyn Speech>, cfg: &'a Config, provider: &'a Provider, clip: Arc<Clip>) -> BoxFuture<'a, Result<String, Failure>> {
    Box::pin(async move {
        // FLAC may be refused, so go by the size of the WAV if that is close.
        let limited = matches!(provider.kind, Kind::Groq | Kind::Openai);
        if limited && clip.samples.len() * 2 > MAX_UPLOAD {
            let bytes = {
                let clip = clip.clone();
                let flac = provider.kind == Kind::Groq;
                tokio::task::spawn_blocking(move || flac.then(|| clip.flac()).flatten().map_or(clip.samples.len() * 2, <[u8]>::len))
                    .await
                    .expect("encoding doesn't panic")
            };
            if bytes > MAX_UPLOAD {
                let at = quietest_middle(&clip.samples, clip.rate);
                tracing::info!("splitting a recording of {:.0} s, which is too large to send", clip.secs());
                let mut texts = Vec::new();
                for half in [&clip.samples[..at], &clip.samples[at..]] {
                    texts.push(sized(speech, cfg, provider, Arc::new(Clip::new(half.to_vec(), clip.rate))).await?);
                }
                return Ok(join_segments(&texts));
            }
        }
        request(speech, cfg, provider, clip, None).await
    })
}

/// One request. `before` is the text that precedes this clip, if any.
async fn request(speech: &Arc<dyn Speech>, cfg: &Config, provider: &Provider, clip: Arc<Clip>, before: Option<&str>) -> Result<String, Failure> {
    // Only Whisper takes a prompt; Deepgram gets the terms as a list.
    let whisper = !provider.kind.streams();
    let vocabulary = whisper.then(|| whisper_prompt(cfg.terms())).flatten();
    let context = before.filter(|_| whisper).and_then(|b| context(b, vocabulary.as_deref()));
    let ask = |prompt: Option<String>| {
        speech.transcribe(Request {
            provider: provider.clone(),
            clip: clip.clone(),
            language: cfg.transcription.language.clone(),
            prompt,
            terms: cfg.terms().to_vec(),
        })
    };
    let mut text = match &context {
        None      => ask(vocabulary.clone()).await?,
        Some(ctx) => {
            // The words closest to the audio belong at the end of the prompt.
            let prompt = vocabulary.as_ref().map_or_else(|| ctx.clone(), |v| format!("{v}. {ctx}"));
            let text = ask(Some(prompt.clone())).await?;
            if repeats(ctx, &text) || is_prompt_echo(&prompt, &text) {
                tracing::info!("the transcript repeats its context; asking again without");
                ask(vocabulary.clone()).await?
            } else {
                text
            }
        }
    };
    // Whisper answers silence with its own prompt.
    if vocabulary.is_some_and(|v| is_prompt_echo(&v, &text)) {
        tracing::info!("the transcript is only the vocabulary echoed back; ignoring it");
        text.clear();
    }
    Ok(text)
}

/// Enough for names and the thread of a sentence, little enough to leave the
/// vocabulary its room.
const CONTEXT_CHARS: usize = 200;

/// The last words of `before`, as far as they fit into Whisper's prompt next
/// to the vocabulary.
fn context(before: &str, vocabulary: Option<&str>) -> Option<String> {
    let used: Vec<String> = vocabulary.into_iter().flat_map(|v| v.split(", ")).map(str::to_string).collect();
    // The same pessimistic 3 characters a token as the vocabulary's own.
    let room = (TOKEN_LIMIT.saturating_sub(estimate_tokens(&used) + 2) * 3).min(CONTEXT_CHARS);
    let before = before.trim();
    let mut tail: Vec<&str> = Vec::new();
    let mut len = 0;
    for word in before.split_whitespace().rev() {
        len += word.chars().count() + 1;
        if len > room {
            break;
        }
        tail.push(word);
    }
    tail.reverse();
    (tail.len() >= 3).then(|| tail.join(" "))
}

/// Whether `text` starts with the end of `context` or is nothing but a piece
/// of it: Whisper read its prompt aloud. Three words can be coincidence.
fn repeats(context: &str, text: &str) -> bool {
    const MIN: usize = 4;
    let words = |s: &str| -> Vec<String> {
        s.split_whitespace().map(|w| w.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase()).filter(|w| !w.is_empty()).collect()
    };
    let (context, text) = (words(context), words(text));
    let starts_with_the_end = (MIN..=context.len().min(text.len())).any(|n| context.ends_with(&text[..n]));
    let is_a_piece          = text.len() >= MIN && context.windows(text.len()).any(|w| w == text);
    starts_with_the_end || is_a_piece
}

// ── Segments, while recording ────────────────────────────────────────────────

/// Whisper drops real speech now and then. A segment with this much of it
/// and no text is checked by sending the whole recording.
const SPEECH_NEEDS_TEXT_SECS: f32 = 2.0;

/// Transcribe segments as they come in, until the channel closes. `None` if
/// any of them failed: the pieces can't make up the whole any more.
pub async fn transcribe_segments(speech: Arc<dyn Speech>, cfg: Arc<Config>, rate: u32, mut segments: mpsc::UnboundedReceiver<Segment>) -> Option<Transcript> {
    let (id, provider) = cfg.transcriber()?;
    // whisper.cpp uses every core for a single one.
    let at_once = if provider.kind == Kind::WhisperCpp { 1 } else { 2 };
    let mut texts: Vec<Option<String>> = Vec::new();
    let mut waiting: VecDeque<(usize, Segment)> = VecDeque::new();
    let mut running = FuturesUnordered::new();
    let mut open = true;
    loop {
        while running.len() < at_once {
            let Some((i, segment)) = waiting.pop_front() else { break };
            let before = i.checked_sub(1).and_then(|p| texts[p].clone());
            let (speech, cfg) = (&speech, &cfg);
            running.push(async move {
                if is_blank(&segment.samples, rate) {
                    return Ok((i, String::new()));
                }
                let clip = Arc::new(Clip::new(trim(&segment.samples, rate).to_vec(), rate));
                let text = request(speech, cfg, provider, clip, before.as_deref()).await?;
                if text.is_empty() && segment.speech_secs >= SPEECH_NEEDS_TEXT_SECS {
                    return Err(Failure::permanent("speech, but no text"));
                }
                Ok(if segment.speech_secs <= 0.0 { without_stock_phrase(text) } else { text }).map(|t| (i, t))
            });
        }
        if !open && running.is_empty() {
            break;
        }
        tokio::select! {
            segment = segments.recv(), if open => match segment {
                Some(s) => {
                    waiting.push_back((texts.len(), s));
                    texts.push(None);
                }
                None => open = false,
            },
            Some(done) = running.next() => match done {
                Ok((i, text)) => texts[i] = Some(text),
                Err(e) => {
                    tracing::warn!("a segment could not be transcribed ({e}); the whole recording will be sent");
                    return None;
                }
            },
        }
    }
    let texts: Vec<String> = texts.into_iter().flatten().collect();
    Some(Transcript { text: join_segments(&texts), provider: provider.label(id) })
}

/// Drop a phrase Whisper is known to hear in background noise. Only for audio
/// in which no speech was noticed: people do say "thank you".
pub fn without_stock_phrase(text: String) -> String {
    const STOCK: [&str; 5] = ["thank you", "thanks for watching", "thank you for watching", "you", "wwwfeyyaztv"];
    let plain: String = text.to_lowercase().chars().filter(|c| c.is_alphanumeric() || *c == ' ').collect();
    if STOCK.contains(&plain.trim()) {
        tracing::info!("ignoring a phrase that Whisper makes up out of noise");
        return String::new();
    }
    text
}

// ── Polishing ────────────────────────────────────────────────────────────────

/// Polish `raw`. The caller falls back to `raw` on an error.
pub async fn polish(polisher: &Arc<dyn Polisher>, cfg: &Config, app: Option<&str>, raw: &str) -> Result<String, String> {
    let (id, provider) = cfg.polisher().ok_or_else(|| format!("There is no provider called \"{}\".", cfg.polish.provider))?;
    let label = provider.label(id);
    if !provider.kind.polishes() {
        return Err(format!("{label} can't polish text. Choose another provider in Settings."));
    }
    if let Some(problem) = provider.problem() {
        return Err(format!("{label}: {problem}"));
    }
    let limit = Duration::from_secs(u64::from(cfg.polish.timeout_secs.max(1)));
    let work = polisher.polish(provider.clone(), cfg.polish_prompt(app), raw.to_string());
    match tokio::time::timeout(limit, work).await {
        Ok(Ok(text)) if !text.trim().is_empty() => Ok(text.trim().to_string()),
        Ok(Ok(_))  => Err(format!("{label}: the reply was empty")),
        Ok(Err(e)) => Err(format!("{label}: {e}")),
        Err(_)     => Err(format!("{label}: no reply within {} s", limit.as_secs())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::fake::{says, Transcriber};

    #[test]
    fn context_is_the_tail_and_leaves_room_for_the_vocabulary() {
        let long = "word ".repeat(200) + "the very end.";
        let tail = context(&long, None).unwrap();
        assert!(tail.ends_with("the very end.") && tail.chars().count() <= CONTEXT_CHARS);
        let terms: Vec<String> = vec!["Chattanooga".into(); 200];
        let full = whisper_prompt(&terms).unwrap();
        let both = context(&long, Some(&full)).map_or(0, |c| c.chars().count().div_ceil(3));
        let used: Vec<String> = full.split(", ").map(str::to_string).collect();
        assert!(both + estimate_tokens(&used) <= TOKEN_LIMIT);
        assert_eq!(context("too short", None), None);
    }

    #[test]
    fn a_prompt_read_aloud_is_noticed() {
        let ctx = "and then we went to the old harbour";
        assert!(repeats(ctx, "We went to the old harbour. It was cold."));
        assert!(repeats(ctx, "And then we went"));
        assert!(!repeats(ctx, "The old harbour was closed."));
        assert!(!repeats(ctx, "It was cold."));
        assert!(!repeats(ctx, ""));
    }

    #[test]
    fn stock_phrases_go_only_when_they_are_all_there_is() {
        assert_eq!(without_stock_phrase("Thank you.".into()), "");
        assert_eq!(without_stock_phrase("Thank you, Anna.".into()), "Thank you, Anna.");
    }

    #[tokio::test]
    async fn recordings_too_large_to_upload_are_split() {
        let mut cfg = Config::default();
        cfg.transcription.provider = "custom".into();
        cfg.providers.get_mut("custom").unwrap().url = "http://localhost:1/v1".into();
        let mut n = 0;
        let fake = Transcriber::new(move |_| {
            n += 1;
            says(["First.", "Second."][n - 1])
        });
        let speech: Arc<dyn Speech> = fake.clone();
        let samples = vec![500; 14 * 60 * 16_000];
        assert_eq!(transcribe(&speech, &cfg, &samples, 16_000).await.unwrap().text, "First. Second.");
        let asked = fake.asked.lock().unwrap();
        assert_eq!(asked.iter().map(|r| r.clip.samples.len()).sum::<usize>(), samples.len());
        assert!(asked.iter().all(|r| r.clip.samples.len() * 2 < MAX_UPLOAD));
    }

    #[tokio::test(start_paused = true)]
    async fn only_passing_troubles_are_tried_again() {
        let slow   = || Failure::timeout();
        let busy   = || Failure { transient: true, ..Failure::permanent("503") };
        let quota  = || Failure { retry_after: Some(Duration::from_secs(3600)), ..busy() };
        let badkey = || Failure::permanent("401");
        for (failure, fallback, tries) in [
            (busy(), false, 3), (slow(), false, 2), (quota(), false, 1), (badkey(), false, 1),
            (busy(), true, 2),  (slow(), true, 1),
        ] {
            let mut cfg = Config::default();
            cfg.providers.get_mut("groq").unwrap().api_key = "k".into();
            cfg.transcription.fallback = if fallback { "deepgram".into() } else { String::new() };
            let (name, fake) = (failure.message.clone(), Transcriber::new(move |_| (0, Err(failure.clone()))));
            let speech: Arc<dyn Speech> = fake.clone();
            assert!(transcribe(&speech, &cfg, &[500; 16_000], 16_000).await.is_err());
            assert_eq!(fake.asked.lock().unwrap().len(), tries, "{name}, fallback: {fallback}");
        }
    }
}
