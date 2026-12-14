//! `ren status` (what this machine runs) and `ren edit` (open the flake).

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};

use crate::config::Config;
use crate::{store, ui, unix};

fn env(k: &str) -> Option<OsString> {
    std::env::var_os(k).filter(|v| !v.is_empty())
}

pub fn status(cfg: &Config, windows_mode: bool, hub: Option<(&Path, usize)>) -> Result<i32> {
    ui::header("ren status");
    ui::field("host", cfg.host.as_deref().unwrap_or("(this machine's name)"));
    let local = unix::local_flake(cfg, &env).ok();
    let flake = match (&local, &cfg.flake) {
        (Some(dir), _) => dir.display().to_string(),
        (None, Some(f)) => f.clone(),
        (None, None) => "(not set: ren init --flake …)".into(),
    };
    ui::field("flake", &flake);
    if let Some(rev) = local.as_deref().and_then(git_revision) {
        ui::field("revision", &rev);
    }
    let how = match (windows_mode, &cfg.ssh) {
        (true, None) => "Windows generations, evaluated here with Nix".to_string(),
        (true, Some(ssh)) => format!("Windows generations, built on {}", ssh.host),
        (false, _) => format!("nh {}", unix::nh_platform()),
    };
    ui::field("switches with", &how);
    ui::field("active", &active(windows_mode)?);
    match hub {
        Some((path, n)) => ui::field("hub", &format!("{} ({n} commands)", path.display())),
        None => ui::field("hub", "none"),
    }
    ui::field("nix", &nix_version());
    Ok(0)
}

/// What is active: ren's current generation on Windows, the system or Home
/// Manager profile elsewhere.
fn active(windows_mode: bool) -> Result<String> {
    if windows_mode {
        let store = store()?;
        let state = store.load_state()?;
        let Some(n) = state.current else { return Ok("nothing yet (ren switch)".into()) };
        let r = state.generations.iter().find(|r| r.number == n);
        let when = r
            .and_then(|r| jiff::Timestamp::from_second(r.created as i64).ok())
            .map(|t| t.strftime("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default();
        let rev = r.and_then(|r| r.revision.clone()).unwrap_or_else(|| "-".into());
        return Ok(format!("generation {n}, {when}, revision {rev}"));
    }
    let profile = match unix::nh_platform() {
        "home" => {
            let state = env("XDG_STATE_HOME")
                .map(PathBuf::from)
                .or_else(|| Some(PathBuf::from(env("HOME")?).join(".local/state")));
            state.map(|s| s.join("nix/profiles/home-manager")).unwrap_or_default()
        }
        _ => PathBuf::from("/run/current-system"),
    };
    Ok(match std::fs::canonicalize(&profile) {
        Ok(target) => target.display().to_string(),
        Err(_) => format!("nothing at {}", profile.display()),
    })
}

/// `abc1234`, with `+ changes` when the work tree differs from it.
fn git_revision(dir: &Path) -> Option<String> {
    let git = |args: &[&str]| {
        let out = Command::new("git").arg("-C").arg(dir).args(args).stderr(Stdio::null()).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let rev = git(&["rev-parse", "--short", "HEAD"])?;
    let dirty = git(&["status", "--porcelain"]).is_some_and(|s| !s.is_empty());
    Some(if dirty { format!("{rev} + changes") } else { rev })
}

fn nix_version() -> String {
    let nix = unix::nix_program();
    match Command::new(&nix).arg("--version").stderr(Stdio::null()).output() {
        Ok(out) if out.status.success() => {
            format!("{} ({})", String::from_utf8_lossy(&out.stdout).trim(), nix.display())
        }
        _ => "not found (on Windows: unpack nix-windows beside ren.exe)".into(),
    }
}

/// Opens the flake, or `path` inside it, in $VISUAL or $EDITOR (which may
/// carry arguments: `code -w`), from the flake's directory.
pub fn edit(cfg: &Config, path: Option<&Path>) -> Result<i32> {
    let dir = unix::local_flake(cfg, &env)?;
    let target = match path {
        Some(p) => {
            ensure!(
                p.components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
                "{} is not a path inside the flake",
                p.display()
            );
            dir.join(p)
        }
        None => dir.clone(),
    };
    let Some(editor) = env("VISUAL").or_else(|| env("EDITOR")) else {
        bail!("set $VISUAL or $EDITOR to the editor `ren edit` should open");
    };
    let editor = editor.to_string_lossy().into_owned();
    let mut words = editor.split_whitespace();
    let program = words.next().context("$VISUAL/$EDITOR is empty")?;
    let status = Command::new(program)
        .args(words)
        .arg(&target)
        .current_dir(&dir)
        .status()
        .with_context(|| format!("running {program}"))?;
    Ok(status.code().unwrap_or(1))
}
