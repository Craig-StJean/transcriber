use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::{gio, glib};
use libadwaita as adw;
use adw::prelude::*;
use transcriber_client::Update;
use transcriber_core::config::Config;
use transcriber_core::event::Event;
use transcriber_core::session::State;

use super::checks::{self, Finding, Fix, Level};
use super::connections;
use crate::saver::{AutoSaver, Health};
use crate::{daemon, ext_settings, format, ui};

const OWN_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone)]
pub struct StatusPage(Rc<Inner>);

struct Inner {
    page:        adw::PreferencesPage,
    setup:       adw::PreferencesGroup,
    service:     CheckRow,
    front_end:   CheckRow,
    model:       CheckRow,
    /// One per entry of `Config::problems`, or one saying there are none.
    problems:    RefCell<Vec<adw::ActionRow>>,
    connections: adw::PreferencesGroup,
    results:     RefCell<Vec<adw::ActionRow>>,
    test:        gtk4::Button,
    testing:     adw::Spinner,
    /// What was last tested, so that opening the page doesn't send the same
    /// requests over and over.
    tested:      RefCell<Option<Config>>,
    error:       adw::ActionRow,
    /// The last error and when it came.
    last_error:  RefCell<Option<(String, i64)>>,
    state:       Cell<State>,
    saver:       AutoSaver,
    toast:       adw::ToastOverlay,
    /// Tells the window whether something here needs attention.
    attention:   Box<dyn Fn(bool)>,
}

fn set_icon(icon: &gtk4::Image, level: Level) {
    let (name, class) = match level {
        Level::Good => ("object-select-symbolic", "success"),
        Level::Bad  => ("dialog-warning-symbolic", "warning"),
    };
    icon.set_icon_name(Some(name));
    icon.set_css_classes(&[class]);
}

fn finding_row(title: &str, subtitle: &str, level: Level) -> adw::ActionRow {
    let row = adw::ActionRow::builder().use_markup(false).title(title).subtitle(subtitle).build();
    let icon = gtk4::Image::new();
    set_icon(&icon, level);
    row.add_prefix(&icon);
    row
}

/// A row for something that may come with a fix.
struct CheckRow {
    row:    adw::ActionRow,
    icon:   gtk4::Image,
    button: gtk4::Button,
    fix:    Rc<Cell<Option<Fix>>>,
}

impl CheckRow {
    fn new(title: &str) -> Self {
        let row = adw::ActionRow::builder().title(title).subtitle("Checking…").use_markup(false).build();
        let icon = gtk4::Image::from_icon_name("content-loading-symbolic");
        row.add_prefix(&icon);
        let button = gtk4::Button::builder().valign(gtk4::Align::Center).visible(false).build();
        row.add_suffix(&button);
        Self { row, icon, button, fix: Rc::default() }
    }

    fn show(&self, f: &Finding) {
        self.row.set_subtitle(&f.text);
        set_icon(&self.icon, f.level);
        self.fix.set(f.fix);
        self.button.set_visible(f.fix.is_some());
        self.button.set_label(f.fix.map_or("", |f| f.label));
    }
}

