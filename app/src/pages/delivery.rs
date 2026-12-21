use libadwaita as adw;
use adw::prelude::*;
use transcriber_core::config::DeliveryMode;

use super::{group, page};
use crate::saver::AutoSaver;
use crate::{bind, ui};

const MODES: [(DeliveryMode, &str, &str); 3] = [
    (DeliveryMode::Clipboard, "Copy",  "The text goes to the clipboard, and you paste it yourself"),
    (DeliveryMode::Paste,     "Paste", "The text is pasted into the window for you"),
    (DeliveryMode::Type,      "Type",  "The text is typed key by key, for apps that don't accept pasting"),
];

pub fn build(saver: &AutoSaver) -> adw::PreferencesPage {
    let modes = group("When the text is ready", "");
    let mut first: Option<gtk4::CheckButton> = None;
    for (mode, title, subtitle) in MODES {
        let check = gtk4::CheckButton::builder().valign(gtk4::Align::Center).build();
        check.set_group(first.as_ref());
        first.get_or_insert_with(|| check.clone());
        let row = adw::ActionRow::builder().title(title).subtitle(subtitle).activatable_widget(&check).build();
        row.add_prefix(&check);
        modes.add(&row);
        check.connect_toggled({
            let saver = saver.clone();
            move |b| {
                if b.is_active() {
                    saver.update(move |c| c.delivery.mode = mode);
                }
            }
        });
        saver.view(move |c| {
            if c.delivery.mode == mode {
                check.set_active(true);
            }
        });
    }

    let options = group("Options", "");
    let start_window = ui::switch_row(
        "Return to the starting window",
        "Deliver to the window you were in when recording began, even if you have switched since",
    );
    saver.view(bind::switch(
        saver,
        &start_window,
        |c| c.delivery.to_start_window,
        |c, v| c.delivery.to_start_window = v,
    ));
    let restore = ui::switch_row("Restore the clipboard", "Put back what was copied before");
    saver.view(bind::switch(
        saver,
        &restore,
        |c| c.delivery.restore_clipboard,
        |c, v| c.delivery.restore_clipboard = v,
    ));
    let newlines = ui::switch_row(
        "Type line breaks",
        "Presses Enter for each one, which can run a command in a terminal or send a message in a chat. \
         Off types a space instead.",
    );
    saver.view(bind::switch(saver, &newlines, |c| c.delivery.type_newlines, |c, v| c.delivery.type_newlines = v));

    let shift = adw::ExpanderRow::builder()
        .title("Apps that paste with Ctrl+Shift+V")
        .subtitle("Common terminals are known already")
        .build();
    let apps = adw::EntryRow::builder().title("More apps, separated by commas").build();
    saver.view(bind::app_list(
        saver,
        &apps,
        |c| c.delivery.shift_paste_apps.clone(),
        |c, v| c.delivery.shift_paste_apps = v,
    ));
    shift.add_row(&apps);
    let help = adw::ActionRow::builder()
        .subtitle("Use the window class, for example “org.example.Terminal”. * stands for anything.")
        .build();
    shift.add_row(&help);

    options.add(&start_window);
    options.add(&restore);
    options.add(&shift);
    options.add(&newlines);

    let live = adw::ActionRow::builder()
        .title("Typed as you speak")
        .subtitle("The transcription provider streams and polishing is off, so words appear while you talk")
        .build();
    live.add_prefix(&gtk4::Image::from_icon_name("dialog-information-symbolic"));
    options.add(&live);

    saver.view({
        let options = options.clone();
        move |c| {
            let mode = c.delivery.mode;
            options.set_visible(mode != DeliveryMode::Clipboard);
            restore.set_visible(mode == DeliveryMode::Paste);
            shift.set_visible(mode == DeliveryMode::Paste);
            newlines.set_visible(mode == DeliveryMode::Type);
            live.set_visible(c.types_live());
        }
    });
    page(&[&modes, &options])
}
