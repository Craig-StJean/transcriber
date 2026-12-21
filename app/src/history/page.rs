use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::time::Duration;

use gtk4::{gio, glib};
use libadwaita as adw;
use adw::prelude::*;

use super::entry::{self, Entry};
use super::row::{Row, RowCtx};
use crate::daemon::{self, CallError};
use crate::saver::AutoSaver;
use crate::ui;

const PAGE:   u32 = 50;
/// Around the list.
const MARGIN: i32 = 18;

#[derive(Clone)]
pub struct HistoryPage {
    inner: Rc<Inner>,
}

struct Inner {
    widget:      gtk4::Box,
    search_bar:  gtk4::SearchBar,
    search:      gtk4::SearchEntry,
    stack:       gtk4::Stack,
    empty:       adw::StatusPage,
    turn_on:     gtk4::Button,
    absent:      adw::StatusPage,
    scrolled:    gtk4::ScrolledWindow,
    list:        gtk4::ListBox,
    /// In the order of the list, newest first.
    rows:        RefCell<Vec<Row>>,
    older:       gtk4::Button,
    clear:       gio::SimpleAction,
    /// Deleted here, but the daemon is told only when the undo toast has gone.
    /// Hidden rather than removed, so that Undo is instant.
    pending:     RefCell<HashSet<i64>>,
    /// Search text; empty for everything.
    query:       RefCell<String>,
    /// The query the rows on show belong to.
    shown_query: RefCell<String>,
    /// Counts loads, so that a slow reply can't replace a newer one.
    load:        Cell<u32>,
    reload_due:  Cell<bool>,
    /// There are entries older than the last row.
    more:        Cell<bool>,
    fetching:    Cell<bool>,
    has_history: Cell<bool>,
    hotkey:      Option<String>,
    ctx:         RowCtx,
}

/// The newest entries matching `query` before `before`, at least `want` if
/// there are that many, and whether there are more.
async fn fetch(query: &str, want: usize, mut before: i64) -> Result<(Vec<Entry>, bool), CallError> {
    let mut out: Vec<Entry> = Vec::new();
    loop {
        let q = query.to_string();
        let json = daemon::call(daemon::SHORT, move |d| async move { d.query_history(&q, PAGE, before).await }).await?;
        let page = entry::parse(&json).map_err(CallError::Failed)?;
        let full = page.len() >= PAGE as usize;
        let Some(last) = page.last().map(|e| e.id) else { return Ok((out, false)) };
        out.extend(page);
        if !full || out.len() >= want {
            return Ok((out, full));
        }
        before = last;
    }
}

impl HistoryPage {
    pub fn new(toast: &adw::ToastOverlay, saver: &AutoSaver, hotkey: Option<String>) -> Self {
        let inner = Rc::new_cyclic(|weak: &Weak<Inner>| {
            let on_page = |f: fn(&HistoryPage, i64)| {
                let weak = weak.clone();
                move |id| {
                    if let Some(inner) = weak.upgrade() {
                        f(&HistoryPage { inner }, id);
                    }
                }
            };
            let refresh = on_page(|p, _| p.reload_soon());
            let ctx = RowCtx {
                toast:     toast.clone(),
                saver:     saver.clone(),
                on_delete: Rc::new(on_page(HistoryPage::delete)),
                refresh:   Rc::new(move || refresh(0)),
            };
            build(hotkey, ctx)
        });
        let page = Self { inner };
        page.wire();
        page.reload();
        page
    }

    pub fn widget(&self) -> &gtk4::Box {
        &self.inner.widget
    }

    /// Search toggle and menu, for the header bar.
    pub fn header_widgets(&self) -> gtk4::Box {
        let toggle = gtk4::ToggleButton::builder().icon_name("edit-find-symbolic").tooltip_text("Search").build();
        toggle.update_property(&[gtk4::accessible::Property::Label("Search")]);
        toggle.bind_property("active", &self.inner.search_bar, "search-mode-enabled").bidirectional().sync_create().build();
        let menu = gio::Menu::new();
        menu.append(Some("History settings"), Some("win.go-recording"));
        let danger = gio::Menu::new();
        danger.append(Some("Clear history…"), Some("win.clear-history"));
        menu.append_section(None, &danger);
        let button = gtk4::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .menu_model(&menu)
            .tooltip_text("History menu")
            .build();
        button.update_property(&[gtk4::accessible::Property::Label("History menu")]);
        let both = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        both.append(&toggle);
        both.append(&button);
        both
    }

