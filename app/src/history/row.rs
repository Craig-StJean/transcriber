use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::glib;
use libadwaita as adw;
use adw::prelude::*;

use super::detail::Detail;
use super::entry::{Entry, Status};
use crate::saver::AutoSaver;
use crate::{daemon, ui};

/// What a row needs from its page.
#[derive(Clone)]
pub struct RowCtx {
    pub toast:     adw::ToastOverlay,
    pub saver:     AutoSaver,
    pub on_delete: Rc<dyn Fn(i64)>,
    /// Fetch the list again.
    pub refresh:   Rc<dyn Fn()>,
}

/// One history entry: a line to scan, which unfolds to the whole text and
/// everything that can be done with it.
#[derive(Clone)]
pub struct Row(Rc<Inner>);

struct Inner {
    row:     adw::ExpanderRow,
    icon:    gtk4::Image,
    copy:    gtk4::Button,
    retry:   gtk4::Button,
    spinner: adw::Spinner,
    entry:   RefCell<Entry>,
    /// Built when first unfolded: most rows never are.
    detail:  RefCell<Option<Rc<Detail>>>,
    busy:    Cell<bool>,
    ctx:     RowCtx,
}

impl Row {
    pub fn new(entry: Entry, ctx: &RowCtx) -> Self {
        let row = adw::ExpanderRow::builder().use_markup(false).title_lines(2).subtitle_lines(2).build();
        let icon = gtk4::Image::new();
        row.add_prefix(&icon);
        let spinner = adw::Spinner::builder().visible(false).valign(gtk4::Align::Center).build();
        let retry = gtk4::Button::builder().label("Retry").valign(gtk4::Align::Center).build();
        let copy = ui::icon_button("edit-copy-symbolic", "Copy");
        // An expander row puts the last one added first.
        row.add_suffix(&copy);
        row.add_suffix(&retry);
        row.add_suffix(&spinner);

        let this = Self(Rc::new(Inner {
            row,
            icon,
            copy,
            retry,
            spinner,
            entry:  RefCell::new(entry),
            detail: RefCell::default(),
            busy:   Cell::new(false),
            ctx:    ctx.clone(),
        }));
        let i = &this.0;
        i.copy.connect_clicked({
            let weak = Rc::downgrade(i);
            move |_| {
                let Some(i) = weak.upgrade() else { return };
                // The version being looked at, if the row is unfolded.
                let shown = i.detail.borrow().as_ref().map(|d| d.shown_text());
                let text = shown.unwrap_or_else(|| i.entry.borrow().text.clone());
                ui::copy_to_clipboard(&i.ctx.toast, &text);
            }
        });
        i.retry.connect_clicked({
            let weak = Rc::downgrade(i);
            move |_| {
                if let Some(i) = weak.upgrade() {
                    Row(i).transcribe_again();
                }
            }
        });
        i.row.connect_expanded_notify({
            let weak = Rc::downgrade(i);
            move |row| {
                let Some(i) = weak.upgrade() else { return };
                if row.is_expanded() && i.detail.borrow().is_none() {
                    let detail = Detail::new(&Row(i.clone()), &i.ctx);
                    detail.show(&i.entry.borrow());
                    row.add_row(detail.widget());
                    *i.detail.borrow_mut() = Some(detail);
                }
            }
        });
        this.show();
        this
    }

    pub fn widget(&self) -> &adw::ExpanderRow {
        &self.0.row
    }

    pub fn id(&self) -> i64 {
        self.0.entry.borrow().id
    }

    pub fn entry(&self) -> Entry {
        self.0.entry.borrow().clone()
    }

    pub fn downgrade(&self) -> WeakRow {
        WeakRow(Rc::downgrade(&self.0))
    }

    /// Show a newer version of the same entry. The row stays unfolded, and
    /// keeps a correction being typed.
    pub fn set_entry(&self, entry: Entry) {
        if *self.0.entry.borrow() == entry {
            return;
        }
        *self.0.entry.borrow_mut() = entry;
        self.show();
        if let Some(d) = &*self.0.detail.borrow() {
            d.show(&self.0.entry.borrow());
        }
    }

    fn show(&self) {
        let i = &self.0;
        let e = i.entry.borrow();
        i.row.set_title(&e.title());
        self.refresh_age();
        let (icon, class, what) = match e.status {
            Status::Ok          => ("", "", ""),
            Status::Failed      => ("dialog-error-symbolic", "error", "Failed"),
            Status::Cancelled   => ("process-stop-symbolic", "dim-label", "Cancelled"),
            Status::Interrupted => ("dialog-warning-symbolic", "warning", "Interrupted"),
        };
        i.icon.set_visible(e.status != Status::Ok);
        i.icon.set_icon_name(Some(icon));
        i.icon.set_css_classes(&[class]);
        i.icon.set_tooltip_text(Some(what));
        i.copy.set_visible(!e.text.trim().is_empty());
        i.retry.set_visible(e.status != Status::Ok && e.audio_path.is_some() && !i.busy.get());
    }

    pub fn refresh_age(&self) {
        self.0.row.set_subtitle(&self.0.entry.borrow().subtitle(ui::now()));
    }

    pub fn transcribe_again(&self) {
        let id = self.id();
        let this = self.clone();
        self.work("Couldn't transcribe", async move {
            let text = daemon::call(daemon::RETRY, move |d| async move { d.retry_transcription(id, "").await }).await?;
            // The daemon doesn't deliver these, so the text would otherwise
            // seem to have gone nowhere.
            let toast = this.0.ctx.toast.clone();
            ui::action_toast(&toast.clone(), "Transcribed", "Copy", move || ui::copy_to_clipboard(&toast, &text));
            Ok(())
        });
    }

    pub fn polish_again(&self) {
        let id = self.id();
        self.work("Couldn't polish", async move {
            daemon::call(daemon::POLISH, move |d| async move { d.repolish_entry(id).await }).await.map(drop)
        });
    }

    /// Run something slow, showing a spinner and allowing nothing else.
    fn work(&self, failure: &'static str, job: impl std::future::Future<Output = Result<(), daemon::CallError>> + 'static) {
        if self.0.busy.replace(true) {
            return;
        }
        self.show_busy();
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = job.await;
            this.0.busy.set(false);
            this.show_busy();
            if let Err(e) = result {
                ui::toast(&this.0.ctx.toast, &format!("{failure}: {e}"));
            }
            (this.0.ctx.refresh)();
        });
    }

    fn show_busy(&self) {
        let busy = self.0.busy.get();
        self.0.spinner.set_visible(busy);
        if let Some(d) = &*self.0.detail.borrow() {
            d.set_busy(busy);
        }
        self.show();
    }

    pub fn is_busy(&self) -> bool {
        self.0.busy.get()
    }
}

pub struct WeakRow(std::rc::Weak<Inner>);

impl WeakRow {
    pub fn upgrade(&self) -> Option<Row> {
        self.0.upgrade().map(Row)
    }
}
