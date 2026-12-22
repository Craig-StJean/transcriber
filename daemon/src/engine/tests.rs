use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use transcriber_core::config::{DeliveryMode, Style};
use transcriber_core::event::Event;
use transcriber_core::session::State;

use super::fake::{config, says, unreachable, World};
use crate::audio::speech::tests::{noise, speech};
use crate::providers::{Failure, StreamEvent};

const RATE: usize = 16_000;

fn talk(secs: f32) -> Vec<i16> {
    speech(secs, 0.05, 0.0)
}

fn hush(secs: f32) -> Vec<i16> {
    noise(secs, 0.0)
}

fn polishing() -> transcriber_core::config::Config {
    let mut cfg = config();
    cfg.polish.enabled = true;
    cfg.polish.min_words = 0;
    cfg
}

// ── The regular way ──────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_dictation_is_saved_and_then_announced() {
    let w = World::new(config());
    w.record(&talk(3.0)).await;
    w.until_state("Done").await;
    assert_eq!(w.told(), ["Recording", "Transcribing", "text:Hello there.", "Done"]);
    assert_eq!(*w.log.text_saved.lock().unwrap(), [true]);
    let row = w.store.query("", 10, 0).unwrap().remove(0);
    assert_eq!((row.status.as_str(), row.provider.as_deref(), row.text_original), ("ok", Some("Groq"), None));
    assert!(row.duration_ms.unwrap() >= 3000);
    let (audio, _) = w.store.load_audio(row.id).unwrap();
    assert!(audio.len() >= 3 * RATE);
    assert_eq!(w.engine.last_text(), "Hello there.");
    w.settle().await;
    assert_eq!(w.spooled(), 0);
    let sessions: Vec<_> = w.log.events.lock().unwrap().iter().map(|(s, _)| *s).collect();
    assert!(sessions.iter().all(|s| *s == sessions[0]));
}

