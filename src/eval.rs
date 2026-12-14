//! Switching without a builder: ren evaluates `windowsConfigurations.<host>.ren`
//! with Nix on this machine (on Windows, the flake's `nix-windows`) and writes
//! the generation itself. Nothing is built, so a generation made this way is
//! what the evaluation returns: the manifest, and the text of the files it
//! names.
//!
//! ```nix
//! windowsConfigurations.desktop.ren = {
//!   manifest = {
//!     ren = 1;
//!     revision = self.rev or self.dirtyRev or null;
//!     files = [ { src = "zed.json"; dst = "%APPDATA%\\Zed\\settings.json"; } ];
//!   };
//!   files."zed.json" = builtins.toJSON { theme = "One Dark"; };
//! };
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Stdio;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::generation::{MANIFEST, safe_relative};
use crate::unix;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evaluated {
    /// `ren-generation.json`, as Nix wrote it.
    pub manifest: serde_json::Map<String, serde_json::Value>,
    /// Generation-relative name → contents.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
}

pub struct Evaluation {
    pub generation: Evaluated,
    /// Stands where a store path would: the same evaluation is the same generation.
    pub identity: String,
}

pub fn evaluate(cfg: &Config) -> Result<Evaluation> {
    let (flake, host) = cfg.target()?;
    // A local flake is evaluated from inside it, as `.`: a drive letter in a
    // flake reference is not something every Nix reads the same way.
    let dir = unix::local_path(flake, &|k| std::env::var_os(k));
    let reference = if dir.is_some() { "." } else { flake };
    let attr = format!("{reference}#windowsConfigurations.{host}.ren");
    let nix = unix::nix_program();
    crate::ui::header(&format!("Evaluating windowsConfigurations.{host} ({})", nix.display()));
    let mut c = unix::nix_command();
    c.args(["eval", "--json", &attr]).stderr(Stdio::inherit());
    if let Some(d) = &dir {
        c.current_dir(d);
    }
    let out = c
        .output()
        .with_context(|| format!("running {} (on Windows: unpack nix-windows beside ren.exe)", nix.display()))?;
    ensure!(out.status.success(), "evaluating {attr} failed (see above)");
    parse(&out.stdout)
}

pub fn parse(json: &[u8]) -> Result<Evaluation> {
    let generation: Evaluated =
        serde_json::from_slice(json).context("windowsConfigurations.<host>.ren is not { manifest; files; }")?;
    let mut seen = BTreeSet::new();
    for name in generation.files.keys() {
        ensure!(safe_relative(name) && name != MANIFEST, "files.{name:?} is not a plain path inside the generation");
        // NTFS would make one of them the other.
        let folded = name.replace('\\', "/").to_lowercase();
        ensure!(seen.insert(folded), "files.{name:?} differs from another file only in case or separators");
    }
    let digest = Sha256::digest(json);
    let identity = format!("eval:sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>());
    Ok(Evaluation { generation, identity })
}

impl Evaluated {
    /// Every file, then the manifest; `Store::add` checks the result.
    pub fn write(&self, dir: &Path) -> Result<()> {
        fs::create_dir_all(dir)?;
        for (name, text) in &self.files {
            let p = dir.join(name);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&p, text).with_context(|| format!("writing {}", p.display()))?;
        }
        fs::write(dir.join(MANIFEST), serde_json::to_vec_pretty(&self.manifest)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_a_generation_from_an_evaluation() {
        let json =
            br#"{"manifest":{"ren":1,"files":[{"src":"a/b.json","dst":"%APPDATA%\\x"}]},"files":{"a/b.json":"{}"}}"#;
        let ev = parse(json).unwrap();
        assert!(ev.identity.starts_with("eval:sha256:") && ev.identity.len() == 12 + 64);
        assert_eq!(parse(json).unwrap().identity, ev.identity);
        let tmp = tempfile::tempdir().unwrap();
        ev.generation.write(tmp.path()).unwrap();
        assert_eq!(fs::read_to_string(tmp.path().join("a").join("b.json")).unwrap(), "{}");
        let m = crate::generation::Manifest::load(tmp.path()).unwrap();
        assert_eq!(m.files[0].dst, "%APPDATA%\\x");
    }

    #[test]
    fn refuses_files_that_would_escape_or_collide() {
        let one = |files: &str| format!(r#"{{"manifest":{{"ren":1}},"files":{files}}}"#);
        for bad in [
            r#"{"../x":""}"#,
            r#"{"C:\\x":""}"#,
            r#"{"/x":""}"#,
            r#"{"ren-generation.json":""}"#,
            r#"{"A.txt":"","a.txt":""}"#,
            r#"{"d/x":"","d\\x":""}"#,
        ] {
            assert!(parse(one(bad).as_bytes()).is_err(), "{bad}");
        }
        assert!(parse(br#"{"manifest":{"ren":1},"extra":1}"#).is_err());
        assert!(parse(br#"{"manifest":{"ren":1}}"#).is_ok());
    }
}
