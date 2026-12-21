use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::{gio, glib};
use libadwaita as adw;
use adw::prelude::*;
use transcriber_core::config::{self, Config, Kind, Provider};

use super::{group, page};
use crate::edit::{self, Standing};
use crate::saver::{AutoSaver, View};
use crate::{bind, format, ui};

pub fn build(saver: &AutoSaver, toast: &adw::ToastOverlay) -> adw::PreferencesPage {
    let list = group("", "Services that transcribe or polish. Each needs setting up only once.");
    let rows: Rc<RefCell<Vec<ProviderRow>>> = Rc::default();
    saver.view({
        let (saver, toast, list, rows) = (saver.clone(), toast.clone(), list.clone(), rows.clone());
        move |c| {
            let mut rows = rows.borrow_mut();
            let wanted: Vec<(String, Kind)> =
                edit::provider_ids(c).into_iter().map(|id| (id.clone(), c.providers[&id].kind)).collect();
            if !rows.iter().map(|r| (&r.id, r.kind)).eq(wanted.iter().map(|(id, k)| (id, *k))) {
                // Rows are kept where possible: one may be open, with the
                // cursor in it.
                let same = rows.iter().zip(&wanted).take_while(|(r, (id, k))| r.id == *id && r.kind == *k).count();
                for old in rows.drain(same..) {
                    list.remove(&old.row);
                }
                for (id, _) in &wanted[same..] {
                    let row = ProviderRow::new(&saver, &toast, id, &c.providers[id]);
                    list.add(&row.row);
                    rows.push(row);
                }
            }
            rows.iter().for_each(|r| r.views.iter().for_each(|v| v(c)));
        }
    });

    let more = group("", "");
    let add = adw::ButtonRow::builder().title("Add provider…").start_icon_name("list-add-symbolic").build();
    add.connect_activated({
        let saver = saver.clone();
        move |b| add_dialog(b, &saver, &rows)
    });
    more.add(&add);
    page(&[&list, &more])
}

struct ProviderRow {
    id:    String,
    kind:  Kind,
    row:   adw::ExpanderRow,
    views: Vec<View>,
}

/// An edit of provider `id`, which does nothing if it has been removed since.
fn on(id: &str, f: impl Fn(&mut Provider, &str) + 'static) -> impl Fn(&mut Config, &str) + 'static {
    let id = id.to_string();
    move |c, v| {
        if let Some(p) = c.providers.get_mut(&id) {
            f(p, v);
        }
    }
}

fn of(id: &str, f: fn(&Provider) -> &str) -> impl Fn(&Config) -> String + 'static {
    let id = id.to_string();
    move |c| c.providers.get(&id).map(|p| f(p).to_string()).unwrap_or_default()
}

impl ProviderRow {
    fn new(saver: &AutoSaver, toast: &adw::ToastOverlay, id: &str, p: &Provider) -> Self {
        let kind = p.kind;
        let row = adw::ExpanderRow::builder().use_markup(false).build();
        let icon = gtk4::Image::new();
        row.add_prefix(&icon);
        let mut views: Vec<View> = Vec::new();

        if kind == Kind::Openai || !edit::is_builtin(id) {
            let name = adw::EntryRow::builder().title("Name").build();
            views.push(bind::entry(saver, &name, of(id, |p| &p.name), on(id, |p, v| p.name = v.into())));
            row.add_row(&name);
        }
        if kind == Kind::Openai {
            add_url_rows(saver, id, &row, &mut views);
        }
        if kind != Kind::WhisperCpp {
            add_key_rows(saver, toast, id, &row, &mut views);
        }
        if kind.transcribes() {
            let title = if kind.polishes() { "Transcription model" } else { "Model" };
            let model = adw::EntryRow::builder().title(title).build();
            views.push(bind::entry(
                saver,
                &model,
                of(id, |p| &p.transcribe_model),
                on(id, |p, v| p.transcribe_model = v.into()),
            ));
            row.add_row(&model);
        }
        if kind.polishes() {
            let title = if kind.transcribes() { "Polishing model" } else { "Model" };
            let model = adw::EntryRow::builder().title(title).build();
            views.push(bind::entry(saver, &model, of(id, |p| &p.polish_model), on(id, |p, v| p.polish_model = v.into())));
            row.add_row(&model);
        }
        if kind == Kind::WhisperCpp {
            let file = adw::ActionRow::builder().title("Model file").use_markup(false).subtitle_selectable(true).build();
            file.add_css_class("property");
            row.add_row(&file);
            let id = id.to_string();
            views.push(Box::new(move |c| {
                let model = c.providers.get(&id).map(|p| p.transcribe_model.trim().to_string()).unwrap_or_default();
                let path = edit::offline_model_path(&model, &config::data_dir());
                file.set_subtitle(&match (model.is_empty(), path.exists()) {
                    (true, _) => "Enter a model name, for example base.en, or the path of a file".into(),
                    (_, true) => path.display().to_string(),
                    _         => format!("Not found: {}", path.display()),
                });
            }));
        }
        if !edit::is_builtin(id) {
            row.add_row(&remove_button(saver, toast, id));
        }

        views.push({
            let (row, id) = (row.clone(), id.to_string());
            Box::new(move |c| {
                let Some(p) = c.providers.get(&id) else { return };
                let (standing, summary) = edit::provider_summary(c, &id);
                row.set_title(&p.label(&id));
                row.set_subtitle(&summary);
                let (name, class) = match standing {
                    Standing::InUse   => ("object-select-symbolic", "success"),
                    Standing::Trouble => ("dialog-warning-symbolic", "warning"),
                    Standing::Unused  => ("network-server-symbolic", "dim-label"),
                };
                icon.set_icon_name(Some(name));
                icon.set_css_classes(&[class]);
            })
        });
        Self { id: id.to_string(), kind, row, views }
    }
}