    /// The window action behind "Clear history…".
    pub fn clear_action(&self) -> &gio::SimpleAction {
        &self.inner.clear
    }

    pub fn start_search(&self) {
        self.inner.search_bar.set_search_mode(true);
        self.inner.search.grab_focus();
    }

    fn weak<A>(&self, f: impl Fn(&HistoryPage) + 'static) -> impl Fn(&A) + 'static {
        let weak = Rc::downgrade(&self.inner);
        move |_| {
            if let Some(inner) = weak.upgrade() {
                f(&HistoryPage { inner });
            }
        }
    }

    fn wire(&self) {
        let i = &self.inner;
        i.search_bar.connect_search_mode_enabled_notify({
            let entry = i.search.clone();
            move |bar| {
                if !bar.is_search_mode() {
                    entry.set_text("");
                }
            }
        });
        // Waits for a pause in typing by itself, except when cleared.
        i.search.connect_search_changed(self.weak(|p| {
            let query = p.inner.search.text().trim().to_string();
            if *p.inner.query.borrow() != query {
                *p.inner.query.borrow_mut() = query;
                p.reload();
            }
        }));
        i.older.connect_clicked(self.weak(|p| p.load_older()));
        i.scrolled.connect_edge_reached({
            let older = self.weak(|p| p.load_older());
            move |_, edge| {
                if edge == gtk4::PositionType::Bottom {
                    older(&());
                }
            }
        });
        i.clear.connect_activate({
            let clear = self.weak(|p| p.confirm_clear());
            move |_, _| clear(&())
        });
        i.turn_on.connect_clicked({
            let saver = i.ctx.saver.clone();
            move |_| saver.update(|c| c.history.enabled = true)
        });
        // The empty page says whether history is on.
        i.ctx.saver.view({
            let weak = Rc::downgrade(i);
            move |_| {
                if let Some(inner) = weak.upgrade() {
                    HistoryPage { inner }.update_empty();
                }
            }
        });
        // Keep "5 min ago" honest.
        glib::timeout_add_seconds_local(30, {
            let weak = Rc::downgrade(i);
            move || {
                let Some(inner) = weak.upgrade() else { return glib::ControlFlow::Break };
                inner.rows.borrow().iter().for_each(Row::refresh_age);
                glib::ControlFlow::Continue
            }
        });
    }

    // ── Loading ──────────────────────────────────────────────────────────────

    /// `reload`, once for a burst of changes.
    pub fn reload_soon(&self) {
        if self.inner.reload_due.replace(true) {
            return;
        }
        let reload = self.weak(|p| {
            p.inner.reload_due.set(false);
            p.reload();
        });
        glib::timeout_add_local_once(Duration::from_millis(100), move || reload(&()));
    }

    /// Fetch as many entries as are on show, or the first page of a new
    /// search.
    pub fn reload(&self) {
        let i = &self.inner;
        let load = i.load.get().wrapping_add(1);
        i.load.set(load);
        let query = i.query.borrow().clone();
        let want = if query == *i.shown_query.borrow() { i.rows.borrow().len() } else { 0 };
        let weak = Rc::downgrade(i);
        glib::spawn_future_local(async move {
            let result = fetch(&query, want, 0).await;
            let Some(inner) = weak.upgrade().filter(|i| i.load.get() == load) else { return };
            let page = HistoryPage { inner };
            match result {
                Ok((entries, more)) => {
                    let same_list = *page.inner.shown_query.borrow() == query;
                    *page.inner.shown_query.borrow_mut() = query;
                    page.inner.more.set(more);
                    page.apply(entries, same_list);
                }
                Err(e) => page.show_unavailable(&e),
            }
        });
    }

    fn load_older(&self) {
        let i = &self.inner;
        let Some(before) = i.rows.borrow().last().map(Row::id) else { return };
        if !i.more.get() || i.fetching.replace(true) {
            return;
        }
        i.older.set_sensitive(false);
        let load = i.load.get();
        let query = i.shown_query.borrow().clone();
        let weak = Rc::downgrade(i);
        glib::spawn_future_local(async move {
            let result = fetch(&query, 1, before).await;
            let Some(inner) = weak.upgrade() else { return };
            inner.fetching.set(false);
            inner.older.set_sensitive(true);
            // The list was reloaded meanwhile; scrolling on asks again.
            if inner.load.get() != load {
                return;
            }
            match result {
                Ok((entries, more)) => {
                    inner.more.set(more);
                    for e in entries {
                        let row = Row::new(e, &inner.ctx);
                        inner.list.append(row.widget());
                        inner.rows.borrow_mut().push(row);
                    }
                    HistoryPage { inner }.update_visibility();
                }
                Err(e) => ui::toast(&inner.ctx.toast, &format!("Couldn't load older entries: {e}")),
            }
        });
    }

    /// Bring the list in line with `entries`, keeping the rows that stay: one
    /// may be unfolded, playing, or have a correction half typed.
    fn apply(&self, entries: Vec<Entry>, keep_place: bool) {
        let i = &self.inner;
        let anchor = keep_place.then(|| self.anchor()).flatten();

        // Correcting the very word that was searched for takes the entry out
        // of the results. It stays while it is unfolded.
        let searching = keep_place && !i.shown_query.borrow().is_empty();
        let ids: HashSet<i64> = entries.iter().map(|e| e.id).collect();
        let mut old: HashMap<i64, Row> = HashMap::new();
        let mut entries = entries;
        for row in i.rows.borrow_mut().drain(..) {
            if !ids.contains(&row.id()) && searching && row.widget().is_expanded() {
                let at = entries.partition_point(|e| e.id > row.id());
                entries.insert(at, row.entry());
                old.insert(row.id(), row);
            } else if ids.contains(&row.id()) {
                old.insert(row.id(), row);
            } else {
                i.list.remove(row.widget());
            }
        }
        // Ids are never reused and both lists are newest first, so the rows
        // that stay are in the right order already.
        let mut rows = Vec::with_capacity(entries.len());
        for (at, e) in entries.into_iter().enumerate() {
            rows.push(match old.remove(&e.id) {
                Some(row) => {
                    row.set_entry(e);
                    row
                }
                None => {
                    let row = Row::new(e, &i.ctx);
                    i.list.insert(row.widget(), at as i32);
                    row
                }
            });
        }
        *i.rows.borrow_mut() = rows;
        self.update_visibility();
        match anchor {
            Some(anchor)        => self.restore(anchor),
            None if !keep_place => i.scrolled.vadjustment().set_value(0.0),
            None                => {}
        }
    }

    /// The first row in view and how far its top is from the top of the view.
    /// `None` at the very top, where new entries should simply appear.
    fn anchor(&self) -> Option<(i64, f64)> {
        let i = &self.inner;
        let scroll = i.scrolled.vadjustment().value();
        if scroll <= 0.0 {
            return None;
        }
        i.rows.borrow().iter().find_map(|r| {
            let b = r.widget().compute_bounds(&i.scrolled).filter(|_| r.widget().is_visible())?;
            (b.y() + b.height() > 0.0).then(|| (r.id(), b.y() as f64))
        })
    }

    /// Scroll so that the anchor is where it was. The new positions are worked
    /// out from the rows' heights, as the list is only laid out later; waiting
    /// for that would show it jumping.
    fn restore(&self, (id, offset): (i64, f64)) {
        let i = &self.inner;
        let width = i.list.width();
        let mut top = MARGIN as f64;
        for r in i.rows.borrow().iter() {
            if r.id() == id {
                break;
            }
            if r.widget().is_visible() {
                top += r.widget().measure(gtk4::Orientation::Vertical, width).1 as f64;
            }
        }
        let target = top - offset;
        let adjustment = i.scrolled.vadjustment();
        adjustment.set_value(target);
        if (adjustment.value() - target).abs() < 1.0 {
            return;
        }
        // Out of reach until the list has grown.
        let id = Rc::new(Cell::new(None));
        id.set(Some(adjustment.connect_changed({
            let id = id.clone();
            move |a| {
                if let Some(id) = id.take() {
                    a.disconnect(id);
                    a.set_value(target);
                }
            }
        })));
    }

    fn show_unavailable(&self, e: &CallError) {
        let i = &self.inner;
        // Rows that are there are worth more than a page saying they can't be
        // refreshed.
        if !i.rows.borrow().is_empty() && *i.shown_query.borrow() == *i.query.borrow() {
            return;
        }
        i.absent.set_description(Some(&glib::markup_escape_text(&format!("{}.", crate::format::sentence(&e.to_string())))));
        i.stack.set_visible_child_name("absent");
    }

    fn update_visibility(&self) {
        let i = &self.inner;
        let pending = i.pending.borrow();
        let mut any = false;
        for r in i.rows.borrow().iter() {
            let visible = !pending.contains(&r.id());
            r.widget().set_visible(visible);
            any |= visible;
        }
        let searching = !i.shown_query.borrow().is_empty();
        if !searching {
            i.has_history.set(any);
        }
        i.clear.set_enabled(i.has_history.get());
        i.older.set_visible(i.more.get());
        self.update_empty();
        i.stack.set_visible_child_name(match (any, searching) {
            (true, _)      => "list",
            (false, true)  => "no-results",
            (false, false) => "empty",
        });
    }

    fn update_empty(&self) {
        let i = &self.inner;
        let on = i.ctx.saver.config().history.enabled;
        i.turn_on.set_visible(!on);
        if !on {
            i.empty.set_title("History is off");
            i.empty.set_description(Some("Transcripts aren't kept once they are delivered."));
            return;
        }
        i.empty.set_title("Nothing here yet");
        let how = match &i.hotkey {
            Some(k) => format!("Press {k}, speak, and press it again."),
            None    => "Press your recording shortcut, speak, and press it again.".into(),
        };
        i.empty.set_description(Some(&glib::markup_escape_text(&how)));
    }

    // ── Deleting ─────────────────────────────────────────────────────────────

    fn delete(&self, id: i64) {
        self.focus_neighbour(id);
        self.inner.pending.borrow_mut().insert(id);
        self.update_visibility();
        let undo = self.weak(move |p| {
            p.inner.pending.borrow_mut().remove(&id);
            p.update_visibility();
        });
        let commit = self.weak(move |p| {
            // Not pending any more: sent when the window closed, or cleared
            // with the rest.
            if p.inner.pending.borrow().contains(&id) {
                p.commit_delete(id);
            }
        });
        ui::undo_toast(&self.inner.ctx.toast, "Entry deleted", move || undo(&()), move || commit(&()));
    }

    /// Move the keyboard focus off a row about to be hidden. Left to GTK it
    /// lands at the end of the list, and the view scrolls there.
    fn focus_neighbour(&self, id: i64) {
        let rows = self.inner.rows.borrow();
        let Some(at) = rows.iter().position(|r| r.id() == id) else { return };
        let (before, after) = (&rows[..at], &rows[at + 1..]);
        if let Some(r) = after.iter().chain(before.iter().rev()).find(|r| r.widget().is_visible()) {
            r.widget().child_focus(gtk4::DirectionType::TabForward);
        }
    }

    fn commit_delete(&self, id: i64) {
        let weak = Rc::downgrade(&self.inner);
        glib::spawn_future_local(async move {
            let result = daemon::call(daemon::SHORT, move |d| async move { d.delete_history_entry(id).await }).await;
            let Some(inner) = weak.upgrade() else { return };
            match result {
                Ok(()) => inner.rows.borrow_mut().retain(|r| {
                    let keep = r.id() != id;
                    if !keep {
                        inner.list.remove(r.widget());
                    }
                    keep
                }),
                Err(e) => ui::toast(&inner.ctx.toast, &format!("Couldn't delete the entry: {e}")),
            }
            inner.pending.borrow_mut().remove(&id);
            HistoryPage { inner }.update_visibility();
        });
    }

    /// Send deletions still waiting for their undo toast. Called on the way
    /// out: an entry seen to go must not be back next time.
    pub fn commit_pending_now(&self) {
        let ids: Vec<i64> = self.inner.pending.borrow_mut().drain().collect();
        if ids.is_empty() {
            return;
        }
        let _ = daemon::call_now(|d| async move {
            for id in ids {
                d.delete_history_entry(id).await?;
            }
            Ok(())
        });
    }

    fn confirm_clear(&self) {
        let clear = self.weak(|p| {
            // Covered by the clear; their toasts must not delete them again.
            p.inner.pending.borrow_mut().clear();
            let weak = Rc::downgrade(&p.inner);
            glib::spawn_future_local(async move {
                let result = daemon::call(daemon::SHORT, |d| async move { d.clear_history().await }).await;
                let Some(inner) = weak.upgrade() else { return };
                if let Err(e) = result {
                    ui::toast(&inner.ctx.toast, &format!("Couldn't clear the history: {e}"));
                }
                HistoryPage { inner }.reload();
            });
        });
        ui::confirm(
            &self.inner.widget,
            "Clear history?",
            "All transcripts and recordings are deleted for good.",
            "Clear",
            move || clear(&()),
        );
    }
}

fn status_page(icon: &str, title: &str, description: &str) -> adw::StatusPage {
    adw::StatusPage::builder().icon_name(icon).title(title).description(description).vexpand(true).build()
}

fn build(hotkey: Option<String>, ctx: RowCtx) -> Inner {
    let stack = gtk4::Stack::new();
    let spinner = adw::Spinner::builder().width_request(32).height_request(32).halign(gtk4::Align::Center).build();
    stack.add_named(&spinner, Some("loading"));

    let pill = |label: &str| {
        gtk4::Button::builder().label(label).halign(gtk4::Align::Center).css_classes(["pill"]).build()
    };
    let empty = status_page("document-open-recent-symbolic", "Nothing here yet", "");
    let turn_on = pill("Keep history");
    empty.set_child(Some(&turn_on));
    stack.add_named(&empty, Some("empty"));

    let nothing = status_page("edit-find-symbolic", "No results", "Try another word");
    stack.add_named(&nothing, Some("no-results"));

    let absent = status_page("network-offline-symbolic", "History isn't available", "");
    let status = pill("Open status");
    status.set_action_name(Some("win.go-status"));
    absent.set_child(Some(&status));
    stack.add_named(&absent, Some("absent"));

    let list = gtk4::ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .css_classes(["boxed-list"])
        .valign(gtk4::Align::Start)
        .build();
    let older = pill("Show older");
    let column = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(18)
        .margin_top(MARGIN)
        .margin_bottom(MARGIN)
        .margin_start(12)
        .margin_end(12)
        .build();
    column.append(&list);
    column.append(&older);
    let clamp = adw::Clamp::builder().maximum_size(860).child(&column).build();
    let scrolled = gtk4::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .child(&clamp)
        .build();
    stack.add_named(&scrolled, Some("list"));

    let search = gtk4::SearchEntry::builder().placeholder_text("Search transcripts").hexpand(true).search_delay(200).build();
    let search_clamp = adw::Clamp::builder().maximum_size(400).child(&search).build();
    let search_bar = gtk4::SearchBar::builder().child(&search_clamp).build();
    search_bar.connect_entry(&search);

    let widget = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    widget.append(&search_bar);
    widget.append(&stack);
    // Typing anywhere on the page searches, unless a text field wants the key.
    search_bar.set_key_capture_widget(Some(&widget));

    let clear = gio::SimpleAction::new("clear-history", None);
    clear.set_enabled(false);
    Inner {
        widget,
        search_bar,
        search,
        stack,
        empty,
        turn_on,
        absent,
        scrolled,
        list,
        rows: RefCell::default(),
        older,
        clear,
        pending: RefCell::default(),
        query: RefCell::default(),
        shown_query: RefCell::default(),
        load: Cell::new(0),
        reload_due: Cell::new(false),
        more: Cell::new(false),
        fetching: Cell::new(false),
        has_history: Cell::new(false),
        hotkey,
        ctx,
    }
}
