//! `apply`: install everything apps.nix declares that is missing, tier by
//! tier. Re-runnable: winget configure skips what is in place, Scoop and the
//! pinned installers are checked before anything is downloaded. It uninstalls
//! only what apps.nix lists under `remove`; anything else undeclared is for
//! `drift` to report and for you to decide.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use sha2::{Digest, Sha256};

use super::inventory::{existing_path, find_app};
use super::manifest::{Manifest, Source};
use super::sys;
use crate::ui::header;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Step {
    Winget,
    Scoop,
    Direct,
    Remove,
}

pub fn run(m: &Manifest, dsc: Option<&Path>, skip: &[Step]) -> Result<bool> {
    // Scoop refuses to run elevated; the machine-wide winget units and the
    // pinned installers marked `elevated` ask for UAC themselves.
    if sys::is_elevated() {
        bail!("run this from a non-elevated terminal; it asks for elevation where an install needs it");
    }
    let mut failures: Vec<String> = vec![];

    if !skip.contains(&Step::Winget) {
        winget(dsc, &mut failures)?;
        // Pick up what the installers just added to PATH (Git, for Scoop below).
        sys::refresh_path();
    }
    if !skip.contains(&Step::Scoop) {
        scoop(m, &mut failures)?;
    }
    if !skip.contains(&Step::Direct) {
        direct(m, &mut failures)?;
    }
    if !skip.contains(&Step::Remove) {
        remove(m, &mut failures)?;
    }

    header("Manual installs (declared, not automated)");
    let inventory = sys::inventory();
    for app in m.apps_from(Source::Manual) {
        let state = if find_app(app, &inventory, &existing_path).is_empty() { "MISSING  " } else { "installed" };
        println!("  {state} {}: {}", app.name, app.note.as_deref().unwrap_or_default());
    }

    if failures.is_empty() {
        crate::ui::success("Done. `ren apps drift` shows what is installed but not declared.");
        Ok(true)
    } else {
        crate::ui::error_header("Failures");
        for f in &failures {
            println!("  {f}");
        }
        Ok(false)
    }
}

/// Tiers 1-2: `winget configure` on the generation's WinGet configuration.
fn winget(dsc: Option<&Path>, failures: &mut Vec<String>) -> Result<()> {
    header("winget configure");
    let Some(dsc) = dsc else {
        println!("  (the generation has no WinGet configuration)");
        return Ok(());
    };
    let Some(winget) = sys::which("winget") else {
        failures
            .push("winget missing: install or update \"App Installer\" (Store ID 9NBLGGH4NNS1), then re-run".into());
        return Ok(());
    };
    let code = sys::status(
        Command::new(winget)
            .args(["configure", "--file"])
            .arg(dsc)
            .args(["--accept-configuration-agreements", "--disable-interactivity"]),
    )?;
    if code != 0 {
        failures.push(format!("winget configure exited with {code} (see the unit list above)"));
    }
    Ok(())
}

/// Tier 3: Scoop, its buckets and apps.
fn scoop(m: &Manifest, failures: &mut Vec<String>) -> Result<()> {
    header("Scoop");
    let root = sys::scoop_root();
    let shims = root.join("shims");
    if sys::which("scoop").is_none() {
        // Scoop's documented per-user install; it needs RemoteSigned for its shims.
        let code = sys::status(Command::new("powershell.exe").args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            "Set-ExecutionPolicy -Scope CurrentUser -ExecutionPolicy RemoteSigned -Force; \
             Invoke-RestMethod -Uri https://get.scoop.sh | Invoke-Expression",
        ]))?;
        if code != 0 {
            failures.push(format!("Scoop install exited with {code}"));
        }
        prepend_path(&shims);
    }
    let Some(scoop) = sys::which("scoop") else {
        failures.push("scoop not found after installing it; Scoop apps skipped".into());
        return Ok(());
    };

    // Buckets are git clones, made with Git for Windows from the winget step:
    // Scoop's own git is on the removal list.
    if sys::which("git").is_none() {
        failures.push("git not on PATH (Git.Git from the winget step); Scoop buckets not added".into());
    } else {
        for (name, url) in &m.scoop_buckets {
            if !root.join("buckets").join(name).exists() {
                sys::status(Command::new(&scoop).args(["bucket", "add", name, url]))?;
            }
        }
    }

    for app in m.apps_from(Source::Scoop) {
        let dir = app.scoop_name.as_deref().unwrap_or_default();
        let current = root.join("apps").join(dir).join("current");
        if current.exists() {
            continue;
        }
        let id = app.id.as_deref().unwrap_or(dir);
        sys::status(Command::new(&scoop).args(["install", id]))?;
        if !current.exists() {
            failures.push(format!("scoop install {id} failed"));
        }
    }
    Ok(())
}

