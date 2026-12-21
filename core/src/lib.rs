//! Everything the daemon and its clients agree on: the config format, provider
//! definitions, the session state machine, the event vocabulary and the rules
//! for delivering text. No audio, network, D-Bus or GUI code lives here; the
//! only I/O is reading and writing `config.json`.

pub mod config;
pub mod dbus;
pub mod delivery;
pub mod event;
pub mod session;
pub mod text;
pub mod vocabulary;