fn add_url_rows(saver: &AutoSaver, id: &str, row: &adw::ExpanderRow, views: &mut Vec<View>) {
    let url = adw::EntryRow::builder().title("Server URL").input_purpose(gtk4::InputPurpose::Url).build();
    show_url_problems(&url);
    views.push(bind::entry(saver, &url, of(id, |p| &p.url), on(id, |p, v| p.url = v.into())));
    row.add_row(&url);

    let exact = ui::switch_row("Use the URL as it is", "For servers without the usual /audio/transcriptions path");
    let (get_id, set_id) = (id.to_string(), id.to_string());
    views.push(bind::switch(
        saver,
        &exact,
        move |c| c.providers.get(&get_id).is_some_and(|p| p.exact_url),
        move |c, v| {
            if let Some(p) = c.providers.get_mut(&set_id) {
                p.exact_url = v;
            }
        },
    ));
    row.add_row(&exact);
}

fn show_url_problems(url: &adw::EntryRow) {
    let warning = gtk4::Image::from_icon_name("dialog-warning-symbolic");
    warning.set_visible(false);
    url.add_suffix(&warning);
    url.connect_changed(move |url| {
        let problem = edit::url_problem(&url.text());
        warning.set_visible(problem.is_some());
        warning.set_tooltip_text(problem);
        match problem {
            Some(p) => {
                url.add_css_class("warning");
                url.update_property(&[gtk4::accessible::Property::Description(p)]);
            }
            None => {
                url.remove_css_class("warning");
                url.reset_property(gtk4::AccessibleProperty::Description);
            }
        }
    });
}

/// The key is either typed here or read from a file, and only the fields for
/// one of the two are shown. A key from a file is never displayed.
fn add_key_rows(saver: &AutoSaver, toast: &adw::ToastOverlay, id: &str, row: &adw::ExpanderRow, views: &mut Vec<View>) {
    let key = adw::PasswordEntryRow::builder().title("API key").build();
    views.push(bind::entry(saver, &key, of(id, |p| &p.api_key), on(id, |p, v| p.api_key = v.into())));
    let use_file = ui::icon_button("document-open-symbolic", "Read the key from a file instead");
    key.add_suffix(&use_file);

    let file = adw::EntryRow::builder().title("File with the API key").build();
    views.push(bind::entry(saver, &file, of(id, |p| &p.api_key_file), on(id, |p, v| p.api_key_file = v.into())));
    let browse = ui::icon_button("document-open-symbolic", "Choose a file");
    let use_key = ui::icon_button("edit-clear-symbolic", "Type the key instead");
    file.add_suffix(&browse);
    file.add_suffix(&use_key);
    row.add_row(&key);
    row.add_row(&file);

    // Chosen, but no path entered yet.
    let wants_file = Rc::new(Cell::new(false));
    let show = {
        let (key, file, wants_file) = (key.clone(), file.clone(), wants_file.clone());
        move || {
            let by_file = wants_file.get() || !file.text().trim().is_empty();
            file.set_visible(by_file);
            key.set_visible(!by_file);
        }
    };
    use_file.connect_clicked({
        let (show, wants_file, file) = (show.clone(), wants_file.clone(), file.clone());
        move |_| {
            wants_file.set(true);
            show();
            file.grab_focus();
        }
    });
    use_key.connect_clicked({
        let (show, wants_file, file, key) = (show.clone(), wants_file.clone(), file.clone(), key.clone());
        move |_| {
            wants_file.set(false);
            file.set_text("");
            show();
            key.grab_focus();
        }
    });
    // Emptying the field to type another path must not whisk it away.
    file.connect_changed({
        let wants_file = wants_file.clone();
        move |f| {
            if f.has_focus() || f.focus_child().is_some() {
                wants_file.set(true);
            }
        }
    });
    browse.connect_clicked({
        let (file, toast) = (file.clone(), toast.clone());
        move |b| {
            let dialog = gtk4::FileDialog::builder().title("File with the API key").build();
            let current = file.text();
            if !current.is_empty() {
                dialog.set_initial_file(Some(&gio::File::for_path(current.trim())));
            }
            let window = b.root().and_downcast::<gtk4::Window>();
            let (file, toast) = (file.clone(), toast.clone());
            glib::spawn_future_local(async move {
                match dialog.open_future(window.as_ref()).await {
                    Ok(f) => match f.path() {
                        Some(p) => file.set_text(&p.to_string_lossy()),
                        None    => ui::toast(&toast, "Choose a file on this computer"),
                    },
                    Err(e) if e.matches(gtk4::DialogError::Dismissed) => {}
                    Err(e) => ui::toast(&toast, &format!("Couldn't open the file chooser: {e}. Type the path instead.")),
                }
            });
        }
    });
    views.push(Box::new(move |_| show()));
}