fn prepend_path(dir: &Path) {
    let mut paths = vec![dir.to_path_buf()];
    if let Some(p) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&p));
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        // SAFETY: single-threaded; nothing else reads the environment concurrently.
        unsafe { std::env::set_var("PATH", joined) };
    }
}

/// Tier 5: pinned installers, checked against their SHA-256 before they run.
fn direct(m: &Manifest, failures: &mut Vec<String>) -> Result<()> {
    header("Pinned installers");
    let inventory = sys::inventory();
    for app in m.apps_from(Source::Direct) {
        if !find_app(app, &inventory, &existing_path).is_empty() {
            println!("  {}: installed", app.name);
            continue;
        }
        let (Some(url), Some(want)) = (&app.url, &app.sha256) else {
            failures.push(format!("{}: no url/sha256 in the manifest", app.name));
            continue;
        };
        let file = std::env::temp_dir().join(file_name(url));
        println!("  {}: downloading {url}", app.name);
        if let Err(e) = download(url, &file) {
            failures.push(format!("{}: download failed: {e:#}", app.name));
            continue;
        }
        let got = sha256(&file)?;
        if !got.eq_ignore_ascii_case(want) {
            let _ = std::fs::remove_file(&file);
            failures.push(format!("{}: SHA-256 {got} does not match the pinned {want}; not run", app.name));
            continue;
        }
        let args = app.args.as_deref().unwrap_or_default();
        let is_msi = file.extension().is_some_and(|e| e.eq_ignore_ascii_case("msi"));
        let result = if is_msi {
            let params = format!("/i \"{}\" /qn /norestart {args}", file.display());
            sys::run_raw(Path::new("msiexec.exe"), params.trim_end(), app.elevated)
        } else {
            sys::run_raw(&file, args, app.elevated)
        };
        match result {
            // 3010: success, reboot required.
            Ok(0 | 3010) => {}
            Ok(code) => failures.push(format!("{}: installer exited with {code}", app.name)),
            Err(e) => failures.push(format!("{}: {e:#}", app.name)),
        }
        let _ = std::fs::remove_file(&file);
    }
    Ok(())
}

/// The last path segment of the URL, without query or fragment.
fn file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next().unwrap_or_default();
    if name.is_empty() { "ren-download".into() } else { name.to_string() }
}

/// curl.exe ships with Windows 10 1803 and later.
fn download(url: &str, to: &Path) -> Result<()> {
    let curl = std::env::var_os("SystemRoot")
        .map(|r| PathBuf::from(r).join(r"System32\curl.exe"))
        .filter(|p| p.exists())
        .or_else(|| sys::which("curl"))
        .context("curl.exe not found")?;
    let code = sys::status(
        Command::new(curl).args(["--fail", "--location", "--silent", "--show-error", "--output"]).arg(to).arg(url),
    )?;
    if code != 0 {
        bail!("curl exited with {code}");
    }
    Ok(())
}

