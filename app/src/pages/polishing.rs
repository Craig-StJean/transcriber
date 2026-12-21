use std::cell::RefCell;
use std::rc::Rc;

use libadwaita as adw;
use adw::prelude::*;
use transcriber_core::config::{Kind, Style, DEFAULT_POLISH_PROMPT};

use super::{group, page, style_dialog};
use crate::saver::AutoSaver;
use crate::{bind, edit, format, ui};

pub fn build(saver: &AutoSaver, toast: &adw::ToastOverlay) -> adw::PreferencesPage {
    let main = group("", "");
    let enable = ui::switch_row(
        "Polish transcripts",
        "A language model fixes misheard words and punctuation before the text is delivered",
    );
    saver.view(bind::switch(saver, &enable, |c| c.polish.enabled, |c, v| c.polish.enabled = v));

    let provider = ui::combo_row("Provider", "");
    saver.view(bind::choice(
        saver,
        &provider,
        |c| edit::role_choices(c, Kind::polishes, &c.polish.provider),
        |c| c.polish.provider.clone(),
        |c, v| c.polish.provider = v.into(),
    ));
    let trouble = ui::warning_row("Set up", "win.go-providers");

    let limits = adw::ExpanderRow::builder().title("Limits").build();
    let timeout = ui::spin_row(
        "Time limit",
        "Seconds to wait before delivering the text unpolished",
        1.0..=120.0,
        1.0,
        0,
    );
    saver.view(bind::spin(
        saver,
        &timeout,
        |c| c.polish.timeout_secs.into(),
        |c, v| c.polish.timeout_secs = v as u32,
    ));
    let min_words = ui::spin_row(
        "Minimum words",
        "Shorter texts are delivered as transcribed",
        0.0..=100.0,
        1.0,
        0,
    );
    saver.view(bind::spin(saver, &min_words, |c| c.polish.min_words.into(), |c, v| c.polish.min_words = v as u32));
    limits.add_row(&timeout);
    limits.add_row(&min_words);

    main.add(&enable);
    main.add(&provider);
    main.add(&trouble);
    main.add(&limits);

    let styles = styles_group(saver, toast);
    let prompt = prompt_group(saver, toast);

    saver.view({
        let (rows, trouble) = ([provider.clone().upcast::<gtk4::Widget>(), limits.clone().upcast()], trouble.clone());
        let provider = provider.clone();
        let limits = limits.clone();
        let groups = [styles.clone(), prompt.clone()];
        move |c| {
            let on = c.polish.enabled;
            rows.iter().for_each(|r| r.set_sensitive(on));
            groups.iter().for_each(|g| g.set_sensitive(on));
            let model = c.polisher().map(|(_, p)| p.polish_model.trim()).filter(|m| !m.is_empty());
            provider.set_subtitle(&model.map(|m| format!("Model: {m}")).unwrap_or_default());
            limits.set_subtitle(&format!(
                "Up to {} s, from {} on",
                c.polish.timeout_secs,
                format::plural(c.polish.min_words as usize, "word", "words"),
            ));
            let problem = c.polisher().filter(|_| on).and_then(|(id, p)| Some((p.label(id), p.problem()?)));
            ui::set_warning(&trouble, problem.map(|(name, e)| format!("{name}: {e}")).as_deref());
        }
    });
    page(&[&main, &styles, &prompt])
}

fn prompt_group(saver: &AutoSaver, toast: &adw::ToastOverlay) -> adw::PreferencesGroup {
    let group = group("Prompt", "Instructions for the model. The vocabulary is added by itself.");
    let (area, buffer) = ui::text_area("Polishing prompt", 160);
    saver.view(bind::buffer(
        saver,
        &buffer,
        |c| c.polish.prompt.clone(),
        |c, v| c.polish.prompt = v.into(),
        |typed, value| typed == value,
    ));
    let reset = ui::icon_button("edit-undo-symbolic", "Reset the prompt to the default");
    reset.connect_clicked({
        let (buffer, toast) = (buffer.clone(), toast.clone());
        move |_| {
            let previous = ui::buffer_text(&buffer);
            buffer.set_text(DEFAULT_POLISH_PROMPT);
            let buffer = buffer.clone();
            ui::undo_toast(&toast, "Prompt reset", move || buffer.set_text(&previous), || {});
        }
    });
    saver.view({
        let reset = reset.clone();
        move |c| reset.set_sensitive(c.polish.prompt != DEFAULT_POLISH_PROMPT)
    });
    group.set_header_suffix(Some(&reset));
    group.add(&area);
    group
}

