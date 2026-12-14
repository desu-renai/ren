//! `config.toml` in ren's configuration directory (`%APPDATA%\ren` on
//! Windows), written by `ren init`:
//!
//! ```toml
//! host = "desktop"                               # windowsConfigurations.<host>
//! flake = "github:me/nixos-config"
//!
//! [ssh]                                          # optional: a machine with Nix that builds it;
//! host = "builder"                               # without it, Nix here evaluates it (eval.rs)
//!
//! [cache]                                        # optional: download from here first
//! url = "https://cache.example.org"
//! public-keys = ["cache.example.org-1:..."]
//! ```

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Config {
    /// The name under `windowsConfigurations` this machine switches to.
    pub host: Option<String>,
    /// The flake to build it from, as the builder sees it.
    pub flake: Option<String>,
    pub ssh: Option<Ssh>,
    pub cache: Option<Cache>,
    /// Generations to keep after a switch (the current one always stays).
    pub keep: Option<usize>,
    /// What runs commands that are neither ren's nor the hub's. Default: `nix`
    /// (with flakes on); `""` turns passthrough off.
    pub passthrough: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Ssh {
    /// Anything `ssh` accepts: a host, `user@host`, an alias from ~/.ssh/config.
    pub host: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Cache {
    pub url: String,
    /// `name:base64`, as in nix.conf's trusted-public-keys.
    pub public_keys: Vec<String>,
}

impl Config {
    pub fn path() -> Result<PathBuf> {
        Ok(crate::paths::config_dir()?.join("config.toml"))
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn load() -> Result<Self> {
        Self::load_from(&Self::path()?)
    }

    pub fn save(&self) -> Result<PathBuf> {
        let path = Self::path()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, toml::to_string_pretty(self)?)?;
        Ok(path)
    }

    /// The flake and host to evaluate here; the host is a plain attribute name.
    pub fn target(&self) -> Result<(&str, &str)> {
        let (Some(flake), Some(host)) = (self.flake.as_deref(), self.host.as_deref()) else {
            anyhow::bail!("no flake or host configured; run `ren init` first");
        };
        ensure!(!flake.is_empty() && !flake.contains(['\n', '\r', '\0']), "flake {flake:?} is not a flake reference");
        ensure!(
            !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
            "host {host:?} is not a plain attribute name"
        );
        Ok((flake, host))
    }

    /// `<flake>#windowsConfigurations.<host>`, for the SSH builder.
    pub fn installable(&self) -> Result<String> {
        let (flake, host) = self.target()?;
        // The reference crosses a remote shell; keep it to what needs no escaping.
        ensure!(!flake.contains(['\'', '\\']), "over SSH the flake must not contain quotes or backslashes");
        Ok(format!("{flake}#windowsConfigurations.{host}"))
    }

    /// What `ren init` may write: a target ren can use the way it is configured.
    pub fn check(&self) -> Result<()> {
        if self.ssh.is_some() { self.installable().map(drop) } else { self.target().map(drop) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_installable() {
        let text = "host = \"desktop\"\nflake = \"github:me/cfg\"\n[ssh]\nhost = \"builder\"\n[cache]\nurl = \"https://c\"\npublic-keys = [\"c-1:AAAA\"]\n";
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("config.toml");
        std::fs::write(&p, text).unwrap();
        let c = Config::load_from(&p).unwrap();
        assert_eq!(c.installable().unwrap(), "github:me/cfg#windowsConfigurations.desktop");
        assert_eq!(c.ssh.unwrap().host, "builder");
        assert_eq!(c.cache.unwrap().public_keys, ["c-1:AAAA"]);
    }

    #[test]
    fn rejects_unsafe_references() {
        let c = Config { host: Some("x".into()), flake: Some("github:a/b'; rm -rf ~".into()), ..Default::default() };
        assert!(c.installable().is_err());
        let c = Config { host: Some("a b".into()), flake: Some("github:a/b".into()), ..Default::default() };
        assert!(c.installable().is_err());
        assert!(Config::default().installable().is_err());
        // A Windows path is a fine flake to evaluate here; only SSH needs it unescaped.
        let mut c = Config { host: Some("desktop".into()), flake: Some("C:\\cfg".into()), ..Default::default() };
        assert_eq!(c.target().unwrap(), ("C:\\cfg", "desktop"));
        assert!(c.check().is_ok());
        c.ssh = Some(Ssh { host: "b".into() });
        assert!(c.check().is_err());
    }

    #[test]
    fn unknown_keys_are_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("config.toml");
        std::fs::write(&p, "hots = \"typo\"\n").unwrap();
        assert!(Config::load_from(&p).is_err());
    }
}
