//! ren's command line. Every command here exists on every OS (AGENTS.md):
//! platform differences live below the command, never in this file.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::apps;

#[derive(Parser)]
#[command(version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Build this machine's configuration and activate it.
    Switch {
        /// Show what would change without changing it.
        #[arg(long)]
        dry_run: bool,
        /// Passed on to nh (Linux and macOS).
        #[arg(last = true)]
        extra: Vec<OsString>,
    },
    /// Build (on Windows: evaluate or download) the configuration without activating it.
    Build {
        #[arg(last = true)]
        extra: Vec<OsString>,
    },
    /// Build the configuration and show how it differs from the active one; change nothing.
    Diff {
        /// Passed on to nh (Linux and macOS).
        #[arg(last = true)]
        extra: Vec<OsString>,
    },
    /// What this machine runs: host, flake and its revision, the active configuration, the hub, Nix.
    Status,
    /// Open the flake (or PATH inside it) in $VISUAL or $EDITOR.
    Edit { path: Option<PathBuf> },
    /// Update the flake's inputs (all, or the ones named): its flake.lock.
    Update { inputs: Vec<String> },
    /// Update, then switch.
    Upgrade {
        /// Passed on to nh (Linux and macOS).
        #[arg(last = true)]
        extra: Vec<OsString>,
    },
    /// Activate the previous generation, or generation N.
    Rollback { generation: Option<u32> },
    /// List the generations on this machine.
    Generations,
    /// Delete old generations.
    Gc {
        /// How many to keep (the current one always stays).
        #[arg(long)]
        keep: Option<usize>,
    },
    /// Write config.toml: what to build, and where.
    Init {
        /// windowsConfigurations.<HOST>.
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        flake: Option<String>,
        /// A machine with Nix that builds generations (ssh destination).
        #[arg(long)]
        ssh: Option<String>,
        #[arg(long, requires = "cache_key")]
        cache_url: Option<String>,
        #[arg(long)]
        cache_key: Vec<String>,
    },
    /// Windows applications from the current generation.
    #[command(subcommand)]
    Apps(AppsCmd),
    /// Activate an unpacked generation directory (for testing generations).
    #[command(hide = true)]
    Activate {
        dir: PathBuf,
        #[arg(long)]
        dry_run: bool,
    },
    /// The hub's commands and theme (declared in Nix: programs.ren).
    Hub,
    /// Anything else goes to nix (or the configured passthrough).
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

#[derive(Subcommand)]
pub enum AppsCmd {
    /// Install what is declared and missing; remove what is marked for removal.
    Apply {
        #[arg(long, value_enum)]
        skip: Vec<apps::apply::Step>,
    },
    /// Report installed-but-undeclared and declared-but-missing apps.
    Drift {
        /// Use the registry only, not `winget export`.
        #[arg(long)]
        no_winget: bool,
    },
    /// The elevated half of `apply`'s MSI removals.
    #[command(hide = true)]
    MsiUninstall { products: Vec<String> },
}
