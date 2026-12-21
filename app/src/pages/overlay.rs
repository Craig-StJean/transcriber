use gtk4::gio;
use libadwaita as adw;
use adw::prelude::*;

use super::{group, page};
use crate::ext_settings::{self, is_gnome};
use crate::saver::AutoSaver;
use crate::{bind, ui};

const KEYBOARD: [(&str, &str); 3] =
    [("none", "Never"), ("ondemand", "When clicked"), ("exclusive", "While recording")];

/// The page's title: only the overlay has settings of its own outside GNOME.
pub fn title() -> &'static str {
    if is_gnome() { "Shortcuts" } else { "Overlay" }
}

pub fn build(saver: &AutoSaver, ext: &Option<gio::Settings>, toast: &adw::ToastOverlay) -> adw::PreferencesPage {
    if is_gnome() { gnome(ext, toast) } else { overlay(saver) }
}

fn overlay(saver: &AutoSaver) -> adw::PreferencesPage {
    let keys = group(
        "Keyboard",
        "With the keyboard, the overlay can be cancelled with Esc, but it takes the focus from your window. \
         Recording shortcuts are set in the desktop's own settings.",
    );
    let mode = ui::combo_row("Take the keyboard", "Applies after a restart");
    saver.view(bind::choice(
        saver,
        &mode,
        |c| {
            let mut all: Vec<_> = KEYBOARD.iter().map(|(v, l)| (v.to_string(), l.to_string())).collect();
            let current = &c.overlay.keyboard_mode;
            if !all.iter().any(|(v, _)| v == current) {
                all.push((current.clone(), format!("{current} (unknown)")));
            }
            all
        },
        |c| c.overlay.keyboard_mode.clone(),
        |c, v| c.overlay.keyboard_mode = v.into(),
    ));
    keys.add(&mode);

    let meter = group("Level meter", "");
    let gain = ui::spin_row("Sensitivity", "Lower it if the meter is always full", 0.1..=200.0, 0.5, 1);
    saver.view(bind::spin(saver, &gain, |c| c.overlay.meter_gain, |c, v| c.overlay.meter_gain = v));
    let floor = ui::spin_row("Ignore sounds below", "Raise it if background noise moves the meter", 0.0..=1.0, 0.001, 3);
    saver.view(bind::spin(saver, &floor, |c| c.overlay.meter_floor, |c, v| c.overlay.meter_floor = v));
    meter.add(&gain);
    meter.add(&floor);
    page(&[&keys, &meter])
}

fn gnome(ext: &Option<gio::Settings>, toast: &adw::ToastOverlay) -> adw::PreferencesPage {
    let keys = group("Keyboard shortcuts", "");
    let Some(settings) = ext else {
        let row = adw::ActionRow::builder()
            .title("The GNOME extension isn't installed")
            .subtitle("It provides the recording shortcut and the level meter")
            .build();
        let b = gtk4::Button::builder().label("Status").action_name("win.go-status").valign(gtk4::Align::Center).build();
        row.add_suffix(&b);
        keys.add(&row);
        return page(&[&keys]);
    };
    for (key, title) in SHORTCUTS {
        if ext_settings::accel(settings, key).is_none() {
            continue;
        }
        let label = adw::ShortcutLabel::new("");
        label.set_disabled_text("Off");
        label.set_valign(gtk4::Align::Center);
        let show = {
            let label = label.clone();
            move |s: &gio::Settings, key: &str| label.set_accelerator(&ext_settings::accel(s, key).unwrap_or_default())
        };
        show(settings, key);
        settings.connect_changed(Some(key), show);
        let row = adw::ActionRow::builder().title(title).build();
        row.add_suffix(&label);
        keys.add(&row);
    }
    let change = adw::ButtonRow::builder().title("Change shortcuts").end_icon_name("adw-external-link-symbolic").build();
    change.connect_activated({
        let toast = toast.clone();
        move |_| {
            let run = std::process::Command::new("gnome-extensions").args(["prefs", ext_settings::EXTENSION_ID]).spawn();
            match run {
                // Reaped on a thread: this process lives on.
                Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
                Err(e)        => ui::toast(&toast, &format!("Couldn't open the extension's settings: {e}")),
            }
        }
    });
    keys.add(&change);

    let holding = group("", "");
    if ext_settings::has_switch(settings, "push-to-talk") {
        let row = ui::switch_row("Push to talk", "Record only while the shortcut is held down");
        settings.bind("push-to-talk", &row, "active").build();
        holding.add(&row);
        return page(&[&keys, &holding]);
    }
    page(&[&keys])
}

/// The extension's shortcuts, also listed in the shortcuts dialog.
pub const SHORTCUTS: [(&str, &str); 3] = [
    ("toggle-recording", "Start or stop recording"),
    ("cancel-recording", "Cancel recording"),
    ("repaste-last",     "Paste the last text again"),
];
