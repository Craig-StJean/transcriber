use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gtk4::{gio, glib};
use gtk4::prelude::*;
use libadwaita as adw;
use transcriber_core::config::{self, Config};

use crate::{daemon, edit};

type Edit = Box<dyn Fn(&mut Config)>;
type OnHealth = Rc<dyn Fn(&Health)>;
/// Brings some widgets in line with the config.
pub type View = Box<dyn Fn(&Config)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    Good,
    /// `config.json` can't be understood. Nothing is written until it can.
    Broken(String),
    /// The last save failed; the changes are still held here.
    Unsaved(String),
}

/// The config as the window sees it, and the only way the window changes it.
///
/// Every widget records its change as an *edit* (a closure). On save the
/// queued edits are replayed onto a fresh read of `config.json`, so what was
/// changed elsewhere meanwhile (by the daemon, a Nix activation or an editor)
/// survives instead of being reverted by a stale copy.
#[derive(Clone)]
pub struct AutoSaver {
    inner: Rc<Inner>,
}

struct Inner {
    /// Edits are applied here at once, before the delayed write.
    config:    RefCell<Config>,
    pending:   RefCell<Vec<Edit>>,
    timer:     RefCell<Option<glib::SourceId>>,
    health:    RefCell<Health>,
    on_health: RefCell<Option<OnHealth>>,
    views:     RefCell<Vec<Rc<View>>>,
    /// Views are setting widgets, whose change handlers must not record that
    /// as an edit.
    syncing:   Cell<bool>,
    sync_due:  Cell<bool>,
    monitor:   RefCell<Option<gio::FileMonitor>>,
    toast:     adw::ToastOverlay,
}

fn read() -> Result<Config, String> {
    config::load().map_err(|e| {
        let text = std::fs::read_to_string(config::config_path()).unwrap_or_default();
        edit::diagnose(&text, &format!("{e:#}"))
    })
}

impl AutoSaver {
    pub fn new(toast: &adw::ToastOverlay) -> Self {
        let (cfg, health) = match read() {
            Ok(cfg) => (cfg, Health::Good),
            Err(e)  => (Config::default(), Health::Broken(e)),
        };
        let this = Self {
            inner: Rc::new(Inner {
                config:    RefCell::new(cfg),
                pending:   RefCell::default(),
                timer:     RefCell::default(),
                health:    RefCell::new(health),
                on_health: RefCell::default(),
                views:     RefCell::default(),
                syncing:   Cell::new(false),
                sync_due:  Cell::new(false),
                monitor:   RefCell::default(),
                toast:     toast.clone(),
            }),
        };
        this.watch();
        this
    }

