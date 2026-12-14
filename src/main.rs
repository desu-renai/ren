//! ren: one config, three OSes. `ren switch` builds and activates this
//! machine's configuration from one flake on NixOS, nix-darwin and native
//! Windows. A command line goes to the first of: ren's own commands, the
//! hub's (declared in Nix, see `hub`), and `nix`.

mod activate;
mod apps;
mod config;
mod fetch;
mod generation;
mod hub;
mod merge;
mod nix;
mod paths;
mod switch;
mod ui;
mod unix;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::config::Config;
use crate::generation::{Manifest, Store};

#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Build this machine's configuration and activate it.
    Switch {
        /// Show what would change without changing it.
        #[arg(long)]
        dry_run: bool,
        /// Passed on to nh (Linux and macOS).
        #[arg(last = true)]
        extra: Vec<OsString>,
    },
    /// Build (and on Windows download) the configuration without activating it.
    Build {
        #[arg(last = true)]
        extra: Vec<OsString>,
    },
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
enum AppsCmd {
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

/// The hash part of a store path (`/nix/store/<hash>-<name>`).
pub fn store_path_hash(path: &str) -> Result<&str> {
    let base = path.strip_prefix("/nix/store/").with_context(|| format!("{path:?} is not in /nix/store"))?;
    let (hash, name) = base.split_once('-').with_context(|| format!("{path:?} is not a store path"))?;
    ensure!(
        hash.len() == 32 && hash.bytes().all(|b| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&b)),
        "{path:?} has no valid store hash"
    );
    ensure!(
        !name.is_empty()
            && !name.starts_with('.')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b)),
        "{path:?} has no valid name"
    );
    Ok(hash)
}

fn main() -> ExitCode {
    match start(std::env::args_os().collect()) {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            ui::error(&format!("{e:#}"));
            ExitCode::FAILURE
        }
    }
}

/// Generations (and with them the Windows way of switching) are ren's own on
/// Windows. Elsewhere this is for testing generations against a scratch home.
fn windows_mode() -> bool {
    cfg!(windows) || std::env::var_os("REN_WINDOWS_MODE").is_some()
}

/// ren's own command names, which hub commands may not take.
fn native_names() -> Vec<String> {
    let cli = Cli::command();
    cli.get_subcommands().map(|c| c.get_name().to_string()).chain(["help".to_string()]).collect()
}

fn start(args: Vec<OsString>) -> Result<i32> {
    let names = native_names();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let hub = load_hub(&names);
    if let Some(h) = &hub {
        ui::set_theme(h.theme.styles()?);
        if let Some(name) = args.get(1).and_then(|a| a.to_str())
            && let Some(cmd) = h.commands.get(name)
        {
            return hub::run(name, cmd, &args[2..]);
        }
    }
    let mut command = Cli::command();
    if let Some(h) = hub.as_ref().filter(|h| !h.commands.is_empty()) {
        command = command.after_help(h.help());
    }
    let cli = Cli::from_arg_matches(&command.get_matches_from(args))?;
    run(cli, hub.as_ref())
}

/// The hub, if there is one. A broken one is reported and left out, so ren
/// itself (`ren switch` to a fixed generation) still works.
fn load_hub(native: &[&str]) -> Option<hub::Hub> {
    let path = match hub::locate(generation_hub) {
        Ok(p) => p?,
        Err(e) => {
            ui::warn(&format!("no hub: {e:#}"));
            return None;
        }
    };
    hub::Hub::load(&path, native).map_err(|e| ui::warn(&format!("ignoring the hub: {e:#}"))).ok()
}

/// The current Windows generation's hub file.
fn generation_hub() -> Option<PathBuf> {
    if !windows_mode() {
        return None;
    }
    let store = store().ok()?;
    let dir = store.gen_dir(store.load_state().ok()?.current?);
    let m = Manifest::load(&dir).ok()?;
    Some(dir.join(m.hub?))
}

fn switch(cfg: &Config, dry_run: bool, extra: Vec<OsString>) -> Result<i32> {
    if !windows_mode() {
        return unix::nh_verb(cfg, "switch", &with_dry(dry_run, extra));
    }
    let (store, mut state, n) = switch::fetch_generation(cfg)?;
    switch::activate_generation(&store, &mut state, n, dry_run)?;
    if !dry_run {
        let removed = store.gc(&mut state, cfg.keep.unwrap_or(5).max(1))?;
        store.save_state(&state)?;
        if !removed.is_empty() {
            println!("Removed old generations: {removed:?}");
        }
    }
    Ok(0)
}

