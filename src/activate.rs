//! Activation: making the machine match a generation's manifest.
//!
//! - **Owned** files are ren's and are rewritten on every switch. Whatever is
//!   found there that ren did not write (a file from before ren, or an edit
//!   made since) is copied to `<file>.ren-backup` first. Owned files that a
//!   newer generation no longer lists are deleted, but only while they still
//!   hold what ren wrote.
//! - **Includes** add one block, once, to a file the user owns, in that file's
//!   own line endings. The file is rewritten in place so its ACL stays.
//! - **Merges** run a jq operation over a JSON file a program also writes;
//!   the original is backed up once, since comments do not survive.
//!
//! Nothing here is Windows-specific, so the tests run anywhere: destinations
//! are expanded through an injected variable lookup.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::generation::{Manifest, Position, State};
use crate::paths::expand_path;

pub struct Activation<'a> {
    pub gen_dir: &'a Path,
    pub manifest: &'a Manifest,
    pub lookup: &'a dyn Fn(&str) -> Option<String>,
    pub dry_run: bool,
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub written: Vec<PathBuf>,
    pub unchanged: usize,
    pub backups: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    pub failures: Vec<String>,
}

impl Activation<'_> {
    /// Applies the manifest and updates `state` (owned files, merge
    /// backups). Per-file problems are collected in [`Outcome::failures`] and
    /// do not stop the rest.
    pub fn run(&self, state: &mut State) -> Outcome {
        let mut out = Outcome::default();
        let mut owned: BTreeMap<String, String> = BTreeMap::new();

        for f in &self.manifest.files {
            let r = expand_path(&f.dst, self.lookup)
                .and_then(|dst| self.deploy(&self.gen_dir.join(&f.src), &dst, state, &mut owned, &mut out));
            if let Err(e) = r {
                out.failures.push(format!("{}: {e:#}", f.dst));
            }
        }

        for group in &self.manifest.profile_files {
            for root in &group.roots {
                let dirs = match expand_path(root, self.lookup).map(|r| profile_dirs(&r)) {
                    Ok(d) => d,
                    Err(e) => {
                        out.failures.push(format!("{root}: {e:#}"));
                        continue;
                    }
                };
                for dir in dirs {
                    for f in &group.files {
                        let dst = dir.join(native_separators(&f.rel));
                        if let Err(e) = self.deploy(&self.gen_dir.join(&f.src), &dst, state, &mut owned, &mut out) {
                            out.failures.push(format!("{}: {e:#}", dst.display()));
                        }
                    }
                }
            }
        }

        // Owned last time, not this time: remove what is still ours untouched.
        for (key, hash) in &state.owned {
            if owned.keys().any(|k| same_path(k, key)) {
                continue;
            }
            let path = PathBuf::from(key);
            match fs::read(&path) {
                Ok(bytes) if sha256_hex(&bytes) == *hash => {
                    if !self.dry_run
                        && let Err(e) = fs::remove_file(&path)
                    {
                        out.failures.push(format!("{}: could not remove: {e}", path.display()));
                        owned.insert(key.clone(), hash.clone());
                        continue;
                    }
                    out.removed.push(path);
                }
                // Edited since, or already gone: no longer ren's.
                _ => {}
            }
        }

        for inc in &self.manifest.includes {
            let r = expand_path(&inc.dst, self.lookup).and_then(|dst| {
                let block = fs::read(self.gen_dir.join(&inc.src))?;
                self.include(&dst, &inc.marker, inc.position, &block, &mut out)
            });
            if let Err(e) = r {
                out.failures.push(format!("{}: {e:#}", inc.dst));
            }
        }

        for m in &self.manifest.merges {
            let r = expand_path(&m.dst, self.lookup).and_then(|dst| {
                if m.if_exists && !dst.is_file() {
                    return Ok(());
                }
                let static_json = fs::read_to_string(self.gen_dir.join(&m.src))?;
                self.merge(&dst, &m.op, &m.empty, &static_json, state, &mut out)
            });
            if let Err(e) = r {
                out.failures.push(format!("{}: {e:#}", m.dst));
            }
        }

        if !self.dry_run {
            state.owned = owned;
        }
        out
    }

    fn deploy(
        &self,
        src: &Path,
        dst: &Path,
        state: &State,
        owned: &mut BTreeMap<String, String>,
        out: &mut Outcome,
    ) -> Result<()> {
        let want = fs::read(src).with_context(|| format!("reading {}", src.display()))?;
        let want_hash = sha256_hex(&want);
        let key = dst.to_string_lossy().into_owned();
        if dst.is_dir() {
            bail!("is a directory");
        }
        match fs::read(dst) {
            Ok(current) if current == want => {
                owned.insert(key, want_hash);
                out.unchanged += 1;
                return Ok(());
            }
            Ok(current) => {
                if owned_hash(&state.owned, &key) != Some(&sha256_hex(&current)) {
                    self.backup(dst, out)?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("reading the current file"),
        }
        if !self.dry_run {
            write_replace(dst, &want)?;
        }
        owned.insert(key, want_hash);
        out.written.push(dst.to_path_buf());
        Ok(())
    }

    fn include(&self, dst: &Path, marker: &str, position: Position, block: &[u8], out: &mut Outcome) -> Result<()> {
        let current = match fs::read(dst) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.into()),
        };
        if contains(&current, marker.as_bytes()) {
            out.unchanged += 1;
            return Ok(());
        }
        if !current.is_empty() {
            self.backup(dst, out)?;
        }
        let block = if contains(&current, b"\r\n") { crlf(block) } else { block.to_vec() };
        let mut new = Vec::with_capacity(current.len() + block.len() + 1);
        match position {
            Position::Prepend => {
                new.extend(&block);
                new.extend(&current);
            }
            Position::Append => {
                new.extend(&current);
                if !current.is_empty() && !current.ends_with(b"\n") {
                    new.extend(if block.ends_with(b"\r\n") { &b"\r\n"[..] } else { &b"\n"[..] });
                }
                new.extend(&block);
            }
        }
        if !self.dry_run {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            // In place, not replace: the user's file keeps its ACL.
            fs::write(dst, &new)?;
        }
        out.written.push(dst.to_path_buf());
        Ok(())
    }

    fn merge(
        &self,
        dst: &Path,
        op: &str,
        empty: &str,
        static_json: &str,
        state: &mut State,
        out: &mut Outcome,
    ) -> Result<()> {
        let existing = match fs::read_to_string(dst) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let merged = crate::merge::run(op, existing.as_deref(), empty, static_json)?;
        if existing.as_deref() == Some(merged.as_str()) {
            out.unchanged += 1;
            return Ok(());
        }
        let key = state_key(dst);
        if existing.is_some() && !state.merged.contains(&key) {
            self.backup(dst, out)?;
        }
        if !self.dry_run {
            write_replace(dst, merged.as_bytes())?;
            state.merged.insert(key);
        }
        out.written.push(dst.to_path_buf());
        Ok(())
    }

    /// `<file>.ren-backup`, or `<file>.ren-backup.<YYYYmmddHHMMSS>` when that exists.
    fn backup(&self, file: &Path, out: &mut Outcome) -> Result<()> {
        let mut name = file.as_os_str().to_owned();
        name.push(".ren-backup");
        let mut target = PathBuf::from(&name);
        if target.exists() {
            name.push(format!(".{}", jiff::Zoned::now().strftime("%Y%m%d%H%M%S")));
            target = PathBuf::from(name);
        }
        if !self.dry_run {
            fs::copy(file, &target).with_context(|| format!("backing up to {}", target.display()))?;
        }
        out.backups.push(target);
        Ok(())
    }
}

