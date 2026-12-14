//! ren around Nix. On NixOS, nix-darwin and standalone Home Manager, ren's
//! own commands map onto nh, so `ren switch` means the same thing on all
//! three systems. A command that is neither ren's nor the hub's goes to `nix`
//! (or the configured passthrough): `ren search nixpkgs ripgrep`, `ren run`,
//! `ren develop`, `ren repl`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::config::Config;

/// nh's subcommand for this machine's configuration.
pub fn nh_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if Path::new("/etc/NIXOS").exists() {
        "os"
    } else {
        "home"
    }
}

/// `nh <platform> <verb> [flake] <args>`: the flake from config.toml, else
/// nh's own default (`NH_FLAKE` and friends).
pub fn nh_verb(cfg: &Config, verb: &str, extra: &[OsString]) -> Result<i32> {
    let mut args: Vec<OsString> = vec![nh_platform().into(), verb.into()];
    if let Some(flake) = &cfg.flake {
        args.push(flake.into());
    }
    args.extend_from_slice(extra);
    nh(&args)
}

pub fn nh(args: &[OsString]) -> Result<i32> {
    status(Command::new("nh").args(args), "nh")
}

/// The Nix ren runs: `nix.exe` beside `ren.exe` (the flake's `nix-windows`
/// folder unpacked next to it), else `nix` on PATH.
pub fn nix_program() -> PathBuf {
    let name = if cfg!(windows) { "nix.exe" } else { "nix" };
    std::env::current_exe()
        .ok()
        .and_then(|me| Some(me.parent()?.join(name)))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("nix"))
}

/// `nix` with flakes on, whatever nix.conf says.
pub fn nix_command() -> Command {
    let nix = nix_program();
    let mut c = Command::new(&nix);
    c.args(["--extra-experimental-features", "nix-command flakes"]);
    // nix-windows carries its CA bundle: OpenSSL does not read the Windows store.
    let bundle = nix.parent().map(|d| d.join("ca-bundle.crt")).filter(|b| b.is_file());
    if let Some(b) = bundle
        && std::env::var_os("NIX_SSL_CERT_FILE").is_none()
    {
        c.env("NIX_SSL_CERT_FILE", b);
    }
    c
}

pub fn nix(args: &[OsString]) -> Result<i32> {
    status(nix_command().args(args), "nix")
}

/// A command ren does not have: to `nix`, or the configured passthrough.
pub fn passthrough(cfg: &Config, args: &[OsString]) -> Result<i32> {
    match cfg.passthrough.as_deref() {
        Some("") => bail!("{} is not a ren command (and passthrough is off)", show(args)),
        Some(program) => status(Command::new(program).args(args), program),
        None => nix(args).with_context(|| format!("{} is not a ren command, so it went to nix", show(args))),
    }
}

fn show(args: &[OsString]) -> String {
    format!("`{}`", args.first().map(|a| a.to_string_lossy()).unwrap_or_default())
}

fn status(c: &mut Command, program: &str) -> Result<i32> {
    let s = c.status().with_context(|| format!("running {program}"))?;
    Ok(s.code().unwrap_or(1))
}

/// `nix flake update [INPUT...]` on this machine's flake.
pub fn update(cfg: &Config, inputs: &[String]) -> Result<i32> {
    let dir = local_flake(cfg, &|k| std::env::var_os(k))?;
    crate::ui::header(&format!("Updating {}", dir.display()));
    let mut args: Vec<OsString> = vec!["flake".into(), "update".into()];
    args.extend(inputs.iter().map(OsString::from));
    args.extend(["--flake".into(), dir.into_os_string()]);
    nix(&args)
}

