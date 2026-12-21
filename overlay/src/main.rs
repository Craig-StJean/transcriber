//! On-screen meter, hotkeys and text delivery for Hyprland, Sway and KDE.
//!
//! Three threads: GTK draws; `bus` follows the daemon; `delivery` puts text
//! into windows, which means waiting for other apps.

mod bus;
mod clipboard;
mod compositor;
mod delivery;
mod hotkeys;
mod keymap;
mod keys;
mod model;
mod overlay_window;

#[cfg(test)]
#[path = "../../cli/tests/fake/mod.rs"]
mod fake;

use gtk4::glib;
use gtk4::prelude::*;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc as blocking, Arc};
use std::time::Duration;

use bus::{Bus, Inbox};
use compositor::Compositor;
use delivery::{Deliverer, Timing};
use model::Job;
use overlay_window::OverlayWindow;

fn main() -> glib::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let app = gtk4::Application::builder().application_id("org.transcriber.Overlay").build();
    if let Err(e) = app.register(None::<&gtk4::gio::Cancellable>) {
        tracing::error!("could not register on the session bus: {e}");
        return glib::ExitCode::FAILURE;
    }
    // Two overlays would both paste.
    if app.is_remote() {
        tracing::info!("the overlay is already running");
        return glib::ExitCode::SUCCESS;
    }

    // A second launch activates this instance again.
    let activated = Cell::new(false);
    app.connect_activate(move |app| {
        if activated.replace(true) {
            return;
        }
        // Status 0, so a `Restart=on-failure` unit enabled on GNOME doesn't
        // loop.
        if !gtk4_layer_shell::is_supported() {
            tracing::error!(
                "this desktop has no layer shell, which the overlay needs (Hyprland, Sway and KDE Plasma have it). \
                 On GNOME, use the Transcriber extension instead."
            );
            app.quit();
            return;
        }
        start(app);
    });
    app.run()
}

fn start(app: &gtk4::Application) {
    let (views, view_rx) = async_channel::unbounded();
    let (jobs, job_rx) = blocking::channel();
    let (inbox, inbox_rx) = tokio::sync::mpsc::unbounded_channel();
    let (release_tx, release_rx) = async_channel::unbounded::<blocking::Sender<()>>();
    let desk = compositor::detect();
    if desk.is_none() {
        tracing::info!("can't tell windows apart on this desktop; text goes to whichever has focus");
    }

    let window = OverlayWindow::new(app, {
        let inbox = inbox.clone();
        move || { let _ = inbox.send(Inbox::Cancel); }
    });
    let grabs = window.grabs_keyboard();

    let bus = Bus { views, jobs, desk: desk.clone() };
    std::thread::Builder::new()
        .name("bus".into())
        .spawn(move || {
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            rt.block_on(bus.run(inbox_rx));
        })
        .expect("could not start a thread");
    std::thread::Builder::new()
        .name("delivery".into())
        .spawn(move || deliver(&job_rx, &inbox, desk, &grabs, &release_tx))
        .expect("could not start a thread");

    glib::MainContext::default().spawn_local(glib::clone!(
        #[strong] window,
        async move {
            while let Ok(done) = release_rx.recv().await {
                window.release_keyboard();
                let _ = done.send(());
            }
        }
    ));
    glib::MainContext::default().spawn_local(async move {
        while let Ok(view) = view_rx.recv().await {
            window.show(view);
        }
    });
}

fn deliver(
    jobs: &blocking::Receiver<Job>, inbox: &tokio::sync::mpsc::UnboundedSender<Inbox>,
    desk: Option<Arc<dyn Compositor>>, grabs: &AtomicBool, release: &async_channel::Sender<blocking::Sender<()>>,
) {
    let mut deliverer =
        Deliverer::new(desk, clipboard::Reconnecting::default(), keys::VirtualKeyboard, Timing::default());
    while let Ok(job) = jobs.recv() {
        // With the keyboard, the overlay would paste into itself.
        if grabs.load(Ordering::SeqCst) {
            let (done, is_done) = blocking::channel();
            if release.try_send(done).is_ok() && is_done.recv_timeout(Duration::from_millis(500)).is_ok() {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        match job {
            Job::Chunk { session, text, start } => deliverer.chunk(session, &text, &start),
            Job::Final { session, text, plan, start } => {
                deliverer.deliver(session, &text, &plan, &start, |report| {
                    tracing::info!("{}", report.message());
                    let _ = inbox.send(Inbox::Delivered(session, report));
                });
            }
        }
    }
}
