//! A generation: one built configuration for a Windows machine, unpacked from
//! the store path `windowsConfigurations.<host>` builds. Its root holds
//! `ren-generation.json` (the [`Manifest`]) and the payload files it names.
//!
//! Generations live in `<data>/generations/<n>`, numbered like NixOS
//! profiles; `<data>/state.json` remembers which is current and what ren
//! wrote where.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

pub const MANIFEST: &str = "ren-generation.json";
/// The manifest version this ren reads.
pub const FORMAT: u32 = 1;

/// `ren-generation.json`. Every `src` is relative to the generation root.
/// Destinations are Windows paths and may use `%VARIABLE%`s, expanded at
/// activation (`%USERPROFILE%`, `%APPDATA%`, `%LOCALAPPDATA%`, ...).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    pub ren: u32,
    #[serde(default)]
    pub host: Option<String>,
    /// The flake revision it was built from, when known.
    #[serde(default)]
    pub revision: Option<String>,
    /// Files ren owns: rewritten on every switch, with what was there backed
    /// up first unless ren wrote it.
    #[serde(default)]
    pub files: Vec<OwnedFile>,
    /// Owned files placed into every profile a `profiles.ini` lists
    /// (Firefox, Thunderbird, LibreWolf...).
    #[serde(default)]
    pub profile_files: Vec<ProfileFiles>,
    /// Blocks added once to files the user owns.
    #[serde(default)]
    pub includes: Vec<Include>,
    /// Nix settings merged into JSON files programs also write.
    #[serde(default)]
    pub merges: Vec<Merge>,
    /// Declared apps (see `ren apps`).
    #[serde(default)]
    pub apps: Option<Apps>,
    /// The hub (commands and theme, see `hub`) while this generation is current.
    #[serde(default)]
    pub hub: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OwnedFile {
    pub src: String,
    pub dst: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProfileFiles {
    /// Directories holding a `profiles.ini`; missing ones are skipped.
    pub roots: Vec<String>,
    pub files: Vec<ProfileFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProfileFile {
    pub src: String,
    /// Relative to the profile directory.
    pub rel: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Position {
    Prepend,
    Append,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Include {
    pub dst: String,
    /// Present in the file once the block is there; nothing is added then.
    pub marker: String,
    pub position: Position,
    pub src: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Merge {
    pub dst: String,
    /// JSON: the Nix side, `$static` in `op`.
    pub src: String,
    /// A jq program (run by jaq) over `$dynamic` (the file, read as JSON5)
    /// and `$static`; its output is written back.
    pub op: String,
    /// `$dynamic` when the file does not exist.
    #[serde(default = "empty_object")]
    pub empty: String,
    /// Leave the file alone unless it already exists.
    #[serde(default)]
    pub if_exists: bool,
}

fn empty_object() -> String {
    "{}".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Apps {
    /// The app list (see `apps::manifest`).
    pub manifest: String,
    /// A WinGet configuration for the winget/msstore tiers.
    #[serde(default)]
    pub winget: Option<String>,
}

impl Manifest {
    pub fn load(gen_dir: &Path) -> Result<Self> {
        let path = gen_dir.join(MANIFEST);
        let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let m: Manifest = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        ensure!(m.ren == FORMAT, "{} is format {}, this ren reads {FORMAT}; update ren", path.display(), m.ren);
        for src in m.sources() {
            let p = gen_dir.join(src);
            ensure!(safe_relative(src) && p.is_file(), "{}: {src:?} is not a file in the generation", path.display());
        }
        // The marker is how a later activation sees the block is already there;
        // a block without it would be added again every time.
        for inc in &m.includes {
            let block = fs::read(gen_dir.join(&inc.src))?;
            ensure!(
                !inc.marker.is_empty() && block.windows(inc.marker.len()).any(|w| w == inc.marker.as_bytes()),
                "{}: the include for {} does not contain its marker {:?}",
                path.display(),
                inc.dst,
                inc.marker
            );
        }
        Ok(m)
    }

    fn sources(&self) -> impl Iterator<Item = &str> {
        let files = self.files.iter().map(|f| f.src.as_str());
        let profiles = self.profile_files.iter().flat_map(|p| p.files.iter().map(|f| f.src.as_str()));
        let includes = self.includes.iter().map(|i| i.src.as_str());
        let merges = self.merges.iter().map(|m| m.src.as_str());
        let apps = self.apps.iter().flat_map(|a| std::iter::once(a.manifest.as_str()).chain(a.winget.as_deref()));
        files.chain(profiles).chain(includes).chain(merges).chain(apps).chain(self.hub.as_deref())
    }
}

pub fn safe_relative(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with(['/', '\\'])
        && !p.contains(':')
        && p.split(['/', '\\']).all(|c| c != ".." && !c.is_empty())
}

/// `<data>/state.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    #[serde(default)]
    pub current: Option<u32>,
    #[serde(default)]
    pub generations: Vec<Record>,
    /// Owned files: expanded path -> SHA-256 of what ren last wrote there.
    #[serde(default)]
    pub owned: BTreeMap<String, String>,
    /// Merge targets whose original was already backed up.
    #[serde(default)]
    pub merged: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub number: u32,
    pub store_path: Option<String>,
    pub revision: Option<String>,
    /// Seconds since the Unix epoch.
    pub created: u64,
}

/// ren's data directory and the generations in it.
pub struct Store {
    pub root: PathBuf,
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Store { root }
    }

    pub fn gen_dir(&self, n: u32) -> PathBuf {
        self.root.join("generations").join(n.to_string())
    }

    fn state_path(&self) -> PathBuf {
        self.root.join("state.json")
    }

    pub fn load_state(&self) -> Result<State> {
        match fs::read_to_string(self.state_path()) {
            Ok(text) => serde_json::from_str(&text).with_context(|| format!("parsing {}", self.state_path().display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.state_path().display())),
        }
    }

    pub fn save_state(&self, state: &State) -> Result<()> {
        fs::create_dir_all(&self.root)?;
        let tmp = self.root.join("state.json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(state)? + "\n")?;
        fs::rename(&tmp, self.state_path()).with_context(|| format!("writing {}", self.state_path().display()))
    }

    /// The generation already unpacked from `store_path`, if any.
    pub fn find(&self, state: &State, store_path: &str) -> Option<u32> {
        state
            .generations
            .iter()
            .rev()
            .find(|r| r.store_path.as_deref() == Some(store_path) && self.gen_dir(r.number).is_dir())
            .map(|r| r.number)
    }

    /// Adds a generation from a directory `fill` populates; nothing is
    /// recorded unless `fill` succeeds and the manifest loads.
    pub fn add(
        &self,
        state: &mut State,
        store_path: Option<String>,
        fill: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<u32> {
        let number = state.generations.iter().map(|r| r.number).max().unwrap_or(0) + 1;
        let dir = self.gen_dir(number);
        let tmp = self.root.join("generations").join(format!(".{number}.partial"));
        if tmp.exists() {
            fs::remove_dir_all(&tmp)?;
        }
        if dir.exists() {
            bail!("{} exists but is not in state.json; move it away", dir.display());
        }
        fs::create_dir_all(tmp.parent().unwrap())?;
        let result = fill(&tmp).and_then(|()| Manifest::load(&tmp));
        let manifest = match result {
            Ok(m) => m,
            Err(e) => {
                let _ = fs::remove_dir_all(&tmp);
                return Err(e);
            }
        };
        fs::rename(&tmp, &dir)?;
        state.generations.push(Record { number, store_path, revision: manifest.revision, created: now() });
        Ok(number)
    }

    /// Deletes all but the newest `keep` generations, never the current one.
    pub fn gc(&self, state: &mut State, keep: usize) -> Result<Vec<u32>> {
        let mut numbers: Vec<u32> = state.generations.iter().map(|r| r.number).collect();
        numbers.sort_unstable();
        let cut = numbers.len().saturating_sub(keep);
        let doomed: Vec<u32> = numbers[..cut].iter().copied().filter(|&n| Some(n) != state.current).collect();
        for &n in &doomed {
            let dir = self.gen_dir(n);
            if dir.exists() {
                fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
            }
        }
        state.generations.retain(|r| !doomed.contains(&r.number));
        Ok(doomed)
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_rejects_escaping_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let m = r#"{"ren":1,"files":[{"src":"../x","dst":"%USERPROFILE%\\x"}]}"#;
        fs::write(tmp.path().join(MANIFEST), m).unwrap();
        assert!(Manifest::load(tmp.path()).is_err());
    }

    #[test]
    fn manifest_rejects_includes_without_their_marker() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("inc"), ". ren.ps1\n").unwrap();
        let m = |marker: &str| {
            format!(
                r#"{{"ren":1,"includes":[{{"dst":"%USERPROFILE%\\p.ps1","marker":"{marker}","position":"append","src":"inc"}}]}}"#
            )
        };
        fs::write(tmp.path().join(MANIFEST), m("# ren")).unwrap();
        assert!(Manifest::load(tmp.path()).unwrap_err().to_string().contains("marker"));
        fs::write(tmp.path().join(MANIFEST), m("")).unwrap();
        assert!(Manifest::load(tmp.path()).is_err());
        fs::write(tmp.path().join(MANIFEST), m("ren.ps1")).unwrap();
        assert!(Manifest::load(tmp.path()).is_ok());
    }

    #[test]
    fn manifest_rejects_future_format() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(MANIFEST), r#"{"ren":2}"#).unwrap();
        let err = Manifest::load(tmp.path()).unwrap_err().to_string();
        assert!(err.contains("update ren"), "{err}");
    }

    #[test]
    fn add_and_gc() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().to_path_buf());
        let mut st = State::default();
        let write = |d: &Path| -> Result<()> {
            fs::create_dir_all(d)?;
            fs::write(d.join(MANIFEST), r#"{"ren":1}"#)?;
            Ok(())
        };
        for i in 0..4 {
            let n = store.add(&mut st, Some(format!("/nix/store/{i}")), write).unwrap();
            st.current = Some(n);
        }
        assert_eq!(store.find(&st, "/nix/store/2"), Some(3));
        // A failing fill leaves nothing behind.
        assert!(store.add(&mut st, None, |_| bail!("nope")).is_err());
        assert_eq!(st.generations.len(), 4);
        st.current = Some(1);
        let removed = store.gc(&mut st, 1).unwrap();
        assert_eq!(removed, [2, 3]);
        assert!(store.gen_dir(1).is_dir() && store.gen_dir(4).is_dir() && !store.gen_dir(2).exists());
    }
}
