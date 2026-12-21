use std::cell::RefCell;
use std::rc::Rc;

use gtk4::glib;
use libadwaita as adw;
use adw::prelude::*;

use super::{group, page};
use crate::saver::AutoSaver;
use crate::{bind, daemon, ui};

pub struct RecordingPage {
    pub page:    adw::PreferencesPage,
    /// Ask for the microphones again; they come and go.
    pub refresh: Rc<dyn Fn()>,
}

/// Choices for the microphone as (value, label). `present` is `None` while
/// the daemon hasn't said, when nothing can be called unavailable.
fn microphones(present: Option<&[String]>, current: Option<&str>) -> Vec<(String, String)> {
    let mut out = vec![(String::new(), "System default".to_string())];
    out.extend(present.unwrap_or_default().iter().map(|m| (m.clone(), m.clone())));
    if let Some(current) = current.filter(|c| !c.is_empty() && !out.iter().any(|(v, _)| v == c)) {
        let label = if present.is_some() { format!("{current} (unavailable)") } else { current.to_string() };
        out.push((current.to_string(), label));
    }
    out
}

pub fn build(saver: &AutoSaver) -> RecordingPage {
    let input = group("Input", "");
    let present: Rc<RefCell<Option<Vec<String>>>> = Rc::default();
    let mic = ui::combo_row("Microphone", "");
    saver.view(bind::choice(
        saver,
        &mic,
        {
            let present = present.clone();
            move |c| microphones(present.borrow().as_deref(), c.recording.microphone.as_deref())
        },
        |c| c.recording.microphone.clone().unwrap_or_default(),
        |c, v| c.recording.microphone = (!v.is_empty()).then(|| v.to_string()),
    ));
    let cues = ui::switch_row("Sounds", "Play a sound on start and finish");
    saver.view(bind::switch(saver, &cues, |c| c.recording.cues, |c, v| c.recording.cues = v));
    input.add(&mic);
    input.add(&cues);

    let stopping = group("Stopping", "");
    let auto = adw::ExpanderRow::builder()
        .title("Stop when you pause")
        .show_enable_switch(true)
        .build();
    saver.view(bind::expander(saver, &auto, |c| c.recording.auto_stop, |c, v| c.recording.auto_stop = v));
    let pause = ui::spin_row("Length of the pause", "Seconds of silence", 0.5..=60.0, 0.5, 1);
    saver.view(bind::spin(saver, &pause, |c| c.recording.auto_stop_secs, |c, v| c.recording.auto_stop_secs = v));
    auto.add_row(&pause);
    saver.view({
        let auto = auto.clone();
        move |c| {
            auto.set_subtitle(&match c.recording.auto_stop {
                true  => format!("After {} s of silence", c.recording.auto_stop_secs),
                false => "Off: recording goes on until you stop it".into(),
            })
        }
    });
    let max = ui::spin_row("Longest recording", "Minutes; 0 for no limit", 0.0..=240.0, 1.0, 0);
    saver.view({
        let max = max.clone();
        // Before the value is set, so that 90 s isn't rounded to 2 min.
        move |c| max.set_digits(if c.recording.max_secs % 60 == 0 { 0 } else { 2 })
    });
    saver.view(bind::spin(
        saver,
        &max,
        |c| c.recording.max_secs as f64 / 60.0,
        |c, v| c.recording.max_secs = (v * 60.0).round() as u32,
    ));
    stopping.add(&auto);
    stopping.add(&max);

    let page = page(&[&input, &stopping, &history_group(saver)]);
    let refresh = Rc::new({
        let saver = saver.clone();
        move || {
            let (saver, present) = (saver.clone(), present.clone());
            glib::spawn_future_local(async move {
                let found = daemon::call(daemon::SHORT, |d| async move { d.list_microphones().await }).await;
                *present.borrow_mut() = found.ok();
                saver.sync_soon();
            });
        }
    });
    RecordingPage { page, refresh }
}

fn history_group(saver: &AutoSaver) -> adw::PreferencesGroup {
    let group = group("History", "Transcripts and recordings are kept on this computer only");
    let keep = adw::ExpanderRow::builder().title("Keep history").show_enable_switch(true).build();
    saver.view(bind::expander(saver, &keep, |c| c.history.enabled, |c, v| c.history.enabled = v));

    let entries = ui::spin_row("Entries", "0 for no limit", 0.0..=100_000.0, 50.0, 0);
    saver.view(bind::spin(saver, &entries, |c| c.history.max_entries.into(), |c, v| c.history.max_entries = v as u32));
    let days = ui::spin_row("Days", "0 for no limit", 0.0..=3650.0, 1.0, 0);
    saver.view(bind::spin(saver, &days, |c| c.history.max_age_days.into(), |c, v| c.history.max_age_days = v as u32));
    let size = ui::spin_row("Megabytes", "0 for no limit", 0.0..=1_000_000.0, 100.0, 0);
    saver.view(bind::spin(saver, &size, |c| c.history.max_mb.into(), |c, v| c.history.max_mb = v as u32));
    keep.add_row(&entries);
    keep.add_row(&days);
    keep.add_row(&size);

    saver.view({
        let keep = keep.clone();
        move |c| keep.set_subtitle(&history_summary(&c.history))
    });
    group.add(&keep);
    group
}

fn history_summary(h: &transcriber_core::config::History) -> String {
    use crate::format::{join_and, plural};
    if !h.enabled {
        return "Off: only the last failed or cancelled recording is kept, for an hour".into();
    }
    let mut limits = Vec::new();
    if h.max_entries > 0 {
        limits.push(plural(h.max_entries as usize, "entry", "entries"));
    }
    if h.max_age_days > 0 {
        limits.push(plural(h.max_age_days as usize, "day", "days"));
    }
    if h.max_mb > 0 {
        limits.push(format!("{} MB", h.max_mb));
    }
    match limits.as_slice() {
        []    => "Everything is kept".into(),
        [one] => format!("The oldest are deleted beyond {one}"),
        more  => {
            let more: Vec<&str> = more.iter().map(String::as_str).collect();
            format!("The oldest are deleted beyond {}, whichever comes first", join_and(&more))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use transcriber_core::config::History;

    #[test]
    fn a_missing_microphone_stays_selected() {
        let present = ["Built-in".to_string()];
        let labels = |p: Option<&[String]>, c| microphones(p, c).into_iter().map(|(_, l)| l).collect::<Vec<_>>();
        assert_eq!(labels(Some(&present), Some("Built-in")), ["System default", "Built-in"]);
        assert_eq!(labels(Some(&present), Some("Blue Yeti")), ["System default", "Built-in", "Blue Yeti (unavailable)"]);
        assert_eq!(labels(None, Some("Blue Yeti")), ["System default", "Blue Yeti"], "nobody has looked yet");
        assert_eq!(labels(None, None), ["System default"]);
    }

    #[test]
    fn history_limits_in_words() {
        let mut h = History { max_entries: 500, ..History::default() };
        assert_eq!(history_summary(&h), "The oldest are deleted beyond 500 entries");
        h.max_age_days = 30;
        assert_eq!(history_summary(&h), "The oldest are deleted beyond 500 entries and 30 days, whichever comes first");
        (h.max_entries, h.max_age_days) = (0, 0);
        assert_eq!(history_summary(&h), "Everything is kept");
    }
}