    pub fn config(&self) -> Ref<'_, Config> {
        self.inner.config.borrow()
    }

    /// Keep widgets in line with the config, now and after every change.
    pub fn view(&self, f: impl Fn(&Config) + 'static) {
        let was = self.inner.syncing.replace(true);
        f(&self.config().clone());
        self.inner.syncing.set(was);
        self.inner.views.borrow_mut().push(Rc::new(Box::new(f)));
    }

    /// Called now and whenever saving starts or stops working.
    pub fn connect_health(&self, f: impl Fn(&Health) + 'static) {
        f(&self.health());
        *self.inner.on_health.borrow_mut() = Some(Rc::new(f));
    }

    pub fn health(&self) -> Health {
        self.inner.health.borrow().clone()
    }

    fn set_health(&self, health: Health) {
        if *self.inner.health.borrow() == health {
            return;
        }
        *self.inner.health.borrow_mut() = health.clone();
        let f = self.inner.on_health.borrow().clone();
        if let Some(f) = f {
            f(&health);
        }
    }

    fn is_broken(&self) -> bool {
        matches!(*self.inner.health.borrow(), Health::Broken(_))
    }

    /// Run every view, once the current handler is done. Something set in one
    /// place (a provider's name) shows in others.
    pub fn sync_soon(&self) {
        if self.inner.sync_due.replace(true) {
            return;
        }
        let this = self.clone();
        glib::idle_add_local_once(move || {
            this.inner.sync_due.set(false);
            let cfg = this.config().clone();
            let views = this.inner.views.borrow().clone();
            this.inner.syncing.set(true);
            views.iter().for_each(|v| v(&cfg));
            this.inner.syncing.set(false);
        });
    }

    /// Apply `f` now and save it shortly. `f` runs twice: on the copy here,
    /// and on a fresh read of the file.
    pub fn update(&self, f: impl Fn(&mut Config) + 'static) {
        if self.inner.syncing.get() || self.is_broken() {
            return;
        }
        f(&mut self.inner.config.borrow_mut());
        self.inner.pending.borrow_mut().push(Box::new(f));
        self.sync_soon();
        self.schedule();
    }

    fn schedule(&self) {
        self.cancel_timer();
        let this = self.clone();
        let id = glib::timeout_add_local_once(Duration::from_millis(300), move || {
            this.inner.timer.borrow_mut().take();
            this.save();
        });
        *self.inner.timer.borrow_mut() = Some(id);
    }

    fn cancel_timer(&self) {
        if let Some(id) = self.inner.timer.borrow_mut().take() {
            id.remove();
        }
    }

    /// Write what is pending and tell the daemon.
    pub fn save(&self) {
        self.cancel_timer();
        if self.write() {
            daemon::reload_config(&self.inner.toast);
        }
    }

    /// `save` for when the main loop is about to stop.
    pub fn save_and_wait(&self) {
        self.cancel_timer();
        if self.write() {
            let _ = daemon::call_now(|d| async move {
                // A daemon that isn't running reads the file when it starts.
                let bus = zbus::fdo::DBusProxy::new(d.inner().connection()).await?;
                if bus.name_has_owner(transcriber_core::dbus::SERVICE_NAME.try_into()?).await? {
                    d.reload_config().await?;
                }
                Ok(())
            });
        }
    }

    /// Whether something was written.
    fn write(&self) -> bool {
        if self.is_broken() || self.inner.pending.borrow().is_empty() {
            return false;
        }
        let edits = std::mem::take(&mut *self.inner.pending.borrow_mut());
        let result = if config::config_path().exists() {
            config::update(|cfg| edits.iter().for_each(|e| e(cfg)))
        } else {
            // Deleted while the window was open. This copy is then the best
            // there is; a fresh read would start from the defaults.
            let cfg = self.config().clone();
            config::save(&cfg).map(|()| cfg)
        };
        match result {
            Ok(fresh) => {
                *self.inner.config.borrow_mut() = fresh;
                self.sync_soon();
                self.set_health(Health::Good);
                true
            }
            Err(e) => {
                // Kept, so that nothing typed since the last good save is lost.
                *self.inner.pending.borrow_mut() = edits;
                self.set_health(match read() {
                    Err(why) => Health::Broken(why),
                    Ok(_)    => Health::Unsaved(format!("{e:#}")),
                });
                false
            }
        }
    }

    /// Read the file again, keeping edits that are not saved yet.
    pub fn reload(&self) {
        match read() {
            Ok(mut fresh) => {
                self.inner.pending.borrow().iter().for_each(|e| e(&mut fresh));
                let changed = *self.config() != fresh;
                if changed {
                    *self.inner.config.borrow_mut() = fresh;
                    self.sync_soon();
                }
                if self.is_broken() {
                    self.set_health(Health::Good);
                }
                if !self.inner.pending.borrow().is_empty() {
                    self.schedule();
                }
            }
            Err(e) => {
                self.cancel_timer();
                self.set_health(Health::Broken(e));
            }
        }
    }

    /// Put the unreadable file aside and begin with the defaults. Returns the
    /// name it was kept under.
    pub fn start_fresh(&self) -> Result<String, String> {
        let path = config::config_path();
        let backup = free_backup_path(&path);
        // The file probably holds API keys and is one typo from valid, so no
        // backup means no reset.
        std::fs::copy(&path, &backup).map_err(|e| format!("Couldn't back up config.json: {e}"))?;
        let private = std::os::unix::fs::PermissionsExt::from_mode(0o600);
        let _ = std::fs::set_permissions(&backup, private);
        config::save(&Config::default()).map_err(|e| format!("Couldn't write config.json: {e:#}"))?;
        self.inner.pending.borrow_mut().clear();
        self.reload();
        daemon::reload_config(&self.inner.toast);
        Ok(backup.file_name().unwrap_or_default().to_string_lossy().into_owned())
    }

    /// Follow changes made by others. Our own writes come through here too,
    /// and find nothing new.
    fn watch(&self) {
        let file = gio::File::for_path(config::config_path());
        let Ok(monitor) = file.monitor_file(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE) else {
            return;
        };
        let due = Rc::new(Cell::new(false));
        let weak = Rc::downgrade(&self.inner);
        monitor.connect_changed(move |_, _, _, _| {
            if due.replace(true) {
                return;
            }
            // A plain write arrives in several steps; let it finish.
            let (due, weak) = (due.clone(), weak.clone());
            glib::timeout_add_local_once(Duration::from_millis(150), move || {
                due.set(false);
                let Some(inner) = weak.upgrade() else { return };
                // Some editors delete the file and write it anew. Reading it
                // in between would create one with the defaults.
                if config::config_path().exists() {
                    AutoSaver { inner }.reload();
                }
            });
        });
        *self.inner.monitor.borrow_mut() = Some(monitor);
    }
}

fn free_backup_path(path: &std::path::Path) -> std::path::PathBuf {
    let first = path.with_extension("json.broken");
    std::iter::once(first)
        .chain((2..).map(|n| path.with_extension(format!("json.broken-{n}"))))
        .find(|p| !p.exists())
        .expect("names don't run out")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_earlier_backup_is_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("transcriber-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let first = free_backup_path(&path);
        assert_eq!(first.file_name().unwrap(), "config.json.broken");
        std::fs::write(&first, "").unwrap();
        assert_eq!(free_backup_path(&path).file_name().unwrap(), "config.json.broken-2");
        std::fs::remove_file(&first).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }
}
