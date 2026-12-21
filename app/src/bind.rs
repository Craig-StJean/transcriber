//! Tying a widget to a config value, in both directions. Each function
//! connects the widget's changes to the saver and returns the view that
//! brings the widget in line with the config.
//!
//! Views only touch a widget whose value really differs: setting a text field
//! moves its cursor.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use libadwaita as adw;
use adw::prelude::*;
use transcriber_core::config::Config;

use crate::saver::{AutoSaver, View};
use crate::ui;

pub fn switch(
    saver: &AutoSaver,
    row: &adw::SwitchRow,
    get: impl Fn(&Config) -> bool + 'static,
    set: impl Fn(&mut Config, bool) + 'static,
) -> View {
    let (saver, set) = (saver.clone(), Rc::new(set));
    row.connect_active_notify(move |row| {
        let (on, set) = (row.is_active(), set.clone());
        saver.update(move |c| set(c, on));
    });
    let row = row.clone();
    Box::new(move |c| row.set_active(get(c)))
}

/// The switch of an expander row.
pub fn expander(
    saver: &AutoSaver,
    row: &adw::ExpanderRow,
    get: impl Fn(&Config) -> bool + 'static,
    set: impl Fn(&mut Config, bool) + 'static,
) -> View {
    let (saver, set) = (saver.clone(), Rc::new(set));
    row.connect_enable_expansion_notify(move |row| {
        let (on, set) = (row.enables_expansion(), set.clone());
        saver.update(move |c| set(c, on));
    });
    let row = row.clone();
    Box::new(move |c| {
        if row.enables_expansion() != get(c) {
            row.set_enable_expansion(get(c));
            // Switching it on also unfolds it, which is right for a click but
            // not for a page that is only being filled in.
            row.set_expanded(false);
        }
    })
}

pub fn spin(
    saver: &AutoSaver,
    row: &adw::SpinRow,
    get: impl Fn(&Config) -> f64 + 'static,
    set: impl Fn(&mut Config, f64) + 'static,
) -> View {
    let (saver, set) = (saver.clone(), Rc::new(set));
    row.connect_value_notify(move |row| {
        let (v, set) = (row.value(), set.clone());
        saver.update(move |c| set(c, v));
    });
    let row = row.clone();
    Box::new(move |c| {
        if (row.value() - get(c)).abs() > 1e-9 {
            row.set_value(get(c));
        }
    })
}

/// A text field. Spaces around the value don't count as a difference, so a
/// space being typed isn't taken away again.
pub fn entry(
    saver: &AutoSaver,
    row: &(impl IsA<gtk4::Editable> + Clone),
    get: impl Fn(&Config) -> String + 'static,
    set: impl Fn(&mut Config, &str) + 'static,
) -> View {
    let (saver, set) = (saver.clone(), Rc::new(set));
    row.connect_changed(move |row| {
        let (text, set) = (row.text().trim().to_string(), set.clone());
        saver.update(move |c| set(c, &text));
    });
    let row = row.clone();
    Box::new(move |c| {
        let value = get(c);
        if row.text().trim() != value.trim() {
            row.set_text(&value);
        }
    })
}

/// A list typed into one field, separated by commas.
pub fn app_list(
    saver: &AutoSaver,
    row: &adw::EntryRow,
    get: impl Fn(&Config) -> Vec<String> + 'static,
    set: impl Fn(&mut Config, Vec<String>) + 'static,
) -> View {
    let (saver, set) = (saver.clone(), Rc::new(set));
    row.connect_changed(move |row| {
        let (apps, set) = (crate::edit::split_apps(&row.text()), set.clone());
        saver.update(move |c| set(c, apps.clone()));
    });
    let row = row.clone();
    Box::new(move |c| {
        let apps = get(c);
        if crate::edit::split_apps(&row.text()) != apps {
            row.set_text(&apps.join(", "));
        }
    })
}

/// A multi-line text. `same` says whether what is typed already means `value`.
pub fn buffer(
    saver: &AutoSaver,
    buffer: &gtk4::TextBuffer,
    get: impl Fn(&Config) -> String + 'static,
    set: impl Fn(&mut Config, &str) + 'static,
    same: impl Fn(&str, &str) -> bool + 'static,
) -> View {
    let (saver, set) = (saver.clone(), Rc::new(set));
    buffer.connect_changed(move |b| {
        let (text, set) = (ui::buffer_text(b), set.clone());
        saver.update(move |c| set(c, &text));
    });
    let buffer = buffer.clone();
    Box::new(move |c| {
        let value = get(c);
        if !same(&ui::buffer_text(&buffer), &value) {
            let cursor = buffer.cursor_position();
            buffer.set_text(&value);
            buffer.place_cursor(&buffer.iter_at_offset(cursor.min(buffer.char_count())));
        }
    })
}

/// A drop-down whose choices, as (value, label), may depend on the config.
pub fn choice(
    saver: &AutoSaver,
    row: &adw::ComboRow,
    choices: impl Fn(&Config) -> Vec<(String, String)> + 'static,
    get: impl Fn(&Config) -> String + 'static,
    set: impl Fn(&mut Config, &str) + 'static,
) -> View {
    let shown: Rc<RefCell<Vec<(String, String)>>> = Rc::default();
    let (saver, set) = (saver.clone(), Rc::new(set));
    row.connect_selected_notify({
        let shown = shown.clone();
        move |row| {
            let Some(value) = shown.borrow().get(row.selected() as usize).map(|(v, _)| v.clone()) else { return };
            let set = set.clone();
            saver.update(move |c| set(c, &value));
        }
    });
    let row = row.clone();
    Box::new(move |c| {
        let fresh = choices(c);
        if *shown.borrow() != fresh {
            let labels: Vec<&str> = fresh.iter().map(|(_, l)| l.as_str()).collect();
            row.set_model(Some(&gtk4::StringList::new(&labels)));
            *shown.borrow_mut() = fresh.clone();
        }
        let value = get(c);
        let at = fresh.iter().position(|(v, _)| *v == value).map_or(gtk4::INVALID_LIST_POSITION, |i| i as u32);
        if row.selected() != at {
            row.set_selected(at);
        }
    })
}
