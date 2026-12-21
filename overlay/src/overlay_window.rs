use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk4::prelude::*;
use gtk4::{glib, pango};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use crate::bus::read_config;
use crate::model::View;

const N_BARS: usize = 8;
const FADE_STEP_MS: u64 = 16; // ~60 fps
const FADE_DURATION_MS: f64 = 700.0;

const STYLE: &str = r#"
window {
    background: transparent;
}
.overlay-box {
    background-color: rgba(28, 28, 28, 0.88);
    border-radius: 10px;
    padding: 10px 18px;
    border: 1px solid rgba(255, 255, 255, 0.12);
}
.overlay-label {
    color: white;
    font-size: 15px;
    font-weight: bold;
}
.elapsed {
    margin-left: 10px;
    font-feature-settings: "tnum";
}
.vu-bar {
    background-color: #4CAF50;
    border-radius: 2px;
    min-width: 5px;
    min-height: 22px;
    margin: 0 2px;
}
"#;

struct Inner {
    window:     gtk4::ApplicationWindow,
    bars:       Vec<gtk4::Frame>,
    label:      gtk4::Label,
    bars_box:   gtk4::Box,
    /// Bumped whenever something new is shown, so that a fade or clock begun
    /// for what was there before knows to stop.
    generation: Cell<u32>,
    grabs:      Arc<AtomicBool>,
}

/// Cheap-to-clone handle to the overlay. GTK main thread only.
#[derive(Clone)]
pub struct OverlayWindow(Rc<Inner>);

