//! What is installed, and which of it belongs to a declared app.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use super::manifest::{App, Manifest, Source, any_match};
use crate::paths::expand_env;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Origin {
    /// HKLM Uninstall, 64-bit view.
    Hklm,
    /// HKLM Uninstall, WOW6432Node.
    Hklm32,
    /// HKCU Uninstall.
    Hkcu,
    AppX,
    Scoop,
    /// A declared `paths` entry that exists.
    Path,
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Origin::Hklm => "HKLM",
            Origin::Hklm32 => "HKLM32",
            Origin::Hkcu => "HKCU",
            Origin::AppX => "AppX",
            Origin::Scoop => "Scoop",
            Origin::Path => "Path",
        })
    }
}

/// One installed thing: an Uninstall key, an AppX package or a Scoop app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub origin: Origin,
    /// Uninstall key name, package family name, Scoop directory or the path.
    pub key: String,
    pub name: String,
    pub version: String,
}

/// The inventory items that belong to `app` (empty when it is missing).
/// Scoop apps match by directory name; everything else by `detect` against the
/// display name (Uninstall keys) or package name (AppX). Existing `paths`
/// count as well.
pub fn find_app(app: &App, inventory: &[Item], path_exists: &dyn Fn(&str) -> Option<String>) -> Vec<Item> {
    let mut hits: Vec<Item> = if app.source == Source::Scoop {
        let dir = app.scoop_name.as_deref().unwrap_or_default();
        inventory.iter().filter(|i| i.origin == Origin::Scoop && i.name.eq_ignore_ascii_case(dir)).cloned().collect()
    } else {
        inventory.iter().filter(|i| i.origin != Origin::Scoop && any_match(&i.name, &app.detect)).cloned().collect()
    };
    for path in &app.paths {
        if let Some(expanded) = path_exists(path) {
            hits.push(Item { origin: Origin::Path, key: expanded.clone(), name: expanded, version: String::new() });
        }
    }
    hits
}

/// The result of comparing the inventory with the manifest.
#[derive(Debug, Default)]
pub struct Drift {
    pub present: usize,
    pub missing: Vec<App>,
    pub undeclared: Vec<Item>,
    pub to_remove: Vec<Item>,
}

impl Drift {
    pub fn is_clean(&self) -> bool {
        self.missing.is_empty() && self.undeclared.is_empty() && self.to_remove.is_empty()
    }
}

/// `winget_ids`: lower-cased package IDs winget reports as installed; they
/// also count as present for winget/msstore apps whose install renamed itself.
pub fn drift(
    manifest: &Manifest,
    inventory: &[Item],
    winget_ids: &HashSet<String>,
    path_exists: &dyn Fn(&str) -> Option<String>,
) -> Drift {
    let mut claimed: HashSet<(Origin, String)> = HashSet::new();
    let mut out = Drift::default();

    for app in &manifest.apps {
        let hits = find_app(app, inventory, path_exists);
        claimed.extend(hits.iter().map(|h| (h.origin, h.key.clone())));
        let via_winget = matches!(app.source, Source::Winget | Source::Msstore)
            && app.id.as_ref().is_some_and(|id| winget_ids.contains(&id.to_lowercase()));
        if !hits.is_empty() || via_winget {
            out.present += 1;
        } else {
            out.missing.push(app.clone());
        }
    }

    for app in &manifest.remove {
        for hit in find_app(app, inventory, path_exists) {
            claimed.insert((hit.origin, hit.key.clone()));
            out.to_remove.push(hit);
        }
    }

    out.undeclared = inventory
        .iter()
        .filter(|i| {
            !claimed.contains(&(i.origin, i.key.clone()))
                && !any_match(&i.name, &manifest.ignore)
                && !any_match(&i.key, &manifest.ignore_keys)
        })
        .cloned()
        .collect();

    out.undeclared.sort_by_key(|a| (a.origin, a.name.to_lowercase()));
    out.missing.sort_by_key(|a| (a.source.label(), a.name.to_lowercase()));
    out.to_remove.sort_by_key(|a| (a.origin, a.name.to_lowercase()));
    out
}