/// The flake as a directory here: `flake` from config.toml when it is local,
/// else nh's variables, else /etc/nixos on NixOS.
pub fn local_flake(cfg: &Config, env: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    if let Some(flake) = &cfg.flake {
        return local_path(flake, env)
            .with_context(|| format!("`ren update` needs a flake on this machine; {flake:?} is not a local path"));
    }
    let platform = match nh_platform() {
        "darwin" => "NH_DARWIN_FLAKE",
        "os" => "NH_OS_FLAKE",
        _ => "NH_HOME_FLAKE",
    };
    for var in [platform, "NH_FLAKE"] {
        if let Some(v) = env(var).filter(|v| !v.is_empty()) {
            let v = v.to_string_lossy();
            return local_path(&v, env).with_context(|| format!("${var} ({v}) is not a local path"));
        }
    }
    if Path::new("/etc/NIXOS").exists() && Path::new("/etc/nixos/flake.nix").exists() {
        return Ok("/etc/nixos".into());
    }
    bail!("no flake to update: set `flake` in config.toml or $NH_FLAKE")
}

/// `/x`, `C:\x`, `~/x`, `./x`, `path:/x`, `git+file:///x?ref=…` (and
/// `git+file:///C:/x`) as a directory on this machine.
pub fn local_path(reference: &str, env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let r = reference.strip_prefix("path:").or_else(|| reference.strip_prefix("git+file:")).unwrap_or(reference);
    let r = r.split(['?', '#']).next().unwrap_or(r);
    let r = r.strip_prefix("//").unwrap_or(r);
    // A URL's path on Windows starts with a slash before the drive: /C:/x.
    let b = r.as_bytes();
    let r = if cfg!(windows) && b.len() > 2 && b[0] == b'/' && b[2] == b':' { &r[1..] } else { r };
    if let Some(rest) = r.strip_prefix("~/").or_else(|| r.strip_prefix("~\\")) {
        return Some(PathBuf::from(env("HOME").or_else(|| env("USERPROFILE"))?).join(rest));
    }
    let p = Path::new(r);
    let relative = [".", "./", "../", ".\\", "..\\"];
    (p.is_absolute() || relative.iter().any(|s| r == *s || (s.len() > 1 && r.starts_with(s)))).then(|| p.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An absolute directory as this OS writes one.
    const ROOT: &str = if cfg!(windows) { "C:\\cfg" } else { "/etc/nixos" };
    const HOME: &str = if cfg!(windows) { "C:\\Users\\u" } else { "/home/u" };
    const NH: &str = if cfg!(windows) { "D:\\srv\\cfg" } else { "/srv/cfg" };

    fn env(k: &str) -> Option<OsString> {
        match k {
            "HOME" => Some(HOME.into()),
            "NH_FLAKE" => Some(NH.into()),
            _ => None,
        }
    }

    #[test]
    fn local_flakes() {
        let p = |s: &str| local_path(s, &env);
        assert_eq!(p(ROOT), Some(ROOT.into()));
        assert_eq!(p("~/cfg"), Some(Path::new(HOME).join("cfg")));
        assert_eq!(p(&format!("path:{ROOT}")), Some(ROOT.into()));
        let url = if cfg!(windows) { "git+file:///C:/cfg?ref=main" } else { "git+file:///etc/nixos?ref=main" };
        let url_dir = if cfg!(windows) { "C:/cfg" } else { "/etc/nixos" };
        assert_eq!(p(url), Some(url_dir.into()));
        assert_eq!(p("./cfg#x"), Some("./cfg".into()));
        assert_eq!(p("github:me/cfg"), None);
        assert_eq!(p("cfg"), None);
    }

    #[test]
    fn the_flake_to_update() {
        let cfg = |flake: Option<&str>| Config { flake: flake.map(Into::into), ..Default::default() };
        assert_eq!(local_flake(&cfg(Some("~/c")), &env).unwrap(), Path::new(HOME).join("c"));
        assert!(local_flake(&cfg(Some("github:me/c")), &env).unwrap_err().to_string().contains("local path"));
        assert_eq!(local_flake(&cfg(None), &env).unwrap(), PathBuf::from(NH));
    }
}
