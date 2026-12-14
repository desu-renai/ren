//! A generation's declared app list (`apps.manifest` in its manifest), as
//! the Nix side serializes it.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Winget,
    Msstore,
    Scoop,
    Direct,
    Manual,
    /// Removals only: an MSI product found through the Uninstall keys.
    Registry,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Winget => "winget",
            Source::Msstore => "msstore",
            Source::Scoop => "scoop",
            Source::Direct => "direct",
            Source::Manual => "manual",
            Source::Registry => "registry",
        }
    }
}

/// One entry of `apps` or `remove`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct App {
    pub name: String,
    pub source: Source,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default, deserialize_with = "regexes")]
    pub detect: Vec<Regex>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub note: Option<String>,
    /// Scoop: the lower-cased directory under `scoop\apps`.
    #[serde(default)]
    pub scoop_name: Option<String>,
    /// Direct: the pinned installer.
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub args: Option<String>,
    #[serde(default)]
    pub elevated: bool,
}

impl App {
    /// `[source] Name (id)`, as the reports print it.
    pub fn label(&self) -> String {
        match &self.id {
            Some(id) => format!("[{}] {} ({id})", self.source.label(), self.name),
            None => format!("[{}] {}", self.source.label(), self.name),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub apps: Vec<App>,
    pub remove: Vec<App>,
    #[serde(deserialize_with = "regexes")]
    pub ignore: Vec<Regex>,
    #[serde(deserialize_with = "regexes")]
    pub ignore_keys: Vec<Regex>,
    pub scoop_buckets: BTreeMap<String, String>,
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let m = Self::parse(&text).with_context(|| format!("parsing {}", path.display()))?;
        m.validate().with_context(|| format!("checking {}", path.display()))?;
        Ok(m)
    }

    pub fn parse(json: &str) -> Result<Self> {
        Ok(serde_json::from_str(json)?)
    }

    /// Every app has what its tier needs; removals are Scoop or MSI entries.
    pub fn validate(&self) -> Result<()> {
        for app in &self.apps {
            let ok = match app.source {
                Source::Winget | Source::Msstore => app.id.is_some(),
                Source::Scoop => app.scoop_name.is_some(),
                Source::Direct => {
                    let sha = app.sha256.as_deref().unwrap_or_default();
                    app.url.is_some() && sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())
                }
                Source::Manual => app.note.is_some(),
                Source::Registry => bail!("{}: `registry` is for removals only", app.name),
            };
            if !ok {
                bail!("{} ({}) lacks what its source needs", app.name, app.source.label());
            }
        }
        for app in &self.remove {
            if !matches!(app.source, Source::Scoop | Source::Registry) {
                bail!("{}: removals are `scoop` or `registry`", app.name);
            }
        }
        Ok(())
    }

    pub fn apps_from(&self, source: Source) -> impl Iterator<Item = &App> {
        self.apps.iter().filter(move |a| a.source == source)
    }
}

/// The patterns apps.nix writes are .NET regexes matched with PowerShell's
/// `-match`: case-insensitive. Everything they use is in the `regex` syntax.
fn regexes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Regex>, D::Error> {
    let raw = Vec::<String>::deserialize(d)?;
    raw.iter()
        .map(|p| {
            RegexBuilder::new(p)
                .case_insensitive(true)
                .build()
                .map_err(|e| serde::de::Error::custom(format!("pattern {p:?}: {e}")))
        })
        .collect()
}

pub fn any_match(text: &str, patterns: &[Regex]) -> bool {
    patterns.iter().any(|p| p.is_match(text))
}