/// Every profile directory a `profiles.ini` in `root` lists that exists.
fn profile_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(root.join("profiles.ini")) else { return vec![] };
    let mut dirs: Vec<PathBuf> = vec![];
    for line in text.lines() {
        let Some(p) = line.trim().strip_prefix("Path=") else { continue };
        let p = native_separators(p);
        let absolute = p.starts_with(['/', '\\']) || p.as_bytes().get(1) == Some(&b':');
        let dir = if absolute { PathBuf::from(p) } else { root.join(p) };
        if dir.is_dir() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

fn native_separators(p: &str) -> String {
    if cfg!(windows) { p.replace('/', "\\") } else { p.replace('\\', "/") }
}

/// Write to a temporary sibling, then rename over the target, so a failed
/// write never leaves half a file.
pub fn write_replace(dst: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let parent = dst.parent().context("no parent directory")?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let mut tmp = tempfile::Builder::new().prefix(".ren-").tempfile_in(parent)?;
    tmp.write_all(data)?;
    tmp.persist(dst).map_err(|e| e.error).context("replacing the file (is a program holding it open?)")?;
    Ok(())
}

/// Paths are compared case-insensitively on Windows.
/// NTFS names are case-insensitive: `C:\Users\Me\x` and `c:\users\me\x` are one file.
fn same_path(a: &str, b: &str) -> bool {
    if cfg!(windows) { a.to_lowercase() == b.to_lowercase() } else { a == b }
}

fn owned_hash<'a>(owned: &'a BTreeMap<String, String>, key: &str) -> Option<&'a String> {
    owned.iter().find(|(k, _)| same_path(k, key)).map(|(_, v)| v)
}