fn run(cli: Cli, hub: Option<&hub::Hub>) -> Result<i32> {
    let cfg = Config::load()?;
    let native = windows_mode();
    match cli.command {
        Cmd::Switch { dry_run, extra } => switch(&cfg, dry_run, extra),
        Cmd::Build { extra } if !native => unix::nh_verb(&cfg, "build", &extra),
        Cmd::Update { inputs } => unix::update(&cfg, &inputs),
        Cmd::Upgrade { extra } => match unix::update(&cfg, &[])? {
            0 => switch(&cfg, false, extra),
            failed => Ok(failed),
        },
        Cmd::Hub => {
            match hub {
                Some(h) => ui::hub(h),
                None => println!("No hub: declare programs.ren.commands (ren's Home Manager module) or set $REN_HUB."),
            }
            Ok(0)
        }
        Cmd::Build { .. } => {
            let (store, _, n) = switch::fetch_generation(&cfg)?;
            println!("{}", store.gen_dir(n).display());
            Ok(0)
        }
        Cmd::Rollback { generation } => {
            let store = store()?;
            let mut state = store.load_state()?;
            let n = match generation {
                Some(n) => n,
                None => {
                    let current = state.current.context("nothing is active yet")?;
                    state
                        .generations
                        .iter()
                        .map(|r| r.number)
                        .filter(|&n| n < current)
                        .max()
                        .context("there is no generation before the current one")?
                }
            };
            ensure!(store.gen_dir(n).is_dir(), "generation {n} is not on this machine");
            switch::activate_generation(&store, &mut state, n, false)?;
            Ok(0)
        }
        Cmd::Generations => {
            let store = store()?;
            let state = store.load_state()?;
            for r in &state.generations {
                let mark = if state.current == Some(r.number) { "*" } else { " " };
                let when = jiff::Timestamp::from_second(r.created as i64)
                    .map(|t| t.strftime("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                println!(
                    "{mark} {:>4}  {when}  {}  {}",
                    r.number,
                    r.revision.as_deref().unwrap_or("-"),
                    r.store_path.as_deref().unwrap_or("(local)")
                );
            }
            Ok(0)
        }
        Cmd::Gc { keep } => {
            if !native && keep.is_none() {
                return unix::nh(&["clean".into(), "all".into()]);
            }
            let store = store()?;
            let mut state = store.load_state()?;
            let removed = store.gc(&mut state, keep.or(cfg.keep).unwrap_or(5).max(1))?;
            store.save_state(&state)?;
            println!("Removed {} generation(s)", removed.len());
            Ok(0)
        }
        Cmd::Init { host, flake, ssh, cache_url, cache_key } => {
            let mut cfg = cfg;
            cfg.host = host.or(cfg.host);
            cfg.flake = flake.or(cfg.flake);
            if let Some(host) = ssh {
                cfg.ssh = Some(config::Ssh { host });
            }
            if let Some(url) = cache_url {
                cfg.cache = Some(config::Cache { url, public_keys: cache_key });
            }
            if cfg.host.is_some() && cfg.flake.is_some() {
                cfg.installable()?;
            }
            println!("Wrote {}", cfg.save()?.display());
            Ok(0)
        }
        Cmd::Apps(cmd) => apps_command(cmd),
        Cmd::Activate { dir, dry_run } => {
            let manifest = Manifest::load(&dir)?;
            let store = store()?;
            let mut state = store.load_state()?;
            let ok = switch::report(switch::activate_dir(&dir, &manifest, &mut state, dry_run));
            if !dry_run {
                store.save_state(&state)?;
            }
            Ok(if ok { 0 } else { 1 })
        }
        Cmd::External(args) => unix::passthrough(&cfg, &args),
    }
}

fn with_dry(dry_run: bool, mut extra: Vec<OsString>) -> Vec<OsString> {
    if dry_run {
        extra.insert(0, "--dry".into());
    }
    extra
}

fn store() -> Result<Store> {
    Ok(Store::new(paths::data_dir()?))
}

/// The current generation's app list and WinGet configuration.
fn current_apps() -> Result<(apps::manifest::Manifest, Option<PathBuf>)> {
    let store = store()?;
    let state = store.load_state()?;
    let n = state.current.context("nothing is active yet; run `ren switch`")?;
    let dir = store.gen_dir(n);
    let manifest = Manifest::load(&dir)?;
    let a = manifest.apps.context("the current generation declares no applications")?;
    let list = apps::manifest::Manifest::load(&dir.join(&a.manifest))?;
    Ok((list, a.winget.map(|w| dir.join(w))))
}

fn apps_command(cmd: AppsCmd) -> Result<i32> {
    let ok = match cmd {
        AppsCmd::Apply { skip } => {
            let (list, dsc) = current_apps()?;
            apps::apply::run(&list, dsc.as_deref(), &skip)?
        }
        AppsCmd::Drift { no_winget } => {
            let (list, _) = current_apps()?;
            apps::drift::run(&list, !no_winget)?
        }
        AppsCmd::MsiUninstall { products } => apps::apply::msi_uninstall(&products)?,
    };
    Ok(if ok { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_path_hashes() {
        assert_eq!(
            store_path_hash("/nix/store/n37303pwr38aig1b5rxm1i7s8n0bk2s7-ren-generation").unwrap(),
            "n37303pwr38aig1b5rxm1i7s8n0bk2s7"
        );
        assert!(store_path_hash("/nix/store/n37303pwr38aig1b5rxm1i7s8n0bk2s7").is_err());
        assert!(store_path_hash("/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-x").is_err());
        assert!(store_path_hash("/tmp/n37303pwr38aig1b5rxm1i7s8n0bk2s7-x").is_err());
        assert!(store_path_hash("/nix/store/n37303pwr38aig1b5rxm1i7s8n0bk2s7-a b").is_err());
    }

    #[test]
    fn cli_is_consistent() {
        Cli::command().debug_assert();
    }

    /// The Home Manager module refuses hub commands with these names.
    #[test]
    fn nix_knows_the_native_commands() {
        let listed: Vec<String> = serde_json::from_str(include_str!("../nix/native-commands.json")).unwrap();
        let mut names = native_names();
        names.sort();
        assert_eq!(listed, names, "update nix/native-commands.json");
    }
}
