//! On NixOS, nix-darwin and standalone Home Manager, ren's own commands map
//! onto nh, so `ren switch` means the same thing on all three systems. Until a
//! command is native here, nh (or the configured passthrough) runs it.

use std::ffi::OsString;
use std::process::Command;

use anyhow::{Context, Result, bail};

/// nh's subcommand for this machine's configuration.
pub fn nh_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if std::path::Path::new("/etc/NIXOS").exists() {
        "os"
    } else {
        "home"
    }
}

/// `nh <platform> <verb> [flake] <args>`: the flake from config.toml, else
/// nh's own default (`NH_FLAKE` and friends).
pub fn nh_verb(cfg: &crate::config::Config, verb: &str, extra: &[OsString]) -> Result<i32> {
    let mut args: Vec<OsString> = vec![nh_platform().into(), verb.into()];
    if let Some(flake) = &cfg.flake {
        args.push(flake.into());
    }
    args.extend_from_slice(extra);
    passthrough(cfg, &args)
}

/// Runs a command ren does not have with the passthrough program (nh unless
/// configured otherwise) and returns its exit code.
pub fn passthrough(cfg: &crate::config::Config, args: &[OsString]) -> Result<i32> {
    let program = match cfg.passthrough.as_deref() {
        Some("") => bail!("this command is not built into ren and no passthrough is configured"),
        Some(p) => p.to_string(),
        None if cfg!(windows) => bail!("this command is not built into ren on Windows yet"),
        None => "nh".to_string(),
    };
    let status = Command::new(&program)
        .args(args)
        .status()
        .with_context(|| format!("running {program} (set `passthrough` in config.toml to change it)"))?;
    Ok(status.code().unwrap_or(1))
}
