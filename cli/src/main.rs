//! `transcriber`: the daemon from a terminal, a script or a key binding.

mod format;
mod models;
mod settings;
mod status;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use std::process::ExitCode;

use transcriber_client::{proxy, CallError, DaemonProxy};

const AFTER_HELP: &str = "\
Key bindings:
  Bind a key to `transcriber toggle` to start and stop with it. For push-to-talk,
  bind the press to `transcriber start` and the release to `transcriber stop`:

    Hyprland   bind  = SUPER, apostrophe, exec, transcriber start
               bindr = SUPER, apostrophe, exec, transcriber stop
    Sway       bindsym --no-repeat $mod+apostrophe exec transcriber start
               bindsym --release   $mod+apostrophe exec transcriber stop

Exit status:
  0  done
  1  it failed; the reason is on standard error
  2  wrong usage
  3  the daemon can't be reached";

#[derive(Parser)]
#[command(name = "transcriber", version, about = "Voice to text", after_help = AFTER_HELP)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start recording, or stop and transcribe
    Toggle,
    /// Start recording
    Start,
    /// Stop recording and transcribe
    ///
    /// Does nothing when not recording.
    Stop,
    /// Discard the recording or transcription in progress
    Cancel,
    /// Transcribe the last cancelled, failed or interrupted recording
    Recover,
    /// Show what the transcriber is doing
    ///
    /// With --json, prints an object with `state`, `running`, and the `text`,
    /// `alt`, `class` and `tooltip` that a Waybar custom module expects. `text`
    /// is empty when there is nothing to show. For Waybar:
    ///
    ///   "custom/transcriber": {
    ///     "exec": "transcriber status --json --follow",
    ///     "return-type": "json",
    ///     "on-click": "transcriber toggle"
    ///   }
    #[command(verbatim_doc_comment)]
    Status {
        /// Print JSON
        #[arg(long)]
        json:   bool,
        /// Keep running and print a line for every change
        #[arg(long, short)]
        follow: bool,
    },
    /// Print the most recent text
    ///
    /// To copy it: transcriber last | wl-copy
    Last,
    /// List past transcriptions, newest first
    History {
        /// Only those containing this text
        query: Vec<String>,
        /// How many to show
        #[arg(long, short = 'n', default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..))]
        limit: u32,
        /// Print JSON
        #[arg(long)]
        json:  bool,
    },
    /// Transcribe a past recording again and print the text
    Retry {
        /// Its number in `transcriber history`
        id: i64,
    },
    /// List microphones
    Devices,
    /// Check that each service in use can be reached
    Test,
    /// Manage words the transcriber should know how to spell
    #[command(subcommand)]
    Vocab(Vocab),
    /// Inspect the configuration file
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Manage models for transcribing offline
    #[command(subcommand)]
    Models(Models),
    /// Print a completion script for a shell
    #[command(hide = true)]
    Completions { shell: clap_complete::Shell },
}

#[derive(Subcommand)]
enum Vocab {
    /// Add terms; quote those with spaces
    Add {
        #[arg(required = true)]
        terms: Vec<String>,
    },
    /// List all terms
    List,
    /// Remove terms
    Remove {
        #[arg(required = true)]
        terms: Vec<String>,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Print where the file is
    Path,
    /// Report mistakes and missing settings, changing nothing
    Check,
}

#[derive(Subcommand)]
enum Models {
    /// List models and which are installed
    List,
    /// Download a model
    Download { name: String },
    /// Delete an installed model
    Remove { name: String },
}

/// A failure with its own exit status.
#[derive(Debug)]
struct Unreachable(String);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}. Check: systemctl --user status transcriber-daemon", self.0)
    }
}

impl std::error::Error for Unreachable {}

/// Turn a failed call into an error with the right message and exit status.
trait Explain<T> {
    fn explain(self) -> Result<T>;
}

impl<T> Explain<T> for zbus::Result<T> {
    fn explain(self) -> Result<T> {
        self.map_err(|e| match CallError::from(&e) {
            CallError::Unreachable(s) => Unreachable(s).into(),
            CallError::Refused(s)     => anyhow::Error::msg(s),
        })
    }
}

