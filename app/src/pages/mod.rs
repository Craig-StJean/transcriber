pub mod delivery;
pub mod overlay;
pub mod polishing;
pub mod providers;
pub mod recording;
pub mod transcription;
pub mod vocabulary;

mod style_dialog;

use libadwaita as adw;
use adw::prelude::*;

pub fn page(groups: &[&adw::PreferencesGroup]) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::new();
    groups.iter().for_each(|g| page.add(*g));
    page
}

fn group(title: &str, description: &str) -> adw::PreferencesGroup {
    let g = adw::PreferencesGroup::builder().title(title).build();
    if !description.is_empty() {
        g.set_description(Some(description));
    }
    g
}
