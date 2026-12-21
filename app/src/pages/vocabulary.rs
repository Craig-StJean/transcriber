use libadwaita as adw;
use adw::prelude::*;
use transcriber_core::vocabulary::TOKEN_LIMIT;

use super::{group, page};
use crate::saver::AutoSaver;
use crate::{bind, edit, format, ui};

pub fn build(saver: &AutoSaver) -> adw::PreferencesPage {
    let main = group("", "");
    let enable = ui::switch_row("Use the vocabulary", "Names and jargon to spell exactly as written here");
    saver.view(bind::switch(saver, &enable, |c| c.vocabulary.enabled, |c, v| c.vocabulary.enabled = v));
    main.add(&enable);

    let terms = group("Terms", "One per line, the most important first");
    let (area, buffer) = ui::text_area("Vocabulary terms, one per line", 220);
    saver.view(bind::buffer(
        saver,
        &buffer,
        |c| c.vocabulary.terms.join("\n"),
        |c, v| c.vocabulary.terms = edit::split_terms(v),
        |typed, value| edit::split_terms(typed) == edit::split_terms(value),
    ));
    terms.add(&area);

    let space = group("Space", "");
    let bar = gtk4::LevelBar::builder().min_value(0.0).max_value(TOKEN_LIMIT as f64).hexpand(true).build();
    // The colours would say "nearly full" is good and "nearly empty" is bad.
    for name in [gtk4::LEVEL_BAR_OFFSET_LOW, gtk4::LEVEL_BAR_OFFSET_HIGH, gtk4::LEVEL_BAR_OFFSET_FULL] {
        bar.remove_offset_value(Some(name));
    }
    bar.update_property(&[gtk4::accessible::Property::Label("Space used in the transcription hint")]);
    let hint = adw::ActionRow::builder().title("Transcription hint").use_markup(false).build();
    let polish = adw::ActionRow::builder()
        .title("Polishing")
        .subtitle("Always gets every term")
        .build();
    bar.set_valign(gtk4::Align::Center);
    bar.set_width_request(110);
    bar.set_hexpand(false);
    hint.add_suffix(&bar);
    space.add(&hint);
    space.add(&polish);

    saver.view({
        let groups = [terms.clone(), space.clone()];
        move |c| {
            groups.iter().for_each(|g| g.set_sensitive(c.vocabulary.enabled));
            let b = edit::budget(&c.vocabulary.terms);
            bar.set_value(b.tokens.min(TOKEN_LIMIT) as f64);
            let used = format!(
                "{}, about {} of {TOKEN_LIMIT} tokens. Whisper reads no more than that.",
                format::plural(b.terms, "term", "terms"),
                b.tokens,
            );
            match &b.first_beyond {
                None => {
                    hint.set_subtitle(&used);
                    hint.remove_css_class("warning");
                }
                Some(term) => {
                    hint.set_subtitle(&format!(
                        "Full: only the first {} fit. “{term}” and what follows are left out.",
                        format::plural(b.fitting, "term", "terms"),
                    ));
                    hint.add_css_class("warning");
                }
            }
        }
    });
    page(&[&main, &terms, &space])
}