async fn daemon() -> Result<DaemonProxy<'static>> {
    let conn = zbus::Connection::session().await.explain()?;
    proxy(&conn).await.explain()
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse().command).await {
        Ok(code) => code,
        Err(e)   => {
            eprintln!("transcriber: {e:#}");
            ExitCode::from(if e.is::<Unreachable>() { 3 } else { 1 })
        }
    }
}

async fn run(command: Command) -> Result<ExitCode> {
    match command {
        Command::Toggle  => daemon().await?.toggle().await.explain()?,
        Command::Start   => daemon().await?.start_recording().await.explain()?,
        Command::Stop    => daemon().await?.stop_recording().await.explain()?,
        Command::Cancel  => daemon().await?.cancel().await.explain()?,
        Command::Recover => daemon().await?.recover_last().await.explain()?,
        Command::Status { json, follow } => status::run(&daemon().await?, json, follow).await?,
        Command::Last => {
            let text = daemon().await?.last_text().await.explain()?;
            anyhow::ensure!(!text.is_empty(), "nothing has been transcribed yet");
            format::print(&format!("{text}\n"));
        }
        Command::History { query, limit, json } => {
            let rows = daemon().await?.query_history(&query.join(" "), limit, 0).await.explain()?;
            format::print(&if json { format!("{rows}\n") } else { format::history(&rows)? });
        }
        Command::Retry { id } => {
            let text = daemon().await?.retry_transcription(id, "").await.explain()?;
            format::print(&format!("{text}\n"));
        }
        Command::Devices => {
            for name in daemon().await?.list_microphones().await.explain()? {
                format::print(&format!("{name}\n"));
            }
        }
        Command::Test => {
            let (table, all_ok) = format::connections(&daemon().await?.test_connections().await.explain()?)?;
            format::print(&table);
            if !all_ok {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Vocab(Vocab::Add { terms }) => {
            let terms: Vec<&str> = terms.iter().map(String::as_str).collect();
            daemon().await?.add_vocabulary(&terms).await.explain()?;
        }
        Command::Vocab(Vocab::List)             => settings::list_vocabulary()?,
        Command::Vocab(Vocab::Remove { terms }) => settings::remove_vocabulary(&terms).await?,
        Command::Config(ConfigCommand::Path) => {
            format::print(&format!("{}\n", transcriber_core::config::config_path().display()));
        }
        Command::Config(ConfigCommand::Check)      => return settings::check(),
        Command::Models(Models::List)              => models::list(),
        Command::Models(Models::Download { name }) => models::download(&name).await?,
        Command::Models(Models::Remove { name })   => models::remove(&name)?,
        Command::Completions { shell } => {
            let mut out = Vec::new();
            clap_complete::generate(shell, &mut Cli::command(), "transcriber", &mut out);
            format::print(&String::from_utf8(out)?);
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &str) -> Result<Command, clap::Error> {
        Cli::try_parse_from(std::iter::once("transcriber").chain(args.split_whitespace())).map(|c| c.command)
    }

    #[test]
    fn the_command_line_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn history_takes_an_unquoted_query() {
        let Ok(Command::History { query, limit, json }) = parse("history hello world -n 5 --json") else { panic!() };
        assert_eq!((query.join(" ").as_str(), limit, json), ("hello world", 5, true));
        let Ok(Command::History { query, limit, .. }) = parse("history") else { panic!() };
        assert!(query.is_empty() && limit == 20);
    }

    #[test]
    fn mistakes_are_usage_errors() {
        for bad in ["", "nonsense", "retry", "retry twelve", "history --limit 0", "vocab add", "models download"] {
            assert_eq!(parse(bad).err().map(|e| e.exit_code()), Some(2), "{bad:?}");
        }
    }

    #[test]
    fn completions_are_hidden_but_work() {
        assert!(!Cli::command().render_help().to_string().contains("completions"));
        for shell in ["bash", "zsh", "fish"] {
            assert!(parse(&format!("completions {shell}")).is_ok());
        }
    }

    #[test]
    fn push_to_talk_is_documented() {
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("transcriber start") && help.contains("transcriber stop"));
    }
}