impl StatusPage {
    pub fn new(saver: &AutoSaver, toast: &adw::ToastOverlay, attention: impl Fn(bool) + 'static) -> Self {
        let setup = adw::PreferencesGroup::builder().title("Setup").build();
        let again = ui::icon_button("view-refresh-symbolic", "Check again");
        setup.set_header_suffix(Some(&again));
        let service = CheckRow::new("Background service");
        let front_end = CheckRow::new(if ext_settings::is_gnome() { "GNOME extension" } else { "Overlay" });
        let model = CheckRow::new("Offline model");
        model.row.set_visible(false);
        for c in [&service, &front_end, &model] {
            setup.add(&c.row);
        }

        let connections = adw::PreferencesGroup::builder()
            .title("Connections")
            .description("Sends a small request to each provider in use")
            .build();
        let test = gtk4::Button::builder().label("Test").valign(gtk4::Align::Center).css_classes(["flat"]).build();
        let testing = adw::Spinner::builder().visible(false).valign(gtk4::Align::Center).build();
        let suffix = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        suffix.append(&testing);
        suffix.append(&test);
        connections.set_header_suffix(Some(&suffix));

        let errors = adw::PreferencesGroup::builder().title("Last error").build();
        let error = adw::ActionRow::builder().use_markup(false).subtitle_selectable(true).build();
        errors.add(&error);

        let page = adw::PreferencesPage::new();
        page.add(&setup);
        page.add(&connections);
        page.add(&errors);

        let this = Self(Rc::new(Inner {
            page,
            setup,
            service,
            front_end,
            model,
            problems: RefCell::default(),
            connections,
            results: RefCell::default(),
            test,
            testing,
            tested: RefCell::default(),
            error,
            last_error: RefCell::default(),
            state: Cell::default(),
            saver: saver.clone(),
            toast: toast.clone(),
            attention: Box::new(attention),
        }));
        let i = &this.0;
        this.show_results(vec![]);
        this.show_error();
        again.connect_clicked(this.weak(|p| {
            p.check();
            p.test_connections();
        }));
        i.test.connect_clicked(this.weak(|p| p.test_connections()));
        for (row, is_service) in [(&i.service, true), (&i.front_end, false)] {
            let fix = row.fix.clone();
            row.button.connect_clicked(this.weak(move |p| {
                if let Some(f) = fix.get() {
                    p.apply_fix(f, is_service);
                }
            }));
        }
        let weak = Rc::downgrade(i);
        saver.view(move |c| {
            if let Some(i) = weak.upgrade() {
                StatusPage(i).show_config(c);
            }
        });
        glib::timeout_add_seconds_local(30, {
            let weak = Rc::downgrade(i);
            move || {
                let Some(i) = weak.upgrade() else { return glib::ControlFlow::Break };
                StatusPage(i).show_error();
                glib::ControlFlow::Continue
            }
        });
        this.check_front_end();
        this
    }

