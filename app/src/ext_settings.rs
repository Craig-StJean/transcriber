//! Desktop detection and the GNOME Shell extension's GSettings. The extension
//! is installed separately, so neither its schema nor any key is a given:
//! reading a key that isn't there would abort the program.

use std::path::PathBuf;

use gtk4::gio;
use gtk4::prelude::*;

pub const EXTENSION_ID: &str = "transcriber@local";
const SCHEMA_ID:        &str = "org.gnome.shell.extensions.transcriber";

/// True under GNOME Shell, where the extension provides the hotkey and the
/// meter. Elsewhere the overlay program does.
pub fn is_gnome() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.to_ascii_lowercase().contains("gnome"))
}

/// Where the extension is installed, for the user or the whole system.
pub fn extension_dir() -> Option<PathBuf> {
    let system = std::env::var_os("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    dirs::data_local_dir()
        .into_iter()
        .chain(std::env::split_paths(&system))
        .map(|d| d.join("gnome-shell/extensions").join(EXTENSION_ID))
        .find(|d| d.exists())
}

pub fn load() -> Option<gio::Settings> {
    let default = gio::SettingsSchemaSource::default();
    let own = extension_dir()
        .and_then(|d| gio::SettingsSchemaSource::from_directory(d.join("schemas"), default.as_ref(), false).ok());
    let schema = own.or(default)?.lookup(SCHEMA_ID, true)?;
    Some(gio::Settings::new_full(&schema, None::<&gio::SettingsBackend>, None))
}

fn has(s: &gio::Settings, key: &str, kind: &str) -> bool {
    s.settings_schema().is_some_and(|schema| schema.has_key(key) && schema.key(key).value_type().as_str() == kind)
}

/// Whether there is an on/off setting called `key`.
pub fn has_switch(s: &gio::Settings, key: &str) -> bool {
    has(s, key, "b")
}

/// First accelerator bound to `key`: `None` if there is no such setting,
/// empty if it is unbound.
pub fn accel(s: &gio::Settings, key: &str) -> Option<String> {
    has(s, key, "as").then(|| s.strv(key).first().map(|a| a.to_string()).unwrap_or_default())
}

/// The recording hotkey as a user would read it ("Super+'"), or `None` where
/// this app can't know it, as under a compositor that owns the binding.
pub fn recording_hotkey(ext: &Option<gio::Settings>) -> Option<String> {
    if !is_gnome() {
        return None;
    }
    let (key, mods) = gtk4::accelerator_parse(accel(ext.as_ref()?, "toggle-recording")?)?;
    Some(gtk4::accelerator_get_label(key, mods).to_string())
}