fn sha256(file: &Path) -> Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(file)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// apps.nix `remove`. Scoop apps run as the user; the registry entries are MSI
/// products, uninstalled together by one elevated copy of this program (one
/// UAC prompt).
fn remove(m: &Manifest, failures: &mut Vec<String>) -> Result<()> {
    header("Removals");
    let inventory = sys::inventory();
    let root = sys::scoop_root();
    if let Some(scoop) = sys::which("scoop") {
        for app in m.remove.iter().filter(|a| a.source == Source::Scoop) {
            if find_app(app, &inventory, &existing_path).is_empty() {
                continue;
            }
            let dir = app.scoop_name.as_deref().unwrap_or_default();
            if dir.eq_ignore_ascii_case("git") && !sys::which_all("git").iter().any(|p| !p.starts_with(&root)) {
                failures.push("Scoop git kept: no other git on PATH yet (Git.Git from the winget step)".into());
                continue;
            }
            println!("  scoop uninstall {dir}: {}", app.note.as_deref().unwrap_or_default());
            sys::status(Command::new(&scoop).args(["uninstall", dir]))?;
        }
    }

    let mut products = vec![];
    for app in m.remove.iter().filter(|a| a.source == Source::Registry) {
        for hit in find_app(app, &inventory, &existing_path) {
            if is_msi_product(&hit.key) {
                println!("  msiexec /x {}: {} ({})", hit.key, hit.name, app.note.as_deref().unwrap_or_default());
                products.push(hit.key);
            } else {
                failures.push(format!("{}: not an MSI product; uninstall it from Settings > Apps", hit.name));
            }
        }
    }
    if !products.is_empty() {
        // A temp copy: the elevated process may not see the path this one was
        // started from (a \\wsl.localhost share, a mapped drive).
        let me = std::env::current_exe()?;
        let copy = std::env::temp_dir().join("ren-elevated.exe");
        std::fs::copy(&me, &copy).with_context(|| format!("copying {} to {}", me.display(), copy.display()))?;
        let params = format!("apps msi-uninstall {}", products.join(" "));
        if let Err(e) = sys::run_raw(&copy, &params, true) {
            failures.push(format!("elevated uninstall: {e:#}"));
        }
        let _ = std::fs::remove_file(&copy);
    }

    // Whatever is still there failed (or the UAC prompt was declined).
    let inventory = sys::inventory();
    for app in &m.remove {
        for hit in find_app(app, &inventory, &existing_path) {
            failures.push(format!("{}: still installed after removal", hit.name));
        }
    }
    Ok(())
}

/// `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`: also what keeps the elevated
/// command line free of anything but GUIDs.
pub fn is_msi_product(key: &str) -> bool {
    key.len() == 38
        && key.starts_with('{')
        && key.ends_with('}')
        && key[1..37].bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// The elevated half of the removals: `msiexec /x` each product.
pub fn msi_uninstall(products: &[String]) -> Result<bool> {
    let mut ok = true;
    for product in products {
        if !is_msi_product(product) {
            bail!("{product:?} is not an MSI product code");
        }
        println!("msiexec /x {product}");
        let code = sys::run_raw(Path::new("msiexec.exe"), &format!("/x {product} /qn /norestart"), false)?;
        // 1605: already gone; 3010: removed, reboot pending.
        if !matches!(code, 0 | 1605 | 3010) {
            println!("msiexec /x {product} exited with {code}");
            ok = false;
        }
    }
    if !ok {
        // This runs in its own (elevated) window, which closes on exit.
        println!("Press Enter to close.");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
    Ok(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msi_products() {
        assert!(is_msi_product("{0B2BC4AA-1234-5678-9ABC-DEF012345678}"));
        assert!(!is_msi_product("Git_is1"));
        assert!(!is_msi_product("{0B2BC4AA-1234-5678-9ABC-DEF01234567\"}"));
    }

    #[test]
    fn file_names() {
        assert_eq!(file_name("https://x/a/b/Setup-1.2.exe"), "Setup-1.2.exe");
        assert_eq!(file_name("https://x/a/Installer.msi?dl=1"), "Installer.msi");
        assert_eq!(file_name("https://x/"), "ren-download");
    }
}