// ── Styles ───────────────────────────────────────────────────────────────────

fn styles_group(saver: &AutoSaver, toast: &adw::ToastOverlay) -> adw::PreferencesGroup {
    let group = group(
        "Styles by app",
        "Different instructions for some apps, or no polishing at all. The first one that matches applies.",
    );
    let add = ui::icon_button("list-add-symbolic", "Add a style");
    add.connect_clicked({
        let (saver, toast) = (saver.clone(), toast.clone());
        move |b| style_dialog::open(b, &saver, &toast, None)
    });
    group.set_header_suffix(Some(&add));

    let empty = adw::ActionRow::builder().title("No styles").subtitle("All apps get the same treatment").build();
    empty.add_css_class("dim-label");
    group.add(&empty);

    let shown: Rc<RefCell<Vec<Style>>> = Rc::default();
    let rows: Rc<RefCell<Vec<StyleRow>>> = Rc::default();
    saver.view({
        let (saver, toast, group) = (saver.clone(), toast.clone(), group.clone());
        move |c| {
            empty.set_visible(c.polish.styles.is_empty());
            if *shown.borrow() == c.polish.styles {
                return;
            }
            let mut rows = rows.borrow_mut();
            let count = c.polish.styles.len();
            // Rows are filled in again rather than replaced, so the button
            // just pressed to move a style keeps the keyboard focus.
            while rows.len() > count {
                group.remove(&rows.pop().expect("rows were counted").row);
            }
            while rows.len() < count {
                let row = StyleRow::new(&saver, &toast);
                group.add(&row.row);
                rows.push(row);
            }
            for (i, (row, style)) in rows.iter().zip(&c.polish.styles).enumerate() {
                row.show(style, i, count);
            }
            *shown.borrow_mut() = c.polish.styles.clone();
        }
    });
    group
}

struct StyleRow {
    row:   adw::ActionRow,
    up:    gtk4::Button,
    down:  gtk4::Button,
    style: Rc<RefCell<Style>>,
}

impl StyleRow {
    fn new(saver: &AutoSaver, toast: &adw::ToastOverlay) -> Self {
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .title_lines(1)
            .subtitle_lines(1)
            .activatable(true)
            .build();
        let style = Rc::new(RefCell::new(Style::default()));
        let up = ui::icon_button("go-up-symbolic", "Move up");
        let down = ui::icon_button("go-down-symbolic", "Move down");
        for (button, is_up) in [(&up, true), (&down, false)] {
            let (saver, style) = (saver.clone(), style.clone());
            button.connect_clicked(move |_| {
                let style = style.borrow().clone();
                saver.update(move |c| edit::shift_style(&mut c.polish.styles, &style, is_up));
            });
            row.add_suffix(button);
        }
        row.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
        row.connect_activated({
            let (saver, toast, style) = (saver.clone(), toast.clone(), style.clone());
            move |row| style_dialog::open(row, &saver, &toast, Some(style.borrow().clone()))
        });
        Self { row, up, down, style }
    }

    fn show(&self, style: &Style, at: usize, count: usize) {
        let (title, subtitle) = edit::style_summary(style);
        self.row.set_title(&title);
        self.row.set_subtitle(&subtitle);
        self.up.set_visible(count > 1);
        self.down.set_visible(count > 1);
        self.up.set_sensitive(at > 0);
        self.down.set_sensitive(at + 1 < count);
        *self.style.borrow_mut() = style.clone();
    }
}