    fn weak<A>(&self, f: impl Fn(&StatusPage) + 'static) -> impl Fn(&A) + 'static {
        let weak = Rc::downgrade(&self.0);
        move |_| {
            if let Some(i) = weak.upgrade() {
                f(&StatusPage(i));
            }
        }
    }

    pub fn widget(&self) -> &adw::PreferencesPage {
        &self.0.page
    }

    /// The page came into view.
    pub fn on_shown(&self) {
        self.check();
        // Real requests, so only when they could tell something new.
        let readable = !matches!(self.0.saver.health(), Health::Broken(_));
        if readable && self.0.tested.borrow().as_ref() != Some(&*self.0.saver.config()) {
            self.test_connections();
        }
    }

    /// The config file became unreadable, or readable again.
    pub fn on_health(&self) {
        if self.0.page.is_mapped() {
            self.on_shown();
        } else {
            self.show_config(&self.0.saver.config().clone());
        }
    }

    pub fn on_update(&self, update: &Update) {
        match update {
            Update::Connected(state) => {
                self.0.state.set(*state);
                self.check_service();
            }
            Update::Disconnected => {
                self.0.state.set(State::Idle);
                self.show_service(&checks::daemon(None, OWN_VERSION));
            }
            Update::Session(_, Event::State { state }) => self.0.state.set(*state),
            Update::Session(_, Event::Error { message }) => {
                *self.0.last_error.borrow_mut() = Some((message.clone(), ui::now()));
                self.show_error();
            }
            _ => {}
        }
    }

    // ── Setup ────────────────────────────────────────────────────────────────

    fn check(&self) {
        self.check_service();
        self.check_front_end();
        self.show_config(&self.0.saver.config().clone());
    }

    fn check_service(&self) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            // Asked first, because asking for the version would start it.
            let version = if daemon::name_is_owned(transcriber_core::dbus::SERVICE_NAME).await {
                Some(daemon::call(daemon::SHORT, |d| async move { d.version().await }).await)
            } else {
                None
            };
            this.show_service(&checks::daemon(version, OWN_VERSION));
        });
    }

    fn show_service(&self, f: &Finding) {
        self.0.service.show(f);
        self.update_attention();
    }

    fn check_front_end(&self) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let finding = if ext_settings::is_gnome() {
                gio::spawn_blocking(checks::look_for_extension).await.map(checks::extension)
            } else {
                // Its name on the bus counts however it was started.
                let named = daemon::name_is_owned("org.transcriber.Overlay").await;
                gio::spawn_blocking(move || {
                    let running = named || checks::service_active("transcriber-overlay.service");
                    checks::overlay(running, checks::overlay_installed())
                })
                .await
            };
            if let Ok(f) = finding {
                this.0.front_end.show(&f);
                this.update_attention();
            }
        });
    }

    fn show_config(&self, c: &Config) {
        let i = &self.0;
        let model = checks::offline_model(c);
        i.model.row.set_visible(model.is_some());
        if let Some(f) = &model {
            i.model.show(f);
        }

        let mut rows = i.problems.borrow_mut();
        for row in rows.drain(..) {
            i.setup.remove(&row);
        }
        let broken = match i.saver.health() {
            Health::Broken(why) => Some(why),
            _                   => None,
        };
        // What an unreadable file asks for is anyone's guess.
        let problems = if broken.is_none() { c.problems() } else { vec![] };
        if let Some(why) = &broken {
            rows.push(finding_row("config.json has a mistake", why, Level::Bad));
        }
        for p in &problems {
            let row = finding_row(p, "", Level::Bad);
            let button = gtk4::Button::builder()
                .label("Set up")
                .action_name("win.go-providers")
                .valign(gtk4::Align::Center)
                .build();
            row.add_suffix(&button);
            rows.push(row);
        }
        if rows.is_empty() {
            rows.push(finding_row("Providers", "Everything in use is set up", Level::Good));
        }
        rows.iter().for_each(|r| i.setup.add(r));
        drop(rows);
        self.update_attention();
    }

    fn update_attention(&self) {
        let i = &self.0;
        let bad = |c: &CheckRow| c.row.is_visible() && c.icon.has_css_class("warning");
        let config = matches!(i.saver.health(), Health::Broken(_)) || !i.saver.config().problems().is_empty();
        (i.attention)(config || bad(&i.service) || bad(&i.front_end) || bad(&i.model));
    }

    fn apply_fix(&self, fix: Fix, is_service: bool) {
        if is_service && fix == checks::RESTART_DAEMON && self.0.state.get().is_busy() {
            ui::toast(&self.0.toast, "Finish the recording first");
            return;
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || checks::apply(fix)).await;
            if let Ok(Err(e)) = result {
                ui::toast(&this.0.toast, &e);
            }
            // Whatever the command claims, show how things are.
            this.check_service();
            this.check_front_end();
        });
    }

    // ── Connections ──────────────────────────────────────────────────────────

    pub fn test_connections(&self) {
        let i = &self.0;
        // Each run asks every provider, so never two at once.
        if i.testing.is_visible() {
            return;
        }
        i.testing.set_visible(true);
        i.test.set_sensitive(false);
        // What is being edited should be what is tested.
        i.saver.save();
        *i.tested.borrow_mut() = Some(i.saver.config().clone());
        let this = self.clone();
        glib::spawn_future_local(async move {
            let reply = daemon::call(daemon::TEST, |d| async move {
                d.reload_config().await?;
                d.test_connections().await
            })
            .await;
            let i = &this.0;
            i.testing.set_visible(false);
            i.test.set_sensitive(true);
            if reply.is_err() {
                *i.tested.borrow_mut() = None;
            }
            this.show_results(connections::outcomes(reply));
        });
    }

    fn show_results(&self, outcomes: Vec<connections::Outcome>) {
        let i = &self.0;
        let mut rows = i.results.borrow_mut();
        for row in rows.drain(..) {
            i.connections.remove(&row);
        }
        for o in &outcomes {
            rows.push(finding_row(&o.name, &o.detail, if o.ok { Level::Good } else { Level::Bad }));
        }
        if outcomes.is_empty() {
            rows.push(adw::ActionRow::builder().title("Not tested yet").build());
        }
        rows.iter().for_each(|r| i.connections.add(r));
    }

    // ── Last error ───────────────────────────────────────────────────────────

    fn show_error(&self) {
        let row = &self.0.error;
        match &*self.0.last_error.borrow() {
            None => {
                row.set_title("None since this window opened");
                row.set_subtitle("Earlier ones are in the history");
            }
            Some((message, at)) => {
                row.set_title(&format::age(*at, ui::now()));
                row.set_subtitle(message);
            }
        }
    }
}