/// `m:ss`.
fn clock(elapsed: Duration) -> String {
    let s = elapsed.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

impl OverlayWindow {
    /// `on_escape` runs when Escape is pressed while the overlay has the
    /// keyboard.
    pub fn new(app: &gtk4::Application, on_escape: impl Fn() + 'static) -> Self {
        let css = gtk4::CssProvider::new();
        css.load_from_string(STYLE);
        gtk4::style_context_add_provider_for_display(
            &gtk4::gdk::Display::default().expect("no GDK display"),
            &css,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        let window = gtk4::ApplicationWindow::builder().application(app).decorated(false).build();

        // Panics without wlr-layer-shell; main.rs checks for it first.
        window.init_layer_shell();
        window.set_layer(Layer::Overlay);
        window.set_namespace(Some("transcriber"));
        window.set_anchor(Edge::Bottom, true);
        window.set_margin(Edge::Bottom, 140);
        window.set_keyboard_mode(KeyboardMode::None);

        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk4::gdk::Key::Escape {
                on_escape();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(keys);

        let bars_box = gtk4::Box::builder().orientation(gtk4::Orientation::Horizontal).spacing(0).build();
        let bars: Vec<gtk4::Frame> = (0..N_BARS)
            .map(|_| {
                let bar = gtk4::Frame::new(None);
                bar.add_css_class("vu-bar");
                bar.set_opacity(0.24);
                bars_box.append(&bar);
                bar
            })
            .collect();

        let label = gtk4::Label::builder()
            .wrap(true)
            // Errors may hold a long URL, which has no spaces to break at.
            .wrap_mode(pango::WrapMode::WordChar)
            .max_width_chars(52)
            .lines(5)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        label.add_css_class("overlay-label");

        let outer = gtk4::Box::builder().orientation(gtk4::Orientation::Horizontal).build();
        outer.add_css_class("overlay-box");
        outer.append(&bars_box);
        outer.append(&label);

        window.set_child(Some(&outer));
        window.set_visible(false);

        Self(Rc::new(Inner { window, bars, label, bars_box, generation: Cell::new(0), grabs: Arc::default() }))
    }

    /// Whether the overlay may have the keyboard right now.
    pub fn grabs_keyboard(&self) -> Arc<AtomicBool> {
        self.0.grabs.clone()
    }

    pub fn show(&self, view: View) {
        match view {
            View::Level(level)              => self.set_level(level),
            View::Recording                 => self.show_recording(),
            View::Busy(label)               => {
                self.next();
                self.show_label(label);
            }
            View::Message { text, hold_ms } => {
                self.release_keyboard();
                self.next();
                self.show_label(&text);
                self.schedule_fade(hold_ms);
            }
            View::Hidden                    => {
                self.release_keyboard();
                self.next();
                self.schedule_fade(0);
            }
        }
    }

    /// Give the keyboard back, and return once the compositor knows.
    pub fn release_keyboard(&self) {
        if self.0.grabs.swap(false, Ordering::SeqCst) {
            self.0.window.set_keyboard_mode(KeyboardMode::None);
            // The mode only takes effect with the surface's next commit.
            self.0.window.queue_draw();
            WidgetExt::display(&self.0.window).sync();
        }
    }

    fn take_keyboard(&self) {
        // Read each time, so a change applies from the next recording.
        let mode = match read_config().overlay.keyboard_mode.as_str() {
            "exclusive" => KeyboardMode::Exclusive,
            "ondemand"  => KeyboardMode::OnDemand,
            _           => KeyboardMode::None,
        };
        self.0.grabs.store(mode != KeyboardMode::None, Ordering::SeqCst);
        self.0.window.set_keyboard_mode(mode);
    }

    /// Start showing something new; returns its generation.
    fn next(&self) -> u32 {
        let gen = self.0.generation.get().wrapping_add(1);
        self.0.generation.set(gen);
        gen
    }

    fn set_level(&self, level: f64) {
        let active = (level * N_BARS as f64).round() as usize;
        for (i, bar) in self.0.bars.iter().enumerate() {
            bar.set_opacity(if i < active { 1.0 } else { 0.24 });
        }
    }

    fn show_recording(&self) {
        let gen = self.next();
        let inner = &self.0;
        self.set_level(0.0);
        self.take_keyboard();
        inner.label.add_css_class("elapsed");
        inner.label.set_label(&clock(Duration::ZERO));
        inner.bars_box.set_visible(true);
        self.present();

        let weak = Rc::downgrade(inner);
        let start = Instant::now();
        glib::timeout_add_local(Duration::from_millis(200), move || match weak.upgrade() {
            Some(inner) if inner.generation.get() == gen => {
                inner.label.set_label(&clock(start.elapsed()));
                glib::ControlFlow::Continue
            }
            _ => glib::ControlFlow::Break,
        });
    }

    fn show_label(&self, text: &str) {
        let inner = &self.0;
        inner.label.remove_css_class("elapsed");
        inner.label.set_label(text);
        inner.bars_box.set_visible(false);
        self.present();
    }

    fn present(&self) {
        let window = &self.0.window;
        window.set_opacity(1.0);
        // Otherwise the surface keeps the size of the longest message so far.
        window.set_default_size(-1, -1);
        window.set_visible(true);
        // Clicks go through, unless a click is how the overlay gets the
        // keyboard.
        if let Some(surface) = window.surface() {
            let region = (!self.0.grabs.load(Ordering::SeqCst)).then(gtk4::cairo::Region::create);
            surface.set_input_region(region.as_ref());
        }
    }

    /// Schedule a fade-out that starts after `delay_ms` milliseconds.
    fn schedule_fade(&self, delay_ms: u32) {
        let this = self.clone();
        let gen = self.0.generation.get();
        glib::timeout_add_local_once(Duration::from_millis(delay_ms as u64), move || {
            if this.0.generation.get() == gen {
                this.start_fade(gen);
            }
        });
    }

    fn start_fade(&self, gen: u32) {
        let weak = Rc::downgrade(&self.0);
        let start = Instant::now();
        glib::timeout_add_local(Duration::from_millis(FADE_STEP_MS), move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            // Superseded by a newer show — stop.
            if inner.generation.get() != gen {
                return glib::ControlFlow::Break;
            }
            let elapsed = start.elapsed().as_millis() as f64;
            let opacity = 1.0 - (elapsed / FADE_DURATION_MS).clamp(0.0, 1.0);
            inner.window.set_opacity(opacity);
            if opacity <= 0.0 {
                inner.window.set_visible(false);
                inner.window.set_opacity(1.0); // reset for next show
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_time() {
        assert_eq!(clock(Duration::from_millis(7900)), "0:07");
        assert_eq!(clock(Duration::from_secs(605)), "10:05");
    }
}
