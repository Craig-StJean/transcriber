//! The unfolded part of a history row.

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::rc::Rc;

use gtk4::{gdk, gio, glib};
use libadwaita as adw;
use adw::prelude::*;

use super::entry::{Entry, Status};
use super::row::{Row, RowCtx, WeakRow};
use crate::{daemon, ui};

pub struct Detail {
    root:        gtk4::ListBoxRow,
    explanation: gtk4::Label,
    versions:    adw::ToggleGroup,
    text:        gtk4::Label,
    editor:      gtk4::Widget,
    buffer:      gtk4::TextBuffer,
    edit_bar:    gtk4::Box,
    save:        gtk4::Button,
    suggestions: gtk4::Box,
    actions:     adw::WrapBox,
    play:        gtk4::Button,
    correct:     gtk4::Button,
    polish:      gtk4::Button,
    transcribe:  gtk4::Button,
    origin:      gtk4::Label,
    entry:       RefCell<Entry>,
    editing:     Cell<bool>,
    row:         WeakRow,
    ctx:         RowCtx,
}

const FINAL:    &str = "final";
const ORIGINAL: &str = "original";

impl Detail {
    pub fn new(row: &Row, ctx: &RowCtx) -> Rc<Self> {
        let content = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(12)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();

        let explanation = gtk4::Label::builder().wrap(true).xalign(0.0).selectable(true).build();
        explanation.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
        let versions = adw::ToggleGroup::builder().halign(gtk4::Align::Start).build();
        versions.add(adw::Toggle::builder().name(FINAL).label("Final").build());
        versions.add(adw::Toggle::builder().name(ORIGINAL).label("Original").tooltip("Before polishing").build());
        let text = gtk4::Label::builder().wrap(true).xalign(0.0).selectable(true).build();
        text.set_wrap_mode(gtk4::pango::WrapMode::WordChar);

        let (editor, buffer) = ui::text_area("Corrected text", 80);
        let cancel = gtk4::Button::builder().label("Cancel").build();
        let save = gtk4::Button::builder().label("Save").css_classes(["suggested-action"]).build();
        let edit_bar = gtk4::Box::builder().spacing(6).halign(gtk4::Align::End).build();
        edit_bar.append(&cancel);
        edit_bar.append(&save);

        let suggestions = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        suggestions.set_visible(false);

        let actions = adw::WrapBox::builder().child_spacing(6).line_spacing(6).build();
        let play = ui::labelled_button("media-playback-start-symbolic", "Play");
        let correct = ui::labelled_button("document-edit-symbolic", "Correct");
        let polish = ui::labelled_button("tools-check-spelling-symbolic", "Polish again");
        let transcribe = ui::labelled_button("view-refresh-symbolic", "Transcribe again");
        let delete = ui::labelled_button("user-trash-symbolic", "Delete");
        for b in [&play, &correct, &polish, &transcribe, &delete] {
            actions.append(b);
        }

        let origin = gtk4::Label::builder().wrap(true).xalign(0.0).build();
        origin.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
        origin.add_css_class("caption");
        origin.add_css_class("dim-label");

        content.append(&explanation);
        content.append(&versions);
        content.append(&text);
        content.append(&editor);
        content.append(&edit_bar);
        content.append(&suggestions);
        content.append(&actions);
        content.append(&origin);
        // Not a stop for the keyboard itself, only the buttons in it.
        let root = gtk4::ListBoxRow::builder().activatable(false).focusable(false).child(&content).build();

        let this = Rc::new(Self {
            root,
            explanation,
            versions,
            text,
            editor,
            buffer,
            edit_bar,
            save,
            suggestions,
            actions,
            play,
            correct,
            polish,
            transcribe,
            origin,
            entry:   RefCell::default(),
            editing: Cell::new(false),
            row:     row.downgrade(),
            ctx:     ctx.clone(),
        });

        this.versions.connect_active_name_notify(this.with(|d| d.show_text()));
        this.correct.connect_clicked(this.with(|d| d.start_editing()));
        cancel.connect_clicked(this.with(|d| d.stop_editing()));
        this.save.connect_clicked(this.with(|d| d.save_correction()));
        delete.connect_clicked(this.with(|d| (d.ctx.on_delete)(d.entry.borrow().id)));
        this.polish.connect_clicked(with_row(row, |r| r.polish_again()));
        this.transcribe.connect_clicked(with_row(row, |r| r.transcribe_again()));
        connect_playback(&this);
        this.connect_editor_keys();
        this.set_busy(row.is_busy());
        this
    }