fn remove_button(saver: &AutoSaver, toast: &adw::ToastOverlay, id: &str) -> adw::ButtonRow {
    let remove = adw::ButtonRow::builder().title("Remove provider").build();
    remove.add_css_class("destructive-action");
    let (saver, toast, id) = (saver.clone(), toast.clone(), id.to_string());
    remove.connect_activated(move |_| {
        let Some(p) = saver.config().providers.get(&id).cloned() else { return };
        let name = p.label(&id);
        // Also when polishing is off: switching it on again would find its
        // provider gone.
        let (roles, polishes) = {
            let c = saver.config();
            (edit::roles(&c, &id), c.polish.provider == id)
        };
        if !roles.is_empty() || polishes {
            let what = if roles.is_empty() { "polishing".to_string() } else { format::join_and(&roles) };
            ui::toast(&toast, &format!("Choose another provider for {what} first"));
            return;
        }
        let gone = id.clone();
        saver.update(move |c| drop(c.providers.remove(&gone)));
        let (saver, id) = (saver.clone(), id.clone());
        let undo = move || {
            let (id, p) = (id.clone(), p.clone());
            saver.update(move |c| drop(c.providers.insert(id.clone(), p.clone())));
        };
        ui::undo_toast(&toast, &format!("{name} removed"), undo, || {});
    });
    remove
}

fn add_dialog(parent: &adw::ButtonRow, saver: &AutoSaver, rows: &Rc<RefCell<Vec<ProviderRow>>>) {
    let dialog = adw::AlertDialog::builder()
        .heading("Add provider")
        .body("Any server with an OpenAI-compatible API, on this computer or elsewhere")
        .build();
    let name = adw::EntryRow::builder().title("Name").activates_default(true).build();
    let url = adw::EntryRow::builder()
        .title("Server URL")
        .input_purpose(gtk4::InputPurpose::Url)
        .activates_default(true)
        .build();
    show_url_problems(&url);
    let fields = gtk4::ListBox::builder().selection_mode(gtk4::SelectionMode::None).css_classes(["boxed-list"]).build();
    fields.append(&name);
    fields.append(&url);
    let hint = gtk4::Label::builder().label("For example http://localhost:8000/v1").xalign(0.0).build();
    hint.add_css_class("caption");
    hint.add_css_class("dim-label");
    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    content.append(&fields);
    content.append(&hint);
    dialog.set_extra_child(Some(&content));
    dialog.add_responses(&[("cancel", "Cancel"), ("add", "Add")]);
    dialog.set_response_appearance("add", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("add"));
    dialog.set_close_response("cancel");

    let check = {
        let (dialog, name, url) = (dialog.clone(), name.clone(), url.clone());
        move || {
            let ok = !name.text().trim().is_empty()
                && !url.text().trim().is_empty()
                && edit::url_problem(&url.text()).is_none();
            dialog.set_response_enabled("add", ok);
        }
    };
    check();
    name.connect_changed({
        let check = check.clone();
        move |_| check()
    });
    url.connect_changed(move |_| check());

    dialog.connect_response(Some("add"), {
        let (saver, rows, name, url) = (saver.clone(), rows.clone(), name.clone(), url.clone());
        move |_, _| {
            let id = edit::new_provider_id(&saver.config(), &name.text());
            let p = Provider {
                name: name.text().trim().into(),
                url:  url.text().trim().into(),
                ..Provider::default()
            };
            let new = id.clone();
            saver.update(move |c| drop(c.providers.insert(new.clone(), p.clone())));
            // Unfold it, as a key and models are still to be entered.
            let rows = rows.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(50), move || {
                if let Some(r) = rows.borrow().iter().find(|r| r.id == id) {
                    r.row.set_expanded(true);
                }
            });
        }
    });
    dialog.set_focus(Some(&name));
    dialog.present(Some(parent));
}
