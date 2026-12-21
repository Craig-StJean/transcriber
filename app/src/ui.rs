//! Small widget helpers shared across pages.

use std::cell::Cell;
use std::rc::Rc;

use libadwaita as adw;
use adw::prelude::*;

pub fn toast(overlay: &adw::ToastOverlay, title: &str) {
    // Titles are markup by default, and these may hold anything.
    overlay.add_toast(adw::Toast::builder().title(title).use_markup(false).timeout(4).build());
}

/// Every copy action uses this so the confirmation reads the same everywhere.
pub fn copy_to_clipboard(overlay: &adw::ToastOverlay, text: &str) {
    if let Some(display) = gtk4::gdk::Display::default() {
        display.clipboard().set_text(text);
    }
    overlay.add_toast(adw::Toast::builder().title("Copied").timeout(2).build());
}

/// Toast with a button that does `on_click`.
pub fn action_toast(overlay: &adw::ToastOverlay, title: &str, button: &str, on_click: impl Fn() + 'static) {
    let toast = adw::Toast::builder().title(title).use_markup(false).button_label(button).timeout(6).build();
    toast.connect_button_clicked(move |_| on_click());
    overlay.add_toast(toast);
}

/// Toast with an "Undo" button. `on_undo` runs only if the button is pressed;
/// `on_commit` runs once the toast goes away without it (timeout, dismissal,
/// or being replaced by a newer toast).
pub fn undo_toast(
    overlay: &adw::ToastOverlay,
    title: &str,
    on_undo: impl Fn() + 'static,
    on_commit: impl Fn() + 'static,
) {
    let toast = adw::Toast::builder().title(title).use_markup(false).button_label("Undo").timeout(5).build();
    let undone = Rc::new(Cell::new(false));
    toast.connect_button_clicked({
        let undone = undone.clone();
        move |_| {
            undone.set(true);
            on_undo();
        }
    });
    toast.connect_dismissed(move |_| {
        if !undone.get() {
            on_commit();
        }
    });
    overlay.add_toast(toast);
}

/// A dialog asking to confirm something that can't be undone.
pub fn confirm(
    parent: &impl IsA<gtk4::Widget>,
    heading: &str,
    body: &str,
    action: &str,
    on_confirm: impl Fn() + 'static,
) {
    let dialog = adw::AlertDialog::builder().heading(heading).body(body).build();
    dialog.add_responses(&[("cancel", "Cancel"), ("go", action)]);
    dialog.set_response_appearance("go", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.connect_response(Some("go"), move |_, _| on_confirm());
    dialog.present(Some(parent));
}

/// Flat icon button for rows and headers. `name` is what it does: shown as
/// the tooltip and read out by screen readers.
pub fn icon_button(icon: &str, name: &str) -> gtk4::Button {
    let b = gtk4::Button::builder()
        .icon_name(icon)
        .tooltip_text(name)
        .valign(gtk4::Align::Center)
        .css_classes(["flat"])
        .build();
    b.update_property(&[gtk4::accessible::Property::Label(name)]);
    b
}

/// Icon and label, for buttons where the icon alone would be a riddle.
pub fn labelled_button(icon: &str, label: &str) -> gtk4::Button {
    let content = adw::ButtonContent::builder().icon_name(icon).label(label).build();
    gtk4::Button::builder().child(&content).build()
}

/// Multi-line text field in a card. `name` is for screen readers, as the
/// heading above is not tied to it.
pub fn text_area(name: &str, height: i32) -> (gtk4::Widget, gtk4::TextBuffer) {
    let view = gtk4::TextView::builder()
        .wrap_mode(gtk4::WrapMode::WordChar)
        .accepts_tab(false)
        .top_margin(12)
        .bottom_margin(12)
        .left_margin(12)
        .right_margin(12)
        .build();
    view.update_property(&[gtk4::accessible::Property::Label(name)]);
    view.add_css_class("card-text");
    let scroll = gtk4::ScrolledWindow::builder()
        .min_content_height(height)
        .max_content_height(height * 2)
        .propagate_natural_height(true)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .child(&view)
        .build();
    scroll.add_css_class("card");
    scroll.set_overflow(gtk4::Overflow::Hidden);
    (scroll.upcast(), view.buffer())
}

pub fn buffer_text(b: &gtk4::TextBuffer) -> String {
    b.text(&b.start_iter(), &b.end_iter(), false).to_string()
}

pub fn switch_row(title: &str, subtitle: &str) -> adw::SwitchRow {
    adw::SwitchRow::builder().title(title).subtitle(subtitle).build()
}

pub fn combo_row(title: &str, subtitle: &str) -> adw::ComboRow {
    adw::ComboRow::builder().title(title).subtitle(subtitle).build()
}

pub fn spin_row(title: &str, subtitle: &str, range: std::ops::RangeInclusive<f64>, step: f64, digits: u32) -> adw::SpinRow {
    let adjustment = gtk4::Adjustment::new(*range.start(), *range.start(), *range.end(), step, step * 10.0, 0.0);
    adw::SpinRow::builder().title(title).subtitle(subtitle).digits(digits).adjustment(&adjustment).build()
}

/// A row that says something needs attention, with a button to deal with it.
/// Hidden until given a text.
pub fn warning_row(button: &str, action: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder().use_markup(false).visible(false).build();
    let icon = gtk4::Image::from_icon_name("dialog-warning-symbolic");
    icon.add_css_class("warning");
    row.add_prefix(&icon);
    let b = gtk4::Button::builder().label(button).action_name(action).valign(gtk4::Align::Center).build();
    row.add_suffix(&b);
    row
}

pub fn set_warning(row: &adw::ActionRow, text: Option<&str>) {
    row.set_visible(text.is_some());
    row.set_title(text.unwrap_or_default());
}

pub fn now() -> i64 {
    gtk4::glib::real_time() / 1_000_000
}

/// A moment written out in full, in local time.
pub fn exact_time(ts: i64) -> String {
    gtk4::glib::DateTime::from_unix_local(ts)
        .and_then(|t| t.format("%-d %B %Y, %H:%M"))
        .map(|s| s.to_string())
        .unwrap_or_default()
}
