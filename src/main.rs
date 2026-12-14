//! ren: one config, three OSes. `ren switch` builds and activates this
//! machine's configuration from one flake on NixOS, nix-darwin and native
//! Windows. Commands ren does not have natively are handed to nh.

mod activate;
mod apps;
mod config;
mod fetch;
mod generation;
mod merge;
mod nix;
mod paths;
mod ui;
mod unix;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};

use crate::config::Config;
use crate::generation::{Manifest, State, Store};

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
    /// Anything else goes to nh (or the configured passthrough).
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
    match run(Cli::parse()) {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            ui::error(&format!("{e:#}"));
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<i32> {
    let cfg = Config::load()?;
    // Windows mode on other systems is for testing generations against a scratch home.
    let native = cfg!(windows) || std::env::var_os("REN_WINDOWS_MODE").is_some();
    match cli.command {
        Cmd::Switch { dry_run, extra } if !native => unix::nh_verb(&cfg, "switch", &with_dry(dry_run, extra)),
        Cmd::Build { extra } if !native => unix::nh_verb(&cfg, "build", &extra),
        Cmd::Switch { dry_run, .. } => {
            let (store, mut state, n) = fetch_generation(&cfg)?;
            activate_generation(&store, &mut state, n, dry_run)?;
            if !dry_run {
                let removed = store.gc(&mut state, cfg.keep.unwrap_or(5).max(1))?;
                store.save_state(&state)?;
                if !removed.is_empty() {
                    println!("Removed old generations: {removed:?}");
                }
            }
            Ok(0)
        }
        Cmd::Build { .. } => {
            let (store, _, n) = fetch_generation(&cfg)?;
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
            activate_generation(&store, &mut state, n, false)?;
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
                return unix::passthrough(&cfg, &["clean".into(), "all".into()]);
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
            let ok = report(activate_dir(&dir, &manifest, &mut state, dry_run));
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

/// Builds on the builder, downloads and unpacks; reuses a generation already
/// unpacked from the same store path.
fn fetch_generation(cfg: &Config) -> Result<(Store, State, u32)> {
    let resolved = fetch::resolve(cfg)?;
    let store = store()?;
    let mut state = store.load_state()?;
    if let Some(n) = store.find(&state, &resolved.store_path) {
        println!("{} is generation {n}", resolved.store_path);
        return Ok((store, state, n));
    }
    let nar = fetch::download(cfg, &resolved)?;
    let n = store.add(&mut state, Some(resolved.store_path.clone()), |dir| nix::nar::unpack(&nar, dir))?;
    store.save_state(&state)?;
    ui::success(&format!("Unpacked generation {n}"));
    Ok((store, state, n))
}

fn activate_generation(store: &Store, state: &mut State, n: u32, dry_run: bool) -> Result<()> {
    let dir = store.gen_dir(n);
    let manifest = Manifest::load(&dir)?;
    let ok = report(activate_dir(&dir, &manifest, state, dry_run));
    if dry_run {
        return Ok(());
    }
    state.current = Some(n);
    store.save_state(state)?;
    if !ok {
        bail!("generation {n} is active, but some files could not be written (see above)");
    }
    ui::success(&format!("Generation {n} is active"));
    if manifest.apps.is_some() {
        println!("Run `ren apps apply` to install its applications.");
    }
    Ok(())
}

fn activate_dir(dir: &Path, manifest: &Manifest, state: &mut State, dry_run: bool) -> activate::Outcome {
    activate::Activation { gen_dir: dir, manifest, lookup: &paths::env_lookup, dry_run }.run(state)
}

fn report(out: activate::Outcome) -> bool {
    for p in &out.written {
        println!("  wrote   {}", p.display());
    }
    for p in &out.backups {
        println!("  backup  {}", p.display());
    }
    for p in &out.removed {
        println!("  removed {}", p.display());
    }
    println!("  {} file(s) already up to date", out.unchanged);
    for f in &out.failures {
        ui::error(f);
    }
    out.failures.is_empty()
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
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