    /// A signal handler that does `f`, without keeping `self` alive.
    fn with<W>(self: &Rc<Self>, f: impl Fn(&Rc<Self>) + 'static) -> impl Fn(&W) + 'static {
        let weak = Rc::downgrade(self);
        move |_| {
            if let Some(d) = weak.upgrade() {
                f(&d);
            }
        }
    }

    pub fn widget(&self) -> &gtk4::ListBoxRow {
        &self.root
    }

    /// Show `entry`. A correction being typed is left alone.
    pub fn show(&self, entry: &Entry) {
        *self.entry.borrow_mut() = entry.clone();
        let explanation = entry.explanation();
        self.explanation.set_visible(explanation.is_some());
        self.explanation.set_label(&explanation.unwrap_or_default());
        self.explanation.set_css_classes(if entry.status == Status::Failed { &["error"] } else { &[] });
        self.origin.set_label(&entry.origin(&ui::exact_time(entry.timestamp)));

        let has_text = !entry.text.trim().is_empty();
        // Whether there is a recording is a glance at the disk, not a read.
        let has_audio = entry.audio_path.as_deref().is_some_and(|p| std::path::Path::new(p).exists());
        self.play.set_visible(has_audio);
        self.transcribe.set_visible(has_audio && entry.status == Status::Ok);
        self.correct.set_visible(has_text);
        self.polish.set_visible(has_text);
        if entry.original().is_none() {
            self.versions.set_active_name(Some(FINAL));
        }
        self.show_text();
    }

    /// The version on display, for copying.
    pub fn shown_text(&self) -> String {
        let e = self.entry.borrow();
        match self.versions.active_name().as_deref() {
            Some(ORIGINAL) => e.original().unwrap_or(&e.text).to_string(),
            _              => e.text.clone(),
        }
    }

    fn show_text(&self) {
        let editing = self.editing.get();
        let text = self.shown_text();
        self.text.set_visible(!editing && !text.trim().is_empty());
        self.text.set_label(&text);
        self.versions.set_visible(!editing && self.entry.borrow().original().is_some());
        self.editor.set_visible(editing);
        self.edit_bar.set_visible(editing);
        self.actions.set_visible(!editing);
    }

    pub fn set_busy(&self, busy: bool) {
        for b in [&self.correct, &self.polish, &self.transcribe] {
            b.set_sensitive(!busy);
        }
    }

    // ── Correcting ───────────────────────────────────────────────────────────

    fn start_editing(&self) {
        self.versions.set_active_name(Some(FINAL));
        self.buffer.set_text(&self.entry.borrow().text);
        self.editing.set(true);
        self.suggestions.set_visible(false);
        self.show_text();
        self.editor.child_focus(gtk4::DirectionType::TabForward);
    }

    fn stop_editing(&self) {
        self.editing.set(false);
        self.show_text();
        self.correct.grab_focus();
    }

    /// Ctrl+Enter saves and Esc gives up, as in most places where text is
    /// edited in passing.
    fn connect_editor_keys(self: &Rc<Self>) {
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, mods| {
            let Some(d) = weak.upgrade() else { return glib::Propagation::Proceed };
            match key {
                gdk::Key::Escape => d.stop_editing(),
                gdk::Key::Return | gdk::Key::KP_Enter if mods.contains(gdk::ModifierType::CONTROL_MASK) => {
                    d.save_correction()
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.editor.add_controller(keys);
    }

    fn save_correction(self: &Rc<Self>) {
        let text = ui::buffer_text(&self.buffer).trim().to_string();
        let id = self.entry.borrow().id;
        if text.is_empty() {
            ui::toast(&self.ctx.toast, "The text is empty. Delete the entry instead.");
            return;
        }
        if text == self.entry.borrow().text.trim() {
            self.stop_editing();
            return;
        }
        if !self.save.is_sensitive() {
            return;
        }
        self.save.set_sensitive(false);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let sent = text.clone();
            let result = daemon::call(daemon::SHORT, move |d| async move { d.correct_entry(id, &sent).await }).await;
            this.save.set_sensitive(true);
            match result {
                Ok(words) => {
                    // Shown at once; the refresh brings the daemon's version.
                    this.stop_editing();
                    if let Some(row) = this.row.upgrade() {
                        row.set_entry(Entry { text, ..row.entry() });
                    }
                    this.suggest(words);
                    (this.ctx.refresh)();
                }
                // Still in the editor, so nothing typed is lost.
                Err(e) => ui::toast(&this.ctx.toast, &format!("Couldn't save the correction: {e}")),
            }
        });
    }

    /// Offer words from a correction for the vocabulary.
    fn suggest(&self, words: Vec<String>) {
        while let Some(child) = self.suggestions.first_child() {
            self.suggestions.remove(&child);
        }
        self.suggestions.set_visible(!words.is_empty());
        if words.is_empty() {
            return;
        }
        let label = gtk4::Label::builder().label("Add to vocabulary, to get it right next time?").wrap(true).xalign(0.0).build();
        self.suggestions.append(&label);
        let list = adw::WrapBox::builder().child_spacing(6).line_spacing(6).build();
        self.suggestions.append(&list);
        for word in words {
            let button = ui::labelled_button("list-add-symbolic", &word);
            button.set_tooltip_text(Some(&format!("Add “{word}” to the vocabulary")));
            list.append(&button);
            let ctx = self.ctx.clone();
            button.connect_clicked(move |b| {
                b.set_sensitive(false);
                // So that the daemon's edit of the file isn't raced by ours.
                ctx.saver.save();
                let (b, word, ctx) = (b.clone(), word.clone(), ctx.clone());
                glib::spawn_future_local(async move {
                    let sent = word.clone();
                    let result = daemon::call(daemon::SHORT, move |d| async move { d.add_vocabulary(&[&sent]).await }).await;
                    match result {
                        Ok(()) => {
                            if let Some(c) = b.child().and_downcast::<adw::ButtonContent>() {
                                c.set_icon_name("object-select-symbolic");
                            }
                            let off = !ctx.saver.config().vocabulary.enabled;
                            let note = if off { ". The vocabulary is switched off." } else { " to the vocabulary" };
                            ui::toast(&ctx.toast, &format!("Added “{word}”{note}"));
                        }
                        Err(e) => {
                            b.set_sensitive(true);
                            ui::toast(&ctx.toast, &format!("Couldn't add “{word}”: {e}"));
                        }
                    }
                });
            });
        }
    }
}

fn with_row(row: &Row, f: impl Fn(&Row) + 'static) -> impl Fn(&gtk4::Button) + 'static {
    let weak = row.downgrade();
    move |_| {
        if let Some(r) = weak.upgrade() {
            f(&r);
        }
    }
}

// ── Playing the recording ────────────────────────────────────────────────────

/// Players that take a FLAC or WAV file, from PipeWire and PulseAudio. Not
/// GTK's own media support: without the right GStreamer plugins installed
/// that ends the whole program instead of reporting an error.
const PLAYERS: [&str; 2] = ["pw-play", "paplay"];

fn start_player(path: &str) -> Option<gio::Subprocess> {
    PLAYERS.iter().find_map(|player| {
        gio::Subprocess::newv(
            &[OsStr::new(player), OsStr::new(path)],
            gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_SILENCE,
        )
        .ok()
    })
}

fn connect_playback(detail: &Rc<Detail>) {
    let button = &detail.play;
    let playing: Rc<RefCell<Option<gio::Subprocess>>> = Rc::default();
    let content = button.child().and_downcast::<adw::ButtonContent>().expect("made by labelled_button");
    let show = move |on: bool| {
        content.set_icon_name(if on { "media-playback-stop-symbolic" } else { "media-playback-start-symbolic" });
        content.set_label(if on { "Stop" } else { "Play" });
    };
    // Whether there was something to stop.
    let stop = {
        let (playing, show) = (playing.clone(), show.clone());
        move || {
            let player = playing.borrow_mut().take();
            if let Some(p) = &player {
                p.force_exit();
                show(false);
            }
            player.is_some()
        }
    };
    let weak = Rc::downgrade(detail);
    button.connect_clicked({
        let stop = stop.clone();
        move |_| {
            if stop() {
                return;
            }
            let Some(d) = weak.upgrade() else { return };
            let Some(path) = d.entry.borrow().audio_path.clone() else { return };
            let Some(player) = start_player(&path) else {
                ui::toast(&d.ctx.toast, &format!("Playing needs {} or {}. Install one of them.", PLAYERS[0], PLAYERS[1]));
                return;
            };
            *playing.borrow_mut() = Some(player.clone());
            show(true);
            let (playing, show, toast) = (playing.clone(), show.clone(), d.ctx.toast.clone());
            glib::spawn_future_local(async move {
                let _ = player.wait_future().await;
                // Stopped by the button, which may have started another.
                if playing.borrow().as_ref() != Some(&player) {
                    return;
                }
                playing.borrow_mut().take();
                show(false);
                if !player.is_successful() {
                    ui::toast(&toast, "Couldn't play the recording");
                }
            });
        }
    });
    // Folded, deleted or on another page: don't play on from a button that
    // can't be seen.
    button.connect_unmap(move |_| {
        stop();
    });
}
