mod bind;
mod daemon;
mod edit;
mod ext_settings;
mod format;
mod history;
mod languages;
mod pages;
mod saver;
mod status;
mod ui;

use std::rc::Rc;

use gtk4::{gio, glib};
use libadwaita as adw;
use adw::prelude::*;

use daemon::Signal;
use history::HistoryPage;
use saver::{AutoSaver, Health};
use status::StatusPage;
use transcriber_client::Update;

fn main() -> glib::ExitCode {
    adw::init().expect("failed to initialise libadwaita");
    let app = adw::Application::builder().application_id("org.transcriber.Settings").build();
    app.connect_activate(|app| {
        // Starting the app again activates this instance. A second window
        // would have a second saver, replaying its edits over this one's.
        if let Some(w) = app.windows().first() {
            w.present();
            return;
        }
        build_window(app);
    });
    app.run()
}

fn build_window(app: &adw::Application) {
    let toast = adw::ToastOverlay::new();
    let saver = AutoSaver::new(&toast);
    let ext = ext_settings::load();

    // ── Pages ───────────────────────────────────────────────────────────────
    let stack = adw::ViewStack::new();
    let history = HistoryPage::new(&toast, &saver, ext_settings::recording_hotkey(&ext));
    stack.add_titled_with_icon(history.widget(), Some("history"), "History", "document-open-recent-symbolic");

    let status_tab = Rc::new(std::cell::OnceCell::<adw::ViewStackPage>::new());
    let status = StatusPage::new(&saver, &toast, {
        let tab = status_tab.clone();
        move |needed| {
            if let Some(t) = tab.get() {
                t.set_needs_attention(needed);
            }
        }
    });
    let tab = stack.add_titled_with_icon(status.widget(), Some("status"), "Status", "emblem-system-symbolic");
    tab.set_needs_attention(!saver.config().problems().is_empty());
    let _ = status_tab.set(tab);

    let recording = pages::recording::build(&saver);
    let settings: [(&str, &str, &str, adw::PreferencesPage); 7] = [
        ("transcription", "Transcription", "audio-input-microphone-symbolic", pages::transcription::build(&saver)),
        ("polishing", "Polishing", "tools-check-spelling-symbolic", pages::polishing::build(&saver, &toast)),
        ("vocabulary", "Vocabulary", "accessories-dictionary-symbolic", pages::vocabulary::build(&saver)),
        ("recording", "Recording", "media-record-symbolic", recording.page.clone()),
        ("delivery", "Delivery", "edit-paste-symbolic", pages::delivery::build(&saver)),
        ("overlay", pages::overlay::title(), "input-keyboard-symbolic", pages::overlay::build(&saver, &ext, &toast)),
        ("providers", "Providers", "network-server-symbolic", pages::providers::build(&saver, &toast)),
    ];
    for (i, (name, title, icon, page)) in settings.iter().enumerate() {
        let tab = stack.add_titled_with_icon(page, Some(name), title, icon);
        if i == 0 {
            tab.set_starts_section(true);
            tab.set_section_title(Some("Settings"));
        }
    }

    // ── Sidebar and content ─────────────────────────────────────────────────
    let menu = gio::Menu::new();
    menu.append(Some("Keyboard shortcuts"), Some("app.shortcuts"));
    menu.append(Some("About Transcriber"), Some("app.about"));
    let menu_button = gtk4::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .primary(true)
        .tooltip_text("Main menu")
        .build();
    menu_button.update_property(&[gtk4::accessible::Property::Label("Main menu")]);
    let sidebar_header = adw::HeaderBar::new();
    sidebar_header.pack_end(&menu_button);
    let switcher = adw::ViewSwitcherSidebar::builder().stack(&stack).build();
    let sidebar = adw::ToolbarView::builder().content(&switcher).build();
    sidebar.add_top_bar(&sidebar_header);

    let header = adw::HeaderBar::new();
    let history_widgets = history.header_widgets();
    header.pack_end(&history_widgets);
    let banner = adw::Banner::new("");
    let content = adw::ToolbarView::builder().content(&stack).build();
    content.add_top_bar(&header);
    content.add_top_bar(&banner);
    let content_page = adw::NavigationPage::new(&content, "History");

    let split = adw::NavigationSplitView::builder()
        .sidebar(&adw::NavigationPage::new(&sidebar, "Transcriber"))
        .content(&content_page)
        .min_sidebar_width(180.0)
        .max_sidebar_width(230.0)
        .show_content(true)
        .build();
    switcher.connect_activated({
        let split = split.clone();
        move |_| split.set_show_content(true)
    });
    toast.set_child(Some(&split));

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Transcriber")
        .default_width(900)
        .default_height(680)
        .width_request(360)
        .height_request(300)
        .content(&toast)
        .build();
    let narrow = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        620.0,
        adw::LengthUnit::Sp,
    ));
    narrow.add_setter(&split, "collapsed", Some(&true.to_value()));
    window.add_breakpoint(narrow);

    // ── A config that can't be read or written ──────────────────────────────
    saver.connect_health({
        let banner = banner.clone();
        let status = status.clone();
        let pages = settings.each_ref().map(|(_, _, _, page)| page.clone());
        move |health| {
            status.on_health();
            // Editing would seem to work and then be lost.
            let broken = matches!(health, Health::Broken(_));
            pages.iter().for_each(|p| p.set_sensitive(!broken));
            banner.set_revealed(*health != Health::Good);
            let (title, button) = match health {
                Health::Good       => return,
                Health::Broken(_)  => ("config.json has a mistake, so settings can't be changed", "Details…"),
                Health::Unsaved(_) => ("Your last changes aren't saved", "Details…"),
            };
            banner.set_title(title);
            banner.set_button_label(Some(button));
        }
    });
    banner.connect_button_clicked({
        let (saver, toast) = (saver.clone(), toast.clone());
        move |b| health_dialog(b, &saver, &toast)
    });

    // ── Leaving ─────────────────────────────────────────────────────────────
    // Both ways out, as quitting closes no windows. Doing it twice is harmless.
    let finish = {
        let (saver, history) = (saver.clone(), history.clone());
        move || {
            saver.save_and_wait();
            history.commit_pending_now();
        }
    };
    window.connect_close_request({
        let finish = finish.clone();
        move |_| {
            finish();
            glib::Propagation::Proceed
        }
    });
    app.connect_shutdown(move |_| finish());

    // ── Moving about ────────────────────────────────────────────────────────
    let on_page = {
        let (history_widgets, content_page) = (history_widgets.clone(), content_page.clone());
        let (status, refresh_microphones) = (status.clone(), recording.refresh.clone());
        move |stack: &adw::ViewStack| {
            let Some(child) = stack.visible_child() else { return };
            content_page.set_title(&stack.page(&child).title().unwrap_or_default());
            let name = stack.visible_child_name();
            history_widgets.set_visible(name.as_deref() == Some("history"));
            match name.as_deref() {
                Some("status")    => status.on_shown(),
                Some("recording") => refresh_microphones(),
                _                 => {}
            }
        }
    };
    on_page(&stack);
    stack.connect_visible_child_name_notify(on_page);

    add_actions(app, &window, &stack, &split, &history, &ext);

    // ── The daemon ──────────────────────────────────────────────────────────
    let mut signals = daemon::listen();
    glib::spawn_future_local({
        let (history, status) = (history.clone(), status.clone());
        async move {
            while let Some(signal) = signals.recv().await {
                match signal {
                    Signal::HistoryChanged => history.reload_soon(),
                    Signal::Update(u) => {
                        status.on_update(&u);
                        if matches!(u, Update::Connected(_)) {
                            history.reload_soon();
                        }
                    }
                }
            }
        }
    });

    // Nothing works until these are solved, so begin there.
    if !saver.config().problems().is_empty() {
        stack.set_visible_child_name("status");
    }
    window.present();
}