/// The real-filesystem `path_exists` for `find_app`.
pub fn existing_path(path: &str) -> Option<String> {
    let expanded = expand_env(path, &|name| std::env::var(name).ok());
    Path::new(&expanded).exists().then_some(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"{
      "apps": [
        {"key":"git","name":"Git","source":"winget","id":"Git.Git","detect":["^Git$"],"paths":[]},
        {"key":"zed","name":"Zed","source":"winget","id":"ZedIndustries.Zed","detect":["^Zed$","^ZedIndustries\\.Zed$"],"paths":[]},
        {"key":"todo","name":"Microsoft To Do","source":"msstore","id":"9NBLGGH5R558","detect":["^Microsoft\\.Todos$"],"paths":[]},
        {"key":"ripgrep","name":"ripgrep","source":"scoop","id":"main/ripgrep","bucket":"main","scoopName":"ripgrep","detect":["^ripgrep"],"paths":[]},
        {"key":"tool","name":"Tool","source":"manual","detect":["^Tool$"],"paths":["%TESTROOT%\\tool"],"note":"by hand"}
      ],
      "remove": [
        {"key":"scoop-git","name":"scoop-git","source":"scoop","scoopName":"git","detect":["^scoop-git"],"paths":[]},
        {"key":"nsight","name":"NVIDIA Nsight tools","source":"registry","detect":["^NVIDIA Nsight "],"paths":[]}
      ],
      "ignore": ["^Microsoft Visual C\\+\\+ ", "^Microsoft\\."],
      "ignoreKeys": ["^Steam App \\d+$"],
      "scoopBuckets": {"main": "https://github.com/ScoopInstaller/Main"}
    }"#;

    fn item(origin: Origin, key: &str, name: &str) -> Item {
        Item { origin, key: key.into(), name: name.into(), version: String::new() }
    }

    fn no_paths(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn drift_sorts_everything_into_place() {
        let m = Manifest::parse(MANIFEST).unwrap();
        let inv = vec![
            item(Origin::Hklm, "Git_is1", "Git"),
            // Case-insensitive, like PowerShell's -match.
            item(Origin::Hkcu, "zed", "zed"),
            item(Origin::Scoop, "ripgrep", "ripgrep"),
            item(Origin::Scoop, "git", "git"),
            item(Origin::Hklm, "{0B2BC4AA-0000-0000-0000-000000000000}", "NVIDIA Nsight Systems 2025.1"),
            item(Origin::Hklm, "Steam App 438100", "VRChat"),
            item(Origin::Hklm32, "{X}", "Microsoft Visual C++ 2015 Redistributable"),
            item(Origin::AppX, "Microsoft.Todos_8wekyb3d8bbwe", "Microsoft.Todos"),
            item(Origin::Hkcu, "Spotify", "Spotify"),
        ];
        let d = drift(&m, &inv, &HashSet::new(), &no_paths);
        assert_eq!(d.present, 4);
        assert_eq!(d.missing.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["Tool"]);
        assert_eq!(d.undeclared, [item(Origin::Hkcu, "Spotify", "Spotify")]);
        let removals: Vec<_> = d.to_remove.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(removals, ["{0B2BC4AA-0000-0000-0000-000000000000}", "git"]);
        assert!(!d.is_clean());
    }

    #[test]
    fn winget_ids_and_paths_count_as_present() {
        let m = Manifest::parse(MANIFEST).unwrap();
        let ids = HashSet::from(["git.git".to_string(), "zedindustries.zed".to_string()]);
        let paths = |p: &str| (p == "%TESTROOT%\\tool").then(|| "C:\\t\\tool".to_string());
        let inv = vec![
            item(Origin::Scoop, "ripgrep", "ripgrep"),
            item(Origin::AppX, "Microsoft.Todos_8wekyb3d8bbwe", "Microsoft.Todos"),
        ];
        let d = drift(&m, &inv, &ids, &paths);
        assert_eq!(d.present, 5);
        assert!(d.is_clean(), "{d:?}");
    }

    #[test]
    fn scoop_apps_match_by_directory_only() {
        let m = Manifest::parse(MANIFEST).unwrap();
        let rg = &m.apps[3];
        let inv = vec![item(Origin::Hklm, "ripgrep", "ripgrep")];
        assert!(find_app(rg, &inv, &no_paths).is_empty());
    }
}