fn state_key(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(windows) { s.to_lowercase() } else { s.into_owned() }
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

fn crlf(block: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(block.len() + block.len() / 16);
    for (i, &b) in block.iter().enumerate() {
        if b == b'\n' && (i == 0 || block[i - 1] != b'\r') {
            out.push(b'\r');
        }
        out.push(b);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::{Include, Merge, OwnedFile, ProfileFile, ProfileFiles};

    struct Fixture {
        _tmp: tempfile::TempDir,
        gen_dir: PathBuf,
        home: PathBuf,
    }

    fn fixture(files: &[(&str, &str)]) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let gen_dir = tmp.path().join("gen");
        let home = tmp.path().join("home");
        fs::create_dir_all(gen_dir.join("files")).unwrap();
        fs::create_dir_all(&home).unwrap();
        for (name, body) in files {
            fs::write(gen_dir.join(name), body).unwrap();
        }
        Fixture { _tmp: tmp, gen_dir, home }
    }

    fn activate(fx: &Fixture, m: &Manifest, state: &mut State) -> Outcome {
        let home = fx.home.to_string_lossy().into_owned();
        let lookup = move |v: &str| (v == "USERPROFILE").then(|| home.clone());
        let out = Activation { gen_dir: &fx.gen_dir, manifest: m, lookup: &lookup, dry_run: false }.run(state);
        assert!(out.failures.is_empty(), "{:?}", out.failures);
        out
    }

    fn owned(src: &str, dst: &str) -> OwnedFile {
        OwnedFile { src: src.into(), dst: dst.into() }
    }

    #[test]
    fn owned_files_back_up_foreign_content_once() {
        let fx = fixture(&[("files/a", "new\n")]);
        let dst = fx.home.join(".config/x.toml");
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, "mine\n").unwrap();
        let m =
            Manifest { ren: 1, files: vec![owned("files/a", r"%USERPROFILE%\.config\x.toml")], ..Default::default() };
        let mut st = State::default();

        let out = activate(&fx, &m, &mut st);
        assert_eq!(fs::read_to_string(&dst).unwrap(), "new\n");
        assert_eq!(out.backups.len(), 1);
        assert_eq!(fs::read_to_string(fx.home.join(".config/x.toml.ren-backup")).unwrap(), "mine\n");

        // Unchanged: nothing written, nothing backed up.
        let out = activate(&fx, &m, &mut st);
        assert_eq!((out.written.len(), out.backups.len(), out.unchanged), (0, 0, 1));

        // Edited on the machine: backed up again (timestamped) and replaced.
        fs::write(&dst, "edited\n").unwrap();
        let out = activate(&fx, &m, &mut st);
        assert_eq!(out.backups.len(), 1);
        assert!(out.backups[0].to_string_lossy().contains(".ren-backup."));
        assert_eq!(fs::read_to_string(&dst).unwrap(), "new\n");
    }

    #[test]
    fn our_own_previous_version_is_replaced_without_backup() {
        let fx = fixture(&[("files/a", "v1"), ("files/b", "v2")]);
        let mut st = State::default();
        let m1 = Manifest { ren: 1, files: vec![owned("files/a", r"%USERPROFILE%\f")], ..Default::default() };
        let m2 = Manifest { ren: 1, files: vec![owned("files/b", r"%USERPROFILE%\f")], ..Default::default() };
        activate(&fx, &m1, &mut st);
        let out = activate(&fx, &m2, &mut st);
        assert!(out.backups.is_empty());
        assert_eq!(fs::read_to_string(fx.home.join("f")).unwrap(), "v2");
    }

    #[test]
    fn dropped_files_are_removed_only_if_untouched() {
        let fx = fixture(&[("files/a", "a"), ("files/b", "b")]);
        let mut st = State::default();
        let both = Manifest {
            ren: 1,
            files: vec![owned("files/a", r"%USERPROFILE%\a"), owned("files/b", r"%USERPROFILE%\b")],
            ..Default::default()
        };
        activate(&fx, &both, &mut st);
        fs::write(fx.home.join("b"), "edited").unwrap();
        let out = activate(&fx, &Manifest { ren: 1, ..Default::default() }, &mut st);
        assert_eq!(out.removed, [fx.home.join("a")]);
        assert!(!fx.home.join("a").exists());
        assert_eq!(fs::read_to_string(fx.home.join("b")).unwrap(), "edited");
        assert!(st.owned.is_empty());
    }

    #[test]
    fn includes_are_added_once_in_the_files_line_endings() {
        let fx = fixture(&[("files/inc", "[include]\n\tpath = x.gitconfig\n")]);
        let cfg = fx.home.join(".gitconfig");
        fs::write(&cfg, "[user]\r\n\tname = me\r\n").unwrap();
        let ssh = fx.home.join(".ssh/config");
        let m = Manifest {
            ren: 1,
            includes: vec![
                Include {
                    dst: r"%USERPROFILE%\.gitconfig".into(),
                    marker: "x.gitconfig".into(),
                    position: Position::Prepend,
                    src: "files/inc".into(),
                },
                Include {
                    dst: r"%USERPROFILE%\.ssh\config".into(),
                    marker: "x.gitconfig".into(),
                    position: Position::Append,
                    src: "files/inc".into(),
                },
            ],
            ..Default::default()
        };
        let mut st = State::default();
        let out = activate(&fx, &m, &mut st);
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "[include]\r\n\tpath = x.gitconfig\r\n[user]\r\n\tname = me\r\n");
        assert_eq!(fs::read_to_string(&ssh).unwrap(), "[include]\n\tpath = x.gitconfig\n");
        // Only the non-empty pre-existing file was backed up.
        assert_eq!(out.backups.len(), 1);
        let out = activate(&fx, &m, &mut st);
        assert_eq!((out.written.len(), out.unchanged), (0, 2));
    }

    #[test]
    fn merges_back_up_once_and_respect_if_exists() {
        let fx = fixture(&[("files/s.json", r#"{"theme":"Renai"}"#)]);
        let zed = fx.home.join("zed.json");
        fs::write(&zed, "// mine\n{\"theme\":\"One\",\"x\":1}").unwrap();
        let merge = |dst: &str, if_exists| Merge {
            dst: dst.into(),
            src: "files/s.json".into(),
            op: "$dynamic * $static".into(),
            empty: "{}".into(),
            if_exists,
        };
        let m = Manifest {
            ren: 1,
            merges: vec![merge(r"%USERPROFILE%\zed.json", false), merge(r"%USERPROFILE%\wt.json", true)],
            ..Default::default()
        };
        let mut st = State::default();
        let out = activate(&fx, &m, &mut st);
        assert_eq!(out.backups.len(), 1);
        assert!(!fx.home.join("wt.json").exists());
        let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&zed).unwrap()).unwrap();
        assert_eq!(v, serde_json::json!({"theme":"Renai","x":1}));
        // The program changes it; the next merge keeps that without a new backup.
        fs::write(&zed, r#"{"theme":"One","x":2}"#).unwrap();
        let out = activate(&fx, &m, &mut st);
        assert!(out.backups.is_empty());
        assert_eq!(serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&zed).unwrap()).unwrap()["x"], 2);
    }

    #[test]
    fn profile_files_go_into_every_listed_profile() {
        let fx = fixture(&[("files/user.js", "user_pref(\"a\", 1);\n")]);
        let ff = fx.home.join("Firefox");
        fs::create_dir_all(ff.join("Profiles/abc.default")).unwrap();
        let abs = fx.home.join("elsewhere");
        fs::create_dir_all(&abs).unwrap();
        let ini = format!(
            "[Profile0]\r\nName=default\r\nIsRelative=1\r\nPath=Profiles/abc.default\r\n\r\n[Profile1]\r\nIsRelative=0\r\nPath={}\r\n\r\n[Profile2]\r\nPath=Profiles/gone\r\n",
            abs.display()
        );
        fs::write(ff.join("profiles.ini"), ini).unwrap();
        let m = Manifest {
            ren: 1,
            profile_files: vec![ProfileFiles {
                roots: vec![r"%USERPROFILE%\Firefox".into(), r"%USERPROFILE%\NoSuchBrowser".into()],
                files: vec![ProfileFile { src: "files/user.js".into(), rel: "user.js".into() }],
            }],
            ..Default::default()
        };
        let out = activate(&fx, &m, &mut State::default());
        assert_eq!(out.written.len(), 2);
        assert!(ff.join("Profiles/abc.default/user.js").is_file() && abs.join("user.js").is_file());
    }

    #[test]
    fn dry_run_changes_nothing() {
        let fx = fixture(&[("files/a", "new")]);
        fs::write(fx.home.join("f"), "old").unwrap();
        let m = Manifest { ren: 1, files: vec![owned("files/a", r"%USERPROFILE%\f")], ..Default::default() };
        let home = fx.home.to_string_lossy().into_owned();
        let lookup = move |v: &str| (v == "USERPROFILE").then(|| home.clone());
        let mut st = State::default();
        let out = Activation { gen_dir: &fx.gen_dir, manifest: &m, lookup: &lookup, dry_run: true }.run(&mut st);
        assert_eq!((out.written.len(), out.backups.len()), (1, 1));
        assert_eq!(fs::read_to_string(fx.home.join("f")).unwrap(), "old");
        assert!(!fx.home.join("f.ren-backup").exists() && st.owned.is_empty());
    }

    #[test]
    fn unknown_variables_fail_that_file_only() {
        let fx = fixture(&[("files/a", "a")]);
        let m = Manifest {
            ren: 1,
            files: vec![owned("files/a", r"%NOPE%\a"), owned("files/a", r"%USERPROFILE%\a")],
            ..Default::default()
        };
        let home = fx.home.to_string_lossy().into_owned();
        let lookup = move |v: &str| (v == "USERPROFILE").then(|| home.clone());
        let out = Activation { gen_dir: &fx.gen_dir, manifest: &m, lookup: &lookup, dry_run: false }
            .run(&mut State::default());
        assert_eq!(out.failures.len(), 1);
        assert!(fx.home.join("a").is_file());
    }
}
