//! `drift`: compare what is installed with apps.nix. Reports only; it never
//! installs or removes.
//!
//!   (a) installed but undeclared: in the Uninstall keys, AppX or Scoop, not
//!       claimed by any declared app and not on the ignore list. Either declare
//!       it in apps.nix or uninstall it.
//!   (b) declared but missing: `apply` installs these (manual tier: by hand).
//!   (c) marked for removal but still installed: `apply` removes these.
//!
//! Uses the registry rather than `winget list`: winget only sees what it can
//! correlate, and Scoop and pinned installers are not winget's at all. The IDs
//! `winget export` reports also count as installed for the winget/msstore
//! apps, for installs that renamed themselves.

use std::collections::HashSet;
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::inventory::{self, existing_path};
use super::manifest::{Manifest, Source};
use super::sys;
use crate::ui::warn;

pub fn run(m: &Manifest, use_winget: bool) -> Result<bool> {
    let inv = sys::inventory();
    let ids = if use_winget {
        winget_ids().unwrap_or_else(|e| {
            warn(&format!("winget export failed ({e:#}); using the registry only"));
            HashSet::new()
        })
    } else {
        HashSet::new()
    };
    let d = inventory::drift(m, &inv, &ids, &existing_path);

    println!("Declared apps present: {} of {}", d.present, m.apps.len());

    crate::ui::section(&format!("Installed but undeclared ({})", d.undeclared.len()));
    for i in &d.undeclared {
        let v = if i.version.is_empty() { String::new() } else { format!(" {}", i.version) };
        println!("  [{}] {}{v}", i.origin, i.name);
    }

    crate::ui::section(&format!("Declared but missing ({})", d.missing.len()));
    for app in &d.missing {
        let note = match (&app.source, &app.note) {
            (Source::Manual, Some(n)) => format!(" - {n}"),
            _ => String::new(),
        };
        println!("  {}{note}", app.label());
    }

    crate::ui::section(&format!("Marked for removal, still installed ({})", d.to_remove.len()));
    for i in &d.to_remove {
        println!("  [{}] {}", i.origin, i.name);
    }

    Ok(d.is_clean())
}

/// Lower-cased IDs of everything winget correlates to a source.
fn winget_ids() -> Result<HashSet<String>> {
    let winget = sys::which("winget").context("winget not on PATH")?;
    let file = std::env::temp_dir().join("ren.winget-export.json");
    let code = sys::status(
        Command::new(winget)
            .args(["export", "--output"])
            .arg(&file)
            .args(["--accept-source-agreements"])
            .stdout(std::process::Stdio::null()),
    )?;
    let text = std::fs::read_to_string(&file);
    let _ = std::fs::remove_file(&file);
    if code != 0 {
        bail!("exited with {code}");
    }
    parse_export(&text?)
}

fn parse_export(text: &str) -> Result<HashSet<String>> {
    let v: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
    let mut ids = HashSet::new();
    for source in v["Sources"].as_array().into_iter().flatten() {
        for p in source["Packages"].as_array().into_iter().flatten() {
            if let Some(id) = p["PackageIdentifier"].as_str() {
                ids.insert(id.to_lowercase());
            }
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_winget_export() {
        let json = "\u{feff}{\"Sources\":[{\"Packages\":[{\"PackageIdentifier\":\"Git.Git\"},{\"PackageIdentifier\":\"9NBLGGH5R558\"}],\"SourceDetails\":{\"Name\":\"winget\"}}]}";
        let ids = super::parse_export(json).unwrap();
        assert!(ids.contains("git.git") && ids.contains("9nblggh5r558"));
    }
}
