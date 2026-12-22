use libadwaita as adw;
use adw::prelude::*;
use transcriber_core::config::Kind;

use super::{group, page};
use crate::saver::AutoSaver;
use crate::{bind, edit, format, languages, ui};

pub fn build(saver: &AutoSaver) -> adw::PreferencesPage {
    let service = group("Speech to text", "");

    let provider = ui::combo_row("Provider", "");
    saver.view(bind::choice(
        saver,
        &provider,
        |c| edit::role_choices(c, Kind::transcribes, &c.transcription.provider),
        |c| c.transcription.provider.clone(),
        |c, v| c.transcription.provider = v.into(),
    ));
    let fallback = ui::combo_row("Fallback", "Used when the provider can't be reached");
    saver.view(bind::choice(
        saver,
        &fallback,
        |c| {
            let mut all = edit::role_choices(c, Kind::transcribes, &c.transcription.fallback);
            // Falling back to the same provider does nothing.
            all.retain(|(id, _)| *id != c.transcription.provider || *id == c.transcription.fallback);
            all.insert(0, (String::new(), "None".into()));
            all
        },
        |c| c.transcription.fallback.clone(),
        |c, v| c.transcription.fallback = v.into(),
    ));

    let trouble = ui::warning_row("Set up", "win.go-providers");
    saver.view({
        let (provider, trouble) = (provider.clone(), trouble.clone());
        move |c| {
            let model = c.transcriber().map(|(_, p)| p.transcribe_model.trim()).filter(|m| !m.is_empty());
            provider.set_subtitle(&model.map(|m| format!("Model: {m}")).unwrap_or_default());
            let ids = [&c.transcription.provider, &c.transcription.fallback];
            let problem = ids.into_iter().find_map(|id| {
                let p = c.providers.get(id)?;
                Some(format!("{}: {}", p.label(id), p.problem()?))
            });
            ui::set_warning(&trouble, problem.map(|p| format::sentence(&p)).as_deref());
        }
    });

    let language = ui::combo_row("Language", "Choosing one is faster and more accurate than detecting it");
    language.set_expression(Some(gtk4::PropertyExpression::new(
        gtk4::StringObject::static_type(),
        None::<gtk4::Expression>,
        "string",
    )));
    language.set_enable_search(true);
    language.set_search_match_mode(gtk4::StringFilterMatchMode::Substring);
    saver.view(bind::choice(
        saver,
        &language,
        |c| languages::choices(c.transcription.language.as_deref()),
        |c| c.transcription.language.clone().unwrap_or_default(),
        |c, v| c.transcription.language = (!v.is_empty()).then(|| v.to_string()),
    ));

    let live = ui::switch_row(
        "Transcribe while recording",
        "Audio is sent as you speak, so there is less to wait for at the end",
    );
    saver.view(bind::switch(saver, &live, |c| c.transcription.live, |c, v| c.transcription.live = v));
    let split = ui::spin_row(
        "Split long recordings",
        "Transcribe pieces of at least this many seconds as you speak. Less to wait for, but each piece uses up a request. 0 is off.",
        0.0..=600.0,
        5.0,
        0,
    );
    saver.view(bind::spin(saver, &split, |c| c.transcription.split_secs.into(), |c, v| c.transcription.split_secs = v as u32));
    // Each provider has use for only one of the two.
    saver.view({
        let (live, split) = (live.clone(), split.clone());
        move |c| {
            let streams = c.transcriber().is_some_and(|(_, p)| p.kind.streams());
            live.set_visible(streams);
            split.set_visible(!streams);
        }
    });

    service.add(&provider);
    service.add(&trouble);
    service.add(&fallback);
    let speech = group("Speech", "");
    speech.add(&language);
    speech.add(&live);
    speech.add(&split);
    page(&[&service, &speech])
}
