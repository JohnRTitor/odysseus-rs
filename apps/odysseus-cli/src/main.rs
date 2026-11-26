//! Command-line access to the operations the Rust app already has.
//!
//! The Python source ships ~30 `odysseus-*` CLI scripts, so the CLI is a real
//! user surface rather than a developer convenience. The remaining scripts land
//! with the services they wrap (`TASKS.md` Phase 22); what is here is real,
//! backed by the same store the server uses, and does not invent an operation
//! the app cannot perform.
//!
//! `print_stdout` is denied workspace-wide (`AGENTS.md` §9) because a library
//! must not write to stdout. A CLI is the exception: stdout **is** its output.
//! The single `emit` helper below is the one named crossing, with an `#[expect]`
//! carrying that reason.

use {
    anyhow::{Context, Result},
    clap::{Parser, Subcommand},
    odysseus_domain::constants::APP_VERSION,
    odysseus_store::{
        Store,
        crypto::load_key,
        model_endpoints::{Caller, ModelEndpointStore},
        sessions::SessionStore,
    },
    std::path::PathBuf,
};

/// Command-line access to the same data as the web UI.
#[derive(Debug, Parser)]
#[command(
    name = "odysseus",
    version = APP_VERSION,
    about = "Command-line access to the Odysseus data directory"
)]
struct Cli {
    /// Directory holding `app.db` and the credential side-files.
    ///
    /// Defaults to `./data`, the same directory the server uses. An explicit
    /// path is resolved as given; no environment mutation is needed.
    #[arg(long, global = true, env = "ODYSSEUS_DATA_DIR")]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

/// The operations available today.
#[derive(Debug, Subcommand)]
enum Command {
    /// Print the version and exit.
    Version,
    /// Apply pending SQLite migrations, reporting what changed.
    ///
    /// This WRITES to the data directory. It is safe to run against a live
    /// install: migrations are additive and versioned, and a no-op run does
    /// nothing.
    Migrate,
    /// List sessions for an owner.
    Sessions {
        /// Owner to list for. Empty (the default) lists every owner.
        #[arg(long, default_value = "")]
        owner: String,
    },
    /// List the model endpoints visible to an owner.
    Endpoints {
        /// Owner to list for. Empty (the default) lists every owner.
        #[arg(long, default_value = "")]
        owner: String,
    },
}

/// The one place this binary writes to stdout.
///
/// A CLI's result belongs on stdout so it can be piped; `tracing` is for
/// diagnostics and goes to stderr. Keeping all output behind one function means
/// the lint exception is narrow and auditable.
#[expect(
    clippy::print_stdout,
    reason = "a CLI's result is stdout; tracing writes diagnostics to stderr"
)]
fn emit(line: &str) {
    println!("{line}");
}

/// Opens the store at the selected data directory without creating data.
///
/// A free function rather than a method on [`Cli`]: the `command` field is
/// destructured out of `cli` before it is matched, and borrowing `cli` after
/// that would borrow a partially-moved value.
///
/// `Store::open` does no IO (`AGENTS.md` §6); the first real operation does.
fn store_at(data_dir: Option<&PathBuf>) -> Store {
    match data_dir {
        Some(dir) => Store::open(dir.join("app.db")),
        None => Store::open_default(),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // The CLI's diagnostics use the same subscriber as the server, but at a
    // lower level: commands print their result to stdout and should not spam
    // stderr with lifecycle lines unless the operator asks for them.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("ODYSSEUS_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    let Cli { data_dir, command } = Cli::parse();

    match command {
        Command::Version => emit(APP_VERSION),
        Command::Migrate => {
            let report = store_at(data_dir.as_ref())
                .migrate()
                .context("could not migrate the database")?;
            emit(&format!(
                "schema {} -> {} ({})",
                report.from,
                report.to,
                if report.applied.is_empty() {
                    "no changes".to_owned()
                } else {
                    report.applied.join(", ")
                }
            ));
        }
        Command::Sessions { owner } => {
            let store = store_at(data_dir.as_ref());
            let sessions = SessionStore::new(store.clone());
            let rows = sessions
                .list(&owner)
                .await
                .context("could not read sessions")?;
            emit(&format!("{} session(s)", rows.len()));
            for session in rows {
                emit(&format!(
                    "{}\t{}\t{}",
                    session.id, session.name, session.model
                ));
            }
        }
        Command::Endpoints { owner } => {
            let store = store_at(data_dir.as_ref());
            let dir = store.data_dir().context("no data directory")?;
            // The credential key is required even for a read: the store seals
            // each endpoint's api_key, and silently skipping the sealed ones
            // would make a listing look complete when it is not (AGENTS.md §5).
            let key =
                load_key(dir.join(".app_key")).context("could not load the credential key")?;
            let conn = store.connect().context("could not open the database")?;
            let rows = ModelEndpointStore::new(&conn, &key)
                .list(&Caller::user(owner))
                .context("could not read model endpoints")?;
            emit(&format!("{} endpoint(s)", rows.len()));
            for endpoint in rows {
                emit(&format!(
                    "{}\t{}\t{}",
                    endpoint.id, endpoint.name, endpoint.base_url
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use {super::Cli, clap::Parser as _};

    #[test]
    fn version_is_the_applications_version_not_a_placeholder() {
        let cli = Cli::try_parse_from(["odysseus", "version"]).expect("parse");
        assert!(matches!(cli.command, super::Command::Version));
        assert_eq!(odysseus_domain::constants::APP_VERSION, "1.0.3");
    }

    #[test]
    fn data_dir_is_global_and_overridable() {
        let cli = Cli::try_parse_from([
            "odysseus",
            "--data-dir",
            "/tmp/odysseus-cli-test",
            "sessions",
        ])
        .expect("parse");
        assert_eq!(
            cli.data_dir,
            Some(std::path::PathBuf::from("/tmp/odysseus-cli-test"))
        );
        assert!(matches!(cli.command, super::Command::Sessions { .. }));
    }

    #[test]
    fn an_owner_can_be_supplied_to_both_listing_commands() {
        for name in ["sessions", "endpoints"] {
            let cli = Cli::try_parse_from(["odysseus", name, "--owner", "alice"])
                .expect("both listing commands accept --owner");
            let owner = match cli.command {
                super::Command::Sessions { owner } | super::Command::Endpoints { owner } => {
                    Some(owner)
                }
                super::Command::Version | super::Command::Migrate => None,
            };
            assert_eq!(
                owner.as_deref(),
                Some("alice"),
                "{name} did not parse as a listing command"
            );
        }
    }

    #[test]
    fn an_unknown_subcommand_is_refused() {
        assert!(Cli::try_parse_from(["odysseus", "not-a-command"]).is_err());
    }
}
