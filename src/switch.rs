//! Switching on Windows: a generation is evaluated here with native Nix (or,
//! with an `[ssh]` builder, built there and fetched), then activated.

use std::path::Path;

use anyhow::{Result, bail};

use crate::config::Config;
use crate::generation::{Manifest, State, Store};
use crate::{activate, eval, fetch, nix, paths, store, ui};

/// The configuration as a generation: evaluated here with Nix on this machine,
/// or, with an `[ssh]` builder configured, built there, downloaded and
/// unpacked. A generation made from the same evaluation or store path is reused.
pub fn fetch_generation(cfg: &Config) -> Result<(Store, State, u32)> {
    if cfg.ssh.is_none() {
        return evaluate_generation(cfg);
    }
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

fn evaluate_generation(cfg: &Config) -> Result<(Store, State, u32)> {
    let ev = eval::evaluate(cfg)?;
    let store = store()?;
    let mut state = store.load_state()?;
    if let Some(n) = store.find(&state, &ev.identity) {
        println!("Unchanged: generation {n}");
        return Ok((store, state, n));
    }
    let n = store.add(&mut state, Some(ev.identity), |dir| ev.generation.write(dir))?;
    store.save_state(&state)?;
    ui::success(&format!("Wrote generation {n}"));
    Ok((store, state, n))
}

pub fn activate_generation(store: &Store, state: &mut State, n: u32, dry_run: bool) -> Result<()> {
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

pub fn activate_dir(dir: &Path, manifest: &Manifest, state: &mut State, dry_run: bool) -> activate::Outcome {
    activate::Activation { gen_dir: dir, manifest, lookup: &paths::env_lookup, dry_run }.run(state)
}

pub fn report(out: activate::Outcome) -> bool {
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
