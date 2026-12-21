//! Editing one per-app polishing style.

use std::collections::BTreeSet;
use std::rc::Rc;

use gtk4::glib;
use libadwaita as adw;
use adw::prelude::*;
use transcriber_core::config::Style;

use super::group;
use crate::history::entry;
use crate::saver::AutoSaver;
use crate::{daemon, edit, format, ui};

/// Edit `old`, or a new style.
pub fn open(parent: &impl IsA<gtk4::Widget>, saver: &AutoSaver, toast: &adw::ToastOverlay, old: Option<Style>) {
    let style = old.clone().unwrap_or_default();

    let apps_group = group("Apps", "Window classes, separated by commas. * stands for anything: *mail*");
    let apps = adw::EntryRow::builder().title("Apps").text(style.apps.join(", ")).build();
    apps_group.add(&apps);
    let recent = adw::WrapBox::builder().child_spacing(6).line_spacing(6).margin_top(12).build();
    apps_group.add(&recent);
    fill_recent(&recent, &apps);

    let how = group("Style", "");
    let polish = ui::switch_row("Polish", "Off delivers the text as transcribed");
    polish.set_active(style.polish);
    how.add(&polish);

    let extra = group("Extra instructions", "Added to the prompt, for example “Write in a friendly tone”");
    let (area, buffer) = ui::text_area("Extra instructions", 90);
    buffer.set_text(&style.instructions);
    extra.add(&area);
    polish.bind_property("active", &extra, "visible").sync_create().build();

    let page = super::page(&[&apps_group, &how, &extra]);
    let dialog = adw::Dialog::builder()
        .title(if old.is_some() { "Edit style" } else { "Add style" })
        .content_width(480)
        .content_height(560)
        .build();

    if let Some(old) = &old {
        let remove = adw::ButtonRow::builder().title("Remove style").build();
        remove.add_css_class("destructive-action");
        remove.connect_activated({
            let (saver, toast, dialog, old) = (saver.clone(), toast.clone(), dialog.clone(), old.clone());
            move |_| {
                let before = saver.config().polish.styles.clone();
                let gone = old.clone();
                saver.update(move |c| edit::remove_style(&mut c.polish.styles, &gone));
                dialog.close();
                let saver = saver.clone();
                let undo = move || {
                    let before = before.clone();
                    saver.update(move |c| c.polish.styles = before.clone());
                };
                ui::undo_toast(&toast, "Style removed", undo, || {});
            }
        });
        let g = adw::PreferencesGroup::new();
        g.add(&remove);
        page.add(&g);
    }

    let save = gtk4::Button::builder().label(if old.is_some() { "Save" } else { "Add" }).build();
    save.add_css_class("suggested-action");
    let check = {
        let save = save.clone();
        move |apps: &adw::EntryRow| save.set_sensitive(!edit::split_apps(&apps.text()).is_empty())
    };
    check(&apps);
    apps.connect_changed(check);
    save.connect_clicked({
        let (saver, dialog, apps) = (saver.clone(), dialog.clone(), apps.clone());
        move |_| {
            let new = Style {
                apps:         edit::split_apps(&apps.text()),
                polish:       polish.is_active(),
                instructions: ui::buffer_text(&buffer).trim().to_string(),
            };
            let old = old.clone();
            saver.update(move |c| edit::replace_style(&mut c.polish.styles, old.as_ref(), new.clone()));
            dialog.close();
        }
    });
    let cancel = gtk4::Button::builder().label("Cancel").build();
    cancel.connect_clicked({
        let dialog = dialog.clone();
        move |_| {
            dialog.close();
        }
    });

    let header = adw::HeaderBar::builder().show_start_title_buttons(false).show_end_title_buttons(false).build();
    header.pack_start(&cancel);
    header.pack_end(&save);
    let view = adw::ToolbarView::builder().content(&page).build();
    view.add_top_bar(&header);
    dialog.set_child(Some(&view));
    dialog.set_focus(Some(&apps));
    dialog.present(Some(parent));
}

/// Offer the apps dictated into lately: few people know their windows'
/// classes.
fn fill_recent(recent: &adw::WrapBox, apps: &adw::EntryRow) {
    recent.set_visible(false);
    let (recent, apps) = (recent.clone(), apps.clone());
    glib::spawn_future_local(async move {
        let Ok(json) = daemon::call(daemon::SHORT, |d| async move { d.query_history("", 100, 0).await }).await else {
            return;
        };
        let known: BTreeSet<String> = entry::parse(&json).unwrap_or_default().into_iter().filter_map(|e| e.app).collect();
        let buttons: Rc<Vec<(String, gtk4::Button)>> = Rc::new(
            known
                .into_iter()
                .filter(|class| !class.is_empty())
                .take(12)
                .map(|class| {
                    let b = ui::labelled_button("list-add-symbolic", &format::app_name(&class));
                    b.set_tooltip_text(Some(&format!("Add {class}")));
                    (class, b)
                })
                .collect(),
        );
        for (class, b) in buttons.iter() {
            let (class, apps) = (class.clone(), apps.clone());
            b.connect_clicked(move |_| {
                let mut list = edit::split_apps(&apps.text());
                list.push(class.clone());
                apps.set_text(&list.join(", "));
            });
            recent.append(b);
        }
        let update = move |apps: &adw::EntryRow| {
            let chosen = edit::split_apps(&apps.text());
            let mut left = false;
            for (class, b) in buttons.iter() {
                let show = !chosen.contains(class);
                b.set_visible(show);
                left |= show;
            }
            recent.set_visible(left);
        };
        update(&apps);
        apps.connect_changed(update);
    });
}
