# Groq's limits

For the default models. Checked on 2026-12-21 against [Groq's rate limits page](https://console.groq.com/docs/rate-limits) and its [speech-to-text guide](https://console.groq.com/docs/speech-to-text). The Free plan's daily requests and tokens a minute were also confirmed from response headers. Your own account's limits are at <https://console.groq.com/settings/limits>.

## Transcribing: `whisper-large-v3-turbo`

| | Free | Developer |
|---|---|---|
| Requests a minute | 10 | 400 |
| Requests a day | **100** | 200,000 |
| Audio an hour | 1,800 s (30 min) | 400,000 s |
| Audio a day | 7,200 s (2 h) | 4,000,000 s |
| Largest file | 25 MB | 100 MB (25 MB as an upload, more by URL) |

$0.04 per hour of audio, and a request is billed as at least 10 s. `whisper-large-v3` has the same Free limits; on Developer it gets 300 requests a minute and 200,000 s an hour, at $0.111 per hour.

## Polishing: `openai/gpt-oss-120b`

| | Free | Developer |
|---|---|---|
| Requests a minute | 10 | 1,000 |
| Requests a day | **100** | 500,000 |
| Tokens a minute | 8,000 | 250,000 |
| Tokens a day | 200,000 | none listed |

Context of 131,072 tokens, of which at most 65,536 are output.

## How they are counted

- For the whole organization, so a second API key doesn't help. The page lists them per model: transcribing doesn't use up polishing's.
- Daily requests seem to come back gradually, one every 14.4 minutes on Free: after a single request, `x-ratelimit-reset-requests` was `14m24s`.
- Tokens count as `max_completion_tokens` plus the prompt, not what the reply really used (measured). Cached tokens don't count.
- Over a limit, the reply is 429 with `retry-after` in seconds. Every reply has `x-ratelimit-remaining-requests` (a day) and `x-ratelimit-remaining-tokens` (a minute). No header is documented for audio seconds.

## What that means here

- **Requests a day is the one to watch.** By default a dictation is one transcription request and at most one for polishing (none under `polish.min_words`), so Free allows about 100 dictations a day. Failed requests that are tried again come on top.
- **Splitting multiplies them.** `transcription.split_secs` is 0 (off) by default for that reason. Replaying 113 real recordings, the busiest 24 hours took 28 requests unsplit, 60 in pieces of at least 25 s and 90 at 15 s. To turn it on, 25 is a good value: the next pause nearly always comes before 30 s, so a piece still fits one of Whisper's windows, and about 75% of the audio has been sent by the time recording stops.
- When a segment is refused, the whole recording is sent in one more request at the end. If that is refused too, `transcription.fallback` takes over, or else the recording is kept for `transcriber recover`.
- When polishing is refused, the unpolished text is delivered. On Free that should happen to any text over about 7,000 characters (some 9 minutes of speech), because the request alone asks for more than 8,000 tokens.