#[tokio::test(flavor = "multi_thread")]
async fn toggling_starts_stops_and_waits_its_turn() {
    let w = World::new(config());
    w.on_speech(|_| (300, Ok("One.".into())));
    w.engine.toggle().await.unwrap();
    assert!(w.engine.start().await.is_err(), "already recording");
    w.mic.hears(&talk(1.0));
    w.engine.toggle().await.unwrap();
    assert_eq!(w.engine.state(), State::Transcribing, "at once, not after the tail");
    w.engine.toggle().await.unwrap();
    w.engine.stop(None, "again");
    w.until_state("Done").await;
    assert_eq!(w.told(), ["Recording", "Transcribing", "text:One.", "Done"]);
    w.engine.toggle().await.unwrap();
    assert_eq!(w.engine.state(), State::Recording);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_syllable_after_the_key_press_is_kept() {
    let w = World::new(config());
    w.record(&talk(1.0)).await;
    w.mic.hears(&talk(0.15));
    w.until_state("Done").await;
    let row = &w.store.query("", 1, 0).unwrap()[0];
    assert_eq!(w.store.load_audio(row.id).unwrap().0.len(), (1.15 * RATE as f32) as usize);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_start_sound_is_not_part_of_the_recording() {
    let mut cfg = config();
    cfg.recording.cues = true;
    let w = World::new(cfg);
    w.beeps.start_ms.store(120, Ordering::Relaxed);
    w.engine.start().await.unwrap();
    w.mic.hears(&noise(0.1, 0.3));
    tokio::time::sleep(Duration::from_millis(200)).await;
    w.mic.hears(&talk(1.0));
    w.engine.stop(None, "test");
    w.until_state("Done").await;
    let row = &w.store.query("", 1, 0).unwrap()[0];
    assert_eq!(w.store.load_audio(row.id).unwrap().0.len(), RATE);
    w.until("the sound at the end", |w| w.beeps.done.load(Ordering::Relaxed) == 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_recording_is_on_disk_while_it_is_made() {
    let w = World::new(config());
    w.engine.start().await.unwrap();
    w.mic.hears(&talk(2.0));
    let file = || std::fs::read_dir(w.store.spool()).unwrap().next().unwrap().unwrap().path();
    w.until("the file to grow", |_| std::fs::metadata(file()).unwrap().len() as usize == 44 + 4 * RATE).await;
    w.engine.cancel();
}

// ── Polishing ────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn polishing_keeps_the_transcript_and_knows_the_app() {
    let mut cfg = polishing();
    cfg.polish.styles = vec![Style { apps: vec!["mail".into()], instructions: "Be warm.".into(), ..Style::default() }];
    let w = World::new(cfg);
    w.on_speech(|_| (200, Ok("hello there".into())));
    w.record(&talk(1.0)).await;
    let session = w.log.events.lock().unwrap()[0].0;
    w.engine.set_app(session + 5, "wrong");
    w.engine.set_app(session, "mail"); // late: transcription is under way
    w.until_state("Done").await;
    assert_eq!(w.told(), ["Recording", "Transcribing", "PostProcessing", "text:Polished.", "Done"]);
    let row = &w.store.query("", 1, 0).unwrap()[0];
    assert_eq!((row.text_original.as_deref(), row.app.as_deref()), (Some("hello there"), Some("mail")));
    assert!(w.editor.asked.lock().unwrap()[0].0.contains("Be warm."));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_polish_never_costs_the_transcript() {
    let mut cfg = polishing();
    cfg.polish.timeout_secs = 1;
    let w = World::new(cfg);
    for (i, bad) in [says("  "), (0, Err(Failure::permanent("the reply was cut off"))), (60_000, Ok("late".into()))].into_iter().enumerate() {
        w.forget();
        w.on_polish(move |_| bad.clone());
        w.record(&talk(1.0)).await;
        w.until_state("Done").await;
        assert!(w.told().contains(&"text:Hello there.".into()), "case {i}: {:?}", w.told());
        let row = &w.store.query("", 1, 0).unwrap()[0];
        assert_eq!((row.status.as_str(), &row.text_original), ("ok", &None));
    }
}

// ── Silence ──────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn auto_stop_waits_for_speech_and_then_for_real_silence() {
    let mut cfg = config();
    cfg.recording.auto_stop = true;
    cfg.recording.auto_stop_secs = 3.0;
    // Settings of the display must not matter.
    cfg.overlay.meter_gain = 0.0;
    cfg.overlay.meter_floor = 1.0;
    let w = World::new(cfg);
    w.engine.start().await.unwrap();
    w.mic.hears(&[hush(10.0), talk(2.0), hush(2.0), talk(2.0), hush(2.5)].concat());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(w.engine.state(), State::Recording);
    w.mic.hears(&hush(1.0));
    w.until_state("Done").await;
    assert!(w.log.levels.lock().unwrap().iter().all(|l| *l == 0.0));
}

#[tokio::test(flavor = "multi_thread")]
async fn recordings_stop_at_the_maximum_length() {
    let mut cfg = config();
    cfg.recording.max_secs = 2;
    let w = World::new(cfg);
    w.engine.start().await.unwrap();
    w.mic.hears(&talk(2.5));
    w.until_state("Done").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_voice_too_quiet_for_the_detector_is_transcribed_anyway() {
    let w = World::new(config());
    w.record(&noise(3.0, 0.002)).await;
    w.until_state("Done").await;
    assert!(w.told().contains(&"text:Hello there.".into()));

    w.forget();
    w.on_speech(|_| says("Thank you."));
    w.record(&noise(3.0, 0.002)).await;
    w.until_state("Idle").await;
    assert_eq!(w.told(), ["Recording", "Transcribing", "no-speech", "Idle"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn silence_and_key_slips_cost_nothing() {
    let w = World::new(config());
    for audio in [hush(1.0), talk(0.1)] {
        w.forget();
        w.record(&audio).await;
        w.until_state("Idle").await;
        assert_eq!(w.told(), ["Recording", "Transcribing", "no-speech", "Idle"]);
        assert!(w.requests().is_empty());
    }
    w.settle().await;
    assert_eq!((w.spooled(), w.store.query("", 10, 0).unwrap().len()), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_muted_microphone_is_pointed_out() {
    let w = World::new(config());
    w.record(&hush(5.0)).await;
    w.until_state("Error").await;
    assert!(w.told().iter().any(|e| e.contains("only silence")), "{:?}", w.told());
    assert!(w.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_echoed_vocabulary_is_silence() {
    let mut cfg = config();
    cfg.vocabulary.terms = vec!["AccuDose".into(), "Safehous".into()];
    let w = World::new(cfg);
    w.on_speech(|r| says(r.prompt.as_deref().unwrap()));
    w.record(&talk(1.0)).await;
    w.until_state("Idle").await;
    assert!(w.told().contains(&"no-speech".into()));
}

// ── Cancelling and recovering ────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_recording_can_be_brought_back() {
    let w = World::new(config());
    w.engine.start().await.unwrap();
    w.mic.hears(&talk(3.0));
    w.until("the audio", |w| w.engine.cell().current.as_ref().unwrap().recording.as_ref().unwrap().secs() >= 3.0).await;
    w.engine.cancel();
    assert_eq!(w.told(), ["Recording", "cancelled+", "Idle"]);
    w.engine.recover_last().await.unwrap(); // without waiting for anything
    w.until_state("Done").await;
    assert_eq!(w.told()[3..], ["Transcribing", "text:Hello there.", "Done"]);
    let rows = w.store.query("", 10, 0).unwrap();
    assert_eq!((rows.len(), rows[0].status.as_str(), rows[0].text.as_str()), (1, "ok", "Hello there."));
    w.settle().await;
    assert_eq!(w.spooled(), 0);
    assert_eq!(w.engine.recover_last().await.unwrap_err(), "There is no recording to recover.");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_slip_is_forgotten() {
    let w = World::new(config());
    w.engine.start().await.unwrap();
    w.mic.hears(&talk(1.0));
    w.engine.cancel();
    w.settle().await;
    assert_eq!(w.told(), ["Recording", "cancelled", "Idle"]);
    assert_eq!((w.spooled(), w.store.query("", 10, 0).unwrap().len()), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_transcription_silences_it_for_good() {
    let w = World::new(config());
    w.on_speech(|_| (300, Ok("Too late.".into())));
    w.record(&talk(3.0)).await;
    w.until("the request", |w| !w.requests().is_empty()).await;
    w.engine.cancel();
    w.on_speech(|_| says("The next one."));
    w.record(&talk(1.0)).await;
    w.until_state("Done").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(w.told(), ["Recording", "Transcribing", "cancelled+", "Idle", "Recording", "Transcribing", "text:The next one.", "Done"]);
    w.settle().await;
    let mut statuses: Vec<_> = w.store.query("", 10, 0).unwrap().into_iter().map(|e| e.status).collect();
    statuses.sort();
    assert_eq!(statuses, ["cancelled", "ok"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_dismisses_a_finished_session_and_nothing_more() {
    let w = World::new(config());
    w.record(&talk(1.0)).await;
    w.until_state("Done").await;
    w.engine.cancel();
    w.engine.cancel();
    assert_eq!(w.told()[2..], ["text:Hello there.", "Done", "Idle"]);
    assert_eq!(w.engine.last_text(), "Hello there.");
}

#[tokio::test(flavor = "multi_thread")]
async fn with_history_off_only_the_latest_failure_is_kept_and_unseen() {
    let mut cfg = config();
    cfg.history.enabled = false;
    let w = World::new(cfg);
    w.record(&talk(1.0)).await;
    w.until_state("Done").await;
    assert!(matches!(&w.log.events.lock().unwrap()[2].1, Event::Text { history_id: None, .. }));
    let files = || std::fs::read_dir(w.store.recordings()).unwrap().count();
    assert_eq!((files(), w.spooled()), (0, 0));

    w.on_speech(|_| (0, Err(Failure::permanent("401 invalid API key"))));
    for _ in 0..2 {
        w.forget();
        w.record(&talk(1.0)).await;
        w.until_state("Error").await;
        w.settle().await;
    }
    assert_eq!((files(), w.store.query("", 10, 0).unwrap().len()), (1, 0));
    w.on_speech(|_| says("Saved."));
    w.engine.recover_last().await.unwrap();
    w.until_state("Done").await;
    w.settle().await;
    assert_eq!((w.engine.last_text().as_str(), files()), ("Saved.", 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recording_cut_off_by_a_shutdown_is_found_by_the_next_run() {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let w = World::at(Ok(config()), dir.clone());
    w.engine.start().await.unwrap();
    w.mic.hears(&talk(3.0));
    w.until("the audio", |w| w.engine.cell().current.as_ref().unwrap().recording.as_ref().unwrap().secs() >= 3.0).await;
    w.engine.shut_down().await;
    w.settle().await;
    let file = std::fs::read_dir(w.store.spool()).unwrap().next().unwrap().unwrap().path();
    let wav = std::fs::read(&file).unwrap();
    assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize, wav.len() - 44, "the header is complete");
    assert!(w.engine.start().await.is_err());
    // What a crash leaves behind: a header without a length, and a slip.
    std::fs::write(w.store.spool().join("5.wav"), [&crate::audio::codec::wav_header(0, 16_000)[..], &crate::audio::codec::pcm_bytes(&talk(2.0))].concat()).unwrap();
    std::fs::write(w.store.spool().join("6.wav"), crate::audio::codec::wav_header(0, 16_000)).unwrap();

    tokio::time::sleep(Duration::from_millis(5)).await;
    let next = World::at(Ok(config()), dir);
    // Someone is quick to ask for it back, before the files were looked at.
    let (unsettled, engine) = (next.engine.unsettled(), next.engine.clone());
    let recovery = tokio::spawn(async move { engine.recover_last().await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    next.engine.adopt_leftovers(unsettled).await;
    recovery.await.unwrap().unwrap();
    next.until_state("Done").await;
    let rows = next.store.query("", 10, 0).unwrap();
    assert_eq!(rows.iter().map(|r| (r.status.as_str(), r.duration_ms.unwrap())).collect::<Vec<_>>(), [("ok", 3000), ("interrupted", 2000)]);
    assert_eq!(next.spooled(), 0);
}

// ── Microphone trouble ───────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn an_unplugged_microphone_does_not_cost_what_was_said() {
    let w = World::new(config());
    w.engine.start().await.unwrap();
    w.mic.hears(&talk(2.0));
    w.mic.breaks();
    w.until_state("Done").await;
    assert_eq!(w.told(), ["Recording", "Transcribing", "text:Hello there.", "Done"]);
    w.settle().await;
    assert!(w.log.notices.lock().unwrap()[0].contains("unplugged"));

    w.forget();
    w.engine.start().await.unwrap();
    w.mic.breaks();
    w.until_state("Error").await;
    assert!(w.told()[2].starts_with("error:Microphone: unplugged"), "{:?}", w.told());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_microphone_that_sends_nothing_is_an_error() {
    let w = World::new(config());
    w.engine.start().await.unwrap();
    w.until_state("Error").await;
    assert!(w.told().iter().any(|e| e.contains("sends no audio")), "{:?}", w.told());
}

#[tokio::test(flavor = "multi_thread")]
async fn trouble_with_opening_is_reported_at_once() {
    let w = World::new(config());
    *w.mic.refuse.lock().unwrap() = Some("device busy".into());
    assert_eq!(w.engine.start().await.unwrap_err(), "Microphone: device busy");
    assert_eq!(w.told(), ["error:Microphone: device busy", "Error"]);
    *w.mic.refuse.lock().unwrap() = None;
    *w.mic.warning.lock().unwrap() = Some("Using the default one.".into());
    w.engine.start().await.unwrap();
    assert_eq!(*w.log.notices.lock().unwrap(), ["Using the default one."]);
}

// ── Providers in trouble ─────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn the_fallback_steps_in_when_the_provider_is_unreachable() {
    let mut cfg = config();
    cfg.transcription.fallback = "deepgram".into();
    let w = World::new(cfg);
    w.on_speech(|r| if r.provider.kind.streams() { says("From Deepgram.") } else { (0, Err(unreachable())) });
    w.record(&talk(1.0)).await;
    w.until_state("Done").await;
    assert_eq!(w.requests().len(), 3, "two quick tries, then the fallback");
    let row = &w.store.query("", 1, 0).unwrap()[0];
    assert_eq!((row.text.as_str(), row.provider.as_deref()), ("From Deepgram.", Some("Deepgram")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_is_explained_and_can_be_retried_with_new_settings() {
    let w = World::new(config());
    w.on_speech(|_| (0, Err(Failure::permanent("401 invalid API key"))));
    w.record(&talk(1.0)).await;
    w.until_state("Error").await;
    assert_eq!(w.told()[2..], ["error:Groq: 401 invalid API key", "Error"]);
    assert_eq!(w.requests().len(), 1, "a bad key won't get better");
    w.settle().await;
    let row = w.store.query("", 1, 0).unwrap().remove(0);
    assert_eq!((row.status.as_str(), row.error.as_deref()), ("failed", Some("Groq: 401 invalid API key")));

    let mut cfg = config();
    cfg.transcription.provider = "deepgram".into();
    cfg.transcription.language = Some("de".into());
    cfg.providers.get_mut("deepgram").unwrap().transcribe_model = "nova-2".into();
    *w.file.0.lock().unwrap() = Ok(cfg);
    w.engine.reload().await.unwrap();
    w.forget();
    w.on_speech(|_| says("Geht doch."));
    assert_eq!(w.engine.retry(row.id).await.unwrap(), "Geht doch.");
    let r = &w.requests()[0];
    assert_eq!((r.provider.transcribe_model.as_str(), r.language.as_deref()), ("nova-2", Some("de")));
    assert_eq!(w.told(), [""; 0], "a retry is not a session");
    assert_eq!(w.store.get(row.id).unwrap().unwrap().status, "ok");
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_recorded_that_could_not_be_transcribed() {
    let mut cfg = config();
    cfg.providers.get_mut("groq").unwrap().api_key.clear();
    let w = World::new(cfg.clone());
    assert_eq!(w.engine.start().await.unwrap_err(), "Transcription: Groq: no API key");
    assert_eq!(w.told(), ["error:Transcription: Groq: no API key", "Error"]);
    cfg.transcription.fallback = "deepgram".into();
    let w = World::new(cfg);
    w.record(&talk(1.0)).await;
    w.until_state("Done").await;
}

// ── Segments ────────────────────────────────────────────────────────────────

/// Three segments' worth of speech with pauses.
fn long_talk() -> Vec<i16> {
    [talk(26.0), hush(1.0), talk(26.0), hush(1.0), talk(3.0)].concat()
}

fn splitting() -> transcriber_core::config::Config {
    let mut cfg = config();
    cfg.transcription.split_secs = 25;
    cfg
}

#[tokio::test(flavor = "multi_thread")]
async fn finished_phrases_are_transcribed_while_recording() {
    let w = World::new(splitting());
    // The first answer takes longest, and must still come first.
    let mut n = 0;
    w.on_speech(move |_| {
        n += 1;
        [(300, Ok("Part one is here now.".into())), (0, Ok("Part two.".into())), (0, Ok("Part three.".into()))][n - 1].clone()
    });
    w.engine.start().await.unwrap();
    w.mic.hears(&long_talk());
    w.until("two requests during recording", |w| w.requests().len() == 2).await;
    assert_eq!(w.engine.state(), State::Recording);
    w.engine.stop(None, "test");
    w.until_state("Done").await;
    assert_eq!(w.told()[2], "text:Part one is here now. Part two. Part three.");
    let asked = w.requests();
    assert_eq!(asked.len(), 3);
    assert!(asked.iter().all(|r| r.clip.secs() < 28.0));
    let row = &w.store.query("", 1, 0).unwrap()[0];
    assert!(row.duration_ms.unwrap() >= 57_000, "the whole recording is kept");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_segment_knows_what_came_before() {
    let mut cfg = splitting();
    cfg.vocabulary.terms = vec!["AccuDose".into()];
    let w = World::new(cfg);
    let mut n = 0;
    w.on_speech(move |r| {
        n += 1;
        match n {
            1 => says("We met at the old harbour."),
            // Reads its prompt aloud, and is asked again without.
            2 => says("met at the old harbour. It was cold."),
            _ => { assert_eq!(r.prompt.as_deref(), Some("AccuDose")); says("It was cold.") }
        }
    });
    w.engine.start().await.unwrap();
    w.mic.hears(&[talk(26.0), hush(1.0)].concat());
    w.until("the first segment", |w| w.requests().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    w.mic.hears(&talk(3.0));
    w.engine.stop(None, "test");
    w.until_state("Done").await;
    assert_eq!(w.told()[2], "text:We met at the old harbour. It was cold.");
    assert_eq!(w.requests()[1].prompt.as_deref(), Some("AccuDose. We met at the old harbour."));
}

#[tokio::test(flavor = "multi_thread")]
async fn one_failed_segment_means_sending_the_whole() {
    let w = World::new(splitting());
    w.on_speech(|r| if r.clip.secs() > 30.0 { says("All of it.") } else { (0, Err(unreachable())) });
    w.record(&long_talk()).await;
    w.until_state("Done").await;
    assert!(w.told().contains(&"text:All of it.".into()));

    // Speech that comes back as nothing counts as failed too.
    w.forget();
    w.on_speech(|r| says(if r.clip.secs() > 30.0 { "All of it." } else { "" }));
    w.record(&long_talk()).await;
    w.until_state("Done").await;
    assert!(w.told().contains(&"text:All of it.".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn unless_asked_to_split_there_is_one_request() {
    let w = World::new(config());
    w.record(&long_talk()).await;
    w.until_state("Done").await;
    assert_eq!(w.requests().len(), 1);
}

// ── Streaming ────────────────────────────────────────────────────────────────

fn streaming() -> transcriber_core::config::Config {
    let mut cfg = config();
    cfg.transcription.provider = "deepgram".into();
    cfg
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_works_with_and_without_typing_along() {
    for typing in [true, false] {
        let mut cfg = streaming();
        cfg.polish.min_words = 0;
        if typing {
            cfg.delivery.mode = DeliveryMode::Type;
        } else {
            cfg.polish.enabled = true;
        }
        let w = World::new(cfg);
        w.engine.start().await.unwrap();
        w.mic.hears(&talk(1.0));
        let (mut audio, events) = w.speech.stream.lock().unwrap().take().unwrap();
        events.send(StreamEvent::Text("One.".into())).unwrap();
        w.engine.stop(None, "test");
        let mut got = 0;
        while let Some(chunk) = audio.recv().await {
            got += chunk.len();
        }
        assert_eq!(got, RATE, "all audio went out before the end was signalled");
        assert_eq!(w.engine.state(), State::Streaming);
        events.send(StreamEvent::Text("One. Two.".into())).unwrap();
        events.send(StreamEvent::Finished).unwrap();
        w.until_state("Done").await;
        let told: Vec<_> = w.told().into_iter().filter(|e| !e.starts_with("chunk:One.") || typing).collect();
        if typing {
            assert!(told.contains(&"chunk:One.".into()) && told.contains(&"chunk:One. Two.".into()));
            assert_eq!(told[told.len() - 2..], ["text:One. Two.", "Done"]);
        } else {
            assert_eq!(told, ["Recording", "Streaming", "PostProcessing", "text:Polished.", "Done"]);
        }
        assert!(w.requests().is_empty());
        let row = &w.store.query("", 1, 0).unwrap()[0];
        assert!(row.audio_path.is_some());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_stream_falls_back_to_the_whole_recording() {
    for during in [true, false] {
        let w = World::new(streaming());
        w.on_speech(|_| says("All of it."));
        w.engine.start().await.unwrap();
        w.mic.hears(&talk(1.0));
        let (_audio, events) = w.speech.stream.lock().unwrap().take().unwrap();
        events.send(StreamEvent::Text("Only this".into())).unwrap();
        if during {
            events.send(StreamEvent::Broken("reset".into())).unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            w.engine.stop(None, "test");
        } else {
            w.engine.stop(None, "test");
            drop(events);
        }
        w.until_state("Done").await;
        let told = w.told();
        assert_eq!(told[told.len() - 3..], ["Transcribing", "text:All of it.", "Done"], "{told:?}");
        assert_eq!(told.contains(&"Streaming".into()), !during);
    }
}

// ── History, settings ────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn delivery_corrections_and_deletion_reach_the_row() {
    let w = World::new(config());
    w.on_speech(|_| says("open accu dose please"));
    w.record(&talk(1.0)).await;
    w.until_state("Done").await;
    let session = w.log.events.lock().unwrap()[0].0;
    let id = w.store.query("", 1, 0).unwrap()[0].id;
    w.engine.report_delivery(session, "pasted", String::new()).await.unwrap();
    w.engine.report_delivery(session + 9, "failed", String::new()).await.unwrap();
    assert!(w.engine.report_delivery(session, "eaten", String::new()).await.is_err());
    assert_eq!(w.engine.correct(id, "Please open AccuDose.".into()).await.unwrap(), ["AccuDose"]);
    assert!(w.engine.correct(id, "  ".into()).await.is_err());
    let row = w.store.get(id).unwrap().unwrap();
    assert_eq!((row.delivery.as_deref(), row.text_original.as_deref()), (Some("pasted"), Some("open accu dose please")));
    assert_eq!(w.engine.last_text(), "Please open AccuDose.");

    // Polishing starts from the transcript, and works while switched off.
    assert_eq!(w.engine.repolish(id).await.unwrap(), "Polished.");
    assert_eq!(w.editor.asked.lock().unwrap()[0].1, "open accu dose please");

    w.engine.delete(id).await.unwrap();
    assert_eq!(w.engine.last_text(), "");
    assert_eq!(std::fs::read_dir(w.store.recordings()).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn vocabulary_is_added_once_and_used_at_once() {
    let w = World::new(config());
    w.engine.add_vocabulary(vec![" AccuDose ".into(), "AccuDose".into(), "".into()]).await.unwrap();
    w.record(&talk(1.0)).await;
    w.until_state("Done").await;
    assert_eq!(w.requests()[0].prompt.as_deref(), Some("AccuDose"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_settings_file_is_reported_and_the_last_good_one_used() {
    let w = World::at(Err("line 3".into()), Arc::new(tempfile::tempdir().unwrap()));
    let e = w.engine.start().await.unwrap_err();
    assert!(e.contains("line 3"), "{e}");
    assert_eq!(w.told()[1], "Error");

    *w.file.0.lock().unwrap() = Ok(config());
    w.engine.reload().await.unwrap();
    *w.file.0.lock().unwrap() = Err("line 4".into());
    assert_eq!(w.engine.reload().await.unwrap_err(), "line 4");
    assert_eq!(w.engine.config_problem().as_deref(), Some("line 4"));
    w.forget();
    w.record(&talk(1.0)).await;
    w.until_state("Done").await;
    assert!(w.log.notices.lock().unwrap()[0].contains("line 4"));
}

#[tokio::test(flavor = "multi_thread")]
async fn racing_a_cancel_with_the_end_leaves_a_consistent_story() {
    let w = World::new(config());
    for i in 0..20u64 {
        w.forget();
        w.on_speech(|_| (2, Ok("Hello there.".into())));
        w.record(&talk(2.5)).await;
        w.until("the request", |w| !w.requests().is_empty()).await;
        tokio::time::sleep(Duration::from_millis(i * 5)).await;
        w.engine.cancel();
        w.settle().await;
        let told = w.told();
        let texts = told.iter().filter(|e| e.starts_with("text:")).count();
        let cancels = told.iter().filter(|e| e.starts_with("cancelled")).count();
        assert_eq!(texts + cancels, 1, "{told:?}");
        assert_eq!(told.last().unwrap(), "Idle");
        let status = w.store.query("", 1, 0).unwrap().remove(0).status;
        assert_eq!(status, if texts == 1 { "ok" } else { "cancelled" });
    }
}