fn add_actions(
    app: &adw::Application,
    window: &adw::ApplicationWindow,
    stack: &adw::ViewStack,
    split: &adw::NavigationSplitView,
    history: &HistoryPage,
    ext: &Option<gio::Settings>,
) {
    let add = |name: &str, accels: &[&str], f: Box<dyn Fn()>| {
        let action = gio::SimpleAction::new(name, None);
        action.connect_activate(move |_, _| f());
        window.add_action(&action);
        app.set_accels_for_action(&format!("win.{name}"), accels);
    };
    let pages = stack.pages();
    for i in 0..pages.n_items() {
        let Some(page) = pages.item(i).and_downcast::<adw::ViewStackPage>() else { continue };
        let Some(name) = page.name() else { continue };
        let (stack, split) = (stack.clone(), split.clone());
        let go = {
            let name = name.clone();
            move || {
                stack.set_visible_child_name(&name);
                split.set_show_content(true);
            }
        };
        add(&format!("go-{name}"), &[&format!("<Control>{}", i + 1)], Box::new(go));
    }
    add("search", &["<Control>f"], {
        let (window, history) = (window.clone(), history.clone());
        Box::new(move || {
            let _ = gtk4::prelude::WidgetExt::activate_action(&window, "win.go-history", None);
            history.start_search();
        })
    });
    window.add_action(history.clear_action());

    let add = |name: &str, accels: &[&str], f: Box<dyn Fn()>| {
        let action = gio::SimpleAction::new(name, None);
        action.connect_activate(move |_, _| f());
        app.add_action(&action);
        app.set_accels_for_action(&format!("app.{name}"), accels);
    };
    add("shortcuts", &["<Control>question", "<Control>F1"], {
        let (window, ext, stack) = (window.clone(), ext.clone(), stack.clone());
        Box::new(move || shortcuts_dialog(&ext, &stack).present(Some(&window)))
    });
    add("about", &[], {
        let window = window.clone();
        Box::new(move || {
            adw::AboutDialog::builder()
                .application_name("Transcriber")
                .application_icon("audio-input-microphone-symbolic")
                .developer_name("Craig St. Jean")
                .version(env!("CARGO_PKG_VERSION"))
                .website("https://github.com/Craig-StJean/transcriber")
                .license_type(gtk4::License::MitX11)
                .build()
                .present(Some(&window))
        })
    });
    add("quit", &["<Control>q"], {
        let app = app.clone();
        Box::new(move || app.quit())
    });
}

fn shortcuts_dialog(ext: &Option<gio::Settings>, stack: &adw::ViewStack) -> adw::ShortcutsDialog {
    let dialog = adw::ShortcutsDialog::new();
    // Only known under GNOME; elsewhere the compositor has them.
    if let Some(s) = ext.as_ref().filter(|_| ext_settings::is_gnome()) {
        let section = adw::ShortcutsSection::new(Some("Recording"));
        for (key, title) in pages::overlay::SHORTCUTS {
            if let Some(accel) = ext_settings::accel(s, key).filter(|a| !a.is_empty()) {
                section.add(adw::ShortcutsItem::new(title, &accel));
            }
        }
        dialog.add(section);
    }
    let general = adw::ShortcutsSection::new(Some("General"));
    general.add(adw::ShortcutsItem::new("Search the history", "<Control>f"));
    general.add(adw::ShortcutsItem::new("Keyboard shortcuts", "<Control>question"));
    general.add(adw::ShortcutsItem::new("Quit", "<Control>q"));
    dialog.add(general);
    let editing = adw::ShortcutsSection::new(Some("Correcting a transcript"));
    editing.add(adw::ShortcutsItem::new("Save", "<Control>Return"));
    editing.add(adw::ShortcutsItem::new("Cancel", "Escape"));
    dialog.add(editing);
    let go = adw::ShortcutsSection::new(Some("Pages"));
    let pages = stack.pages();
    for i in 0..pages.n_items() {
        if let Some(title) = pages.item(i).and_downcast::<adw::ViewStackPage>().and_then(|p| p.title()) {
            go.add(adw::ShortcutsItem::new(&title, &format!("<Control>{}", i + 1)));
        }
    }
    dialog.add(go);
    dialog
}

/// What is wrong with the config file, and the ways out.
fn health_dialog(parent: &adw::Banner, saver: &AutoSaver, toast: &adw::ToastOverlay) {
    let path = transcriber_core::config::config_path();
    let dialog = match saver.health() {
        Health::Good => return,
        Health::Unsaved(why) => {
            let body = format!("config.json couldn't be written: {why}\n\nThe changes are kept while this window is open.");
            let d = adw::AlertDialog::builder().heading("Settings aren't saved").body(body).build();
            d.add_responses(&[("close", "Close"), ("retry", "Try again")]);
            d.set_response_appearance("retry", adw::ResponseAppearance::Suggested);
            d
        }
        Health::Broken(why) => {
            let body = format!(
                "{why}\n\nCorrect it in {}, and this window follows. Or start fresh with the default settings: \
                 the file is kept beside the new one, with its API keys.",
                path.display(),
            );
            let d = adw::AlertDialog::builder().heading("config.json has a mistake").body(body).build();
            d.add_responses(&[("close", "Close"), ("reload", "Read again"), ("fresh", "Back up and start fresh")]);
            d.set_response_appearance("fresh", adw::ResponseAppearance::Destructive);
            d
        }
    };
    dialog.set_close_response("close");
    dialog.set_default_response(Some("close"));
    let (saver, toast) = (saver.clone(), toast.clone());
    dialog.connect_response(None, move |_, response| match response {
        "retry"  => saver.save(),
        "reload" => {
            saver.reload();
            if saver.health() != Health::Good {
                ui::toast(&toast, "The mistake is still there");
            }
        }
        "fresh" => match saver.start_fresh() {
            Ok(name) => ui::toast(&toast, &format!("Started fresh. The old file is {name}.")),
            Err(e)   => ui::toast(&toast, &e),
        },
        _ => {}
    });
    dialog.present(Some(parent));
}
