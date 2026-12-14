//! The declarative hub: commands and a theme written in Nix (`programs.ren`
//! in the Home Manager module), as JSON:
//!
//! ```json
//! {
//!   "ren": 1,
//!   "title": "desu's hub",
//!   "theme": { "header": "bold #ff79c6", "accent": "bright-cyan", "prefix": "» " },
//!   "commands": {
//!     "deploy": { "description": "Deploy a machine", "exec": ["/nix/store/…/bin/hub", "deploy"], "group": "Fleet" }
//!   }
//! }
//! ```
//!
//! `ren deploy worker` runs `exec` with `worker` appended. ren's own commands
//! come first: a hub command may not take one of their names.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anstyle::{AnsiColor, Color, Effects, RgbColor, Style};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

/// The hub format this ren reads.
pub const FORMAT: u32 = 1;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hub {
    pub ren: u32,
    /// Shown above the command list by `ren hub`.
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub theme: Theme,
    #[serde(default)]
    pub commands: BTreeMap<String, HubCommand>,
}

/// Styles as words: `bold`, `dim`, `italic`, `underline`, a colour (`cyan`,
/// `bright-magenta`, `#ff79c6`) and `on <colour>` for the background.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Theme {
    pub header: Option<String>,
    pub section: Option<String>,
    pub success: Option<String>,
    pub warning: Option<String>,
    pub error: Option<String>,
    /// Command names in `ren hub`.
    pub accent: Option<String>,
    /// Descriptions in `ren hub`.
    pub muted: Option<String>,
    /// What starts a header line (default `== `).
    pub prefix: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubCommand {
    #[serde(default)]
    pub description: String,
    /// The program and its first arguments; the user's arguments follow.
    pub exec: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Heading it is listed under (default `Commands`).
    #[serde(default)]
    pub group: Option<String>,
}

impl Hub {
    pub fn parse(text: &str, native: &[&str]) -> Result<Hub> {
        let hub: Hub = serde_json::from_str(text)?;
        ensure!(hub.ren == FORMAT, "hub format {} is not {FORMAT}; update ren", hub.ren);
        for (name, cmd) in &hub.commands {
            ensure!(
                !name.is_empty()
                    && name.starts_with(|c: char| c.is_ascii_lowercase())
                    && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "hub command {name:?}: names are lowercase letters, digits and dashes"
            );
            ensure!(!native.contains(&name.as_str()), "hub command {name:?} has the name of a ren command");
            ensure!(cmd.exec.first().is_some_and(|p| !p.is_empty()), "hub command {name:?} has nothing to run");
        }
        hub.theme.styles().context("theme")?;
        Ok(hub)
    }

    pub fn load(path: &Path, native: &[&str]) -> Result<Hub> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text, native).with_context(|| format!("in {}", path.display()))
    }

    /// The commands by group, groups and commands in name order.
    pub fn groups(&self) -> BTreeMap<&str, Vec<(&str, &HubCommand)>> {
        let mut groups: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        for (name, cmd) in &self.commands {
            groups.entry(cmd.group.as_deref().unwrap_or("Commands")).or_default().push((name.as_str(), cmd));
        }
        groups
    }

    /// Plain text for the end of `ren --help`.
    pub fn help(&self) -> String {
        let width = self.commands.keys().map(String::len).max().unwrap_or(0);
        let mut out = String::new();
        for (group, cmds) in self.groups() {
            out.push_str(&format!("{group} (hub):\n"));
            for (name, cmd) in cmds {
                out.push_str(&format!("  {name:width$}  {}\n", cmd.description));
            }
            out.push('\n');
        }
        out.trim_end().to_string()
    }
}

/// Where the hub is: `$REN_HUB`, else the current Windows generation's, else
/// `<config>/hub.json`. None when there is none.
pub fn locate(generation_hub: impl FnOnce() -> Option<PathBuf>) -> Result<Option<PathBuf>> {
    if let Some(p) = std::env::var_os("REN_HUB").filter(|p| !p.is_empty()) {
        return Ok(Some(PathBuf::from(p)));
    }
    if let Some(p) = generation_hub() {
        return Ok(Some(p));
    }
    let p = crate::paths::config_dir()?.join("hub.json");
    Ok(p.is_file().then_some(p))
}

/// Runs a hub command with the user's arguments; its exit code. On Unix ren
/// becomes the command, so signals and the terminal are its own.
pub fn run(name: &str, cmd: &HubCommand, args: &[OsString]) -> Result<i32> {
    let mut c = std::process::Command::new(&cmd.exec[0]);
    c.args(&cmd.exec[1..]).args(args).envs(&cmd.env);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = c.exec();
        bail!("running hub command {name} ({}): {e}", cmd.exec[0]);
    }
    #[cfg(not(unix))]
    {
        let status = c.status().with_context(|| format!("running hub command {name} ({})", cmd.exec[0]))?;
        Ok(status.code().unwrap_or(1))
    }
}

/// The theme, resolved: every role has a style.
#[derive(Debug, Clone)]
pub struct Styles {
    pub header: Style,
    pub section: Style,
    pub success: Style,
    pub warning: Style,
    pub error: Style,
    pub accent: Style,
    pub muted: Style,
    pub prefix: String,
}

impl Default for Styles {
    fn default() -> Self {
        let fg = |c: AnsiColor| Style::new().fg_color(Some(c.into()));
        Styles {
            header: fg(AnsiColor::Cyan).bold(),
            section: fg(AnsiColor::Yellow).bold(),
            success: fg(AnsiColor::Green).bold(),
            warning: fg(AnsiColor::Yellow),
            error: fg(AnsiColor::Red).bold(),
            accent: fg(AnsiColor::Cyan).bold(),
            muted: Style::new(),
            prefix: "== ".into(),
        }
    }
}

impl Theme {
    pub fn styles(&self) -> Result<Styles> {
        let mut s = Styles::default();
        let set = |slot: &mut Style, spec: &Option<String>, role: &str| -> Result<()> {
            if let Some(spec) = spec {
                *slot = parse_style(spec).with_context(|| format!("{role}: {spec:?}"))?;
            }
            Ok(())
        };
        set(&mut s.header, &self.header, "header")?;
        set(&mut s.section, &self.section, "section")?;
        set(&mut s.success, &self.success, "success")?;
        set(&mut s.warning, &self.warning, "warning")?;
        set(&mut s.error, &self.error, "error")?;
        set(&mut s.accent, &self.accent, "accent")?;
        set(&mut s.muted, &self.muted, "muted")?;
        if let Some(p) = &self.prefix {
            s.prefix = p.clone();
        }
        Ok(s)
    }
}

/// `bold bright-magenta on #202020`.
pub fn parse_style(spec: &str) -> Result<Style> {
    let mut style = Style::new();
    let mut words = spec.split_whitespace();
    while let Some(word) = words.next() {
        let lower = word.to_ascii_lowercase();
        style = match lower.as_str() {
            "bold" => style.effects(style.get_effects() | Effects::BOLD),
            "dim" => style.effects(style.get_effects() | Effects::DIMMED),
            "italic" => style.effects(style.get_effects() | Effects::ITALIC),
            "underline" => style.effects(style.get_effects() | Effects::UNDERLINE),
            "on" => {
                let bg = words.next().context("`on` needs a colour")?;
                style.bg_color(Some(parse_color(bg)?))
            }
            _ => style.fg_color(Some(parse_color(&lower)?)),
        };
    }
    Ok(style)
}

fn parse_color(word: &str) -> Result<Color> {
    let word = word.to_ascii_lowercase();
    if let Some(hex) = word.strip_prefix('#') {
        ensure!(hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()), "{word:?} is not #rrggbb");
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap();
        return Ok(RgbColor(byte(0), byte(2), byte(4)).into());
    }
    let (bright, base) = match word.strip_prefix("bright-") {
        Some(b) => (true, b),
        None => (false, word.as_str()),
    };
    let c = match base {
        "black" => AnsiColor::Black,
        "red" => AnsiColor::Red,
        "green" => AnsiColor::Green,
        "yellow" => AnsiColor::Yellow,
        "blue" => AnsiColor::Blue,
        "magenta" => AnsiColor::Magenta,
        "cyan" => AnsiColor::Cyan,
        "white" => AnsiColor::White,
        _ => bail!("unknown colour or effect {word:?}"),
    };
    Ok(if bright { c.bright(true) } else { c }.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NATIVE: &[&str] = &["switch", "hub"];

    #[test]
    fn parses_commands_and_theme() {
        let hub = Hub::parse(
            r##"{"ren":1,"title":"t","theme":{"header":"bold #ff79c6","accent":"bright-cyan on black","prefix":"» "},
                "commands":{"deploy":{"description":"Deploy","exec":["hub","deploy"],"group":"Fleet"},
                            "notify":{"exec":["hub","notify"],"env":{"A":"b"}}}}"##,
            NATIVE,
        )
        .unwrap();
        let s = hub.theme.styles().unwrap();
        assert_eq!(s.prefix, "» ");
        assert_eq!(s.header, Style::new().bold().fg_color(Some(RgbColor(0xff, 0x79, 0xc6).into())));
        assert_eq!(
            s.accent,
            Style::new().fg_color(Some(AnsiColor::BrightCyan.into())).bg_color(Some(AnsiColor::Black.into()))
        );
        let groups = hub.groups();
        assert_eq!(groups.keys().copied().collect::<Vec<_>>(), ["Commands", "Fleet"]);
        assert!(hub.help().contains("Fleet (hub):\n  deploy  Deploy"));
    }

    #[test]
    fn rejects_what_would_misbehave() {
        let one = |name: &str, exec: &str| format!(r#"{{"ren":1,"commands":{{"{name}":{{"exec":{exec}}}}}}}"#);
        assert!(Hub::parse(&one("switch", r#"["x"]"#), NATIVE).unwrap_err().to_string().contains("ren command"));
        assert!(Hub::parse(&one("Deploy", r#"["x"]"#), NATIVE).is_err());
        assert!(Hub::parse(&one("-x", r#"["x"]"#), NATIVE).is_err());
        assert!(Hub::parse(&one("ok", "[]"), NATIVE).is_err());
        assert!(Hub::parse(&one("ok", r#"[""]"#), NATIVE).is_err());
        assert!(Hub::parse(&one("ok-2", r#"["x"]"#), NATIVE).is_ok());
        assert!(Hub::parse(r#"{"ren":2}"#, NATIVE).is_err());
        assert!(Hub::parse(r#"{"ren":1,"theme":{"header":"blod"}}"#, NATIVE).is_err());
        assert!(Hub::parse(r#"{"ren":1,"theme":{"error":"on"}}"#, NATIVE).is_err());
        assert!(Hub::parse(r##"{"ren":1,"theme":{"error":"#12345"}}"##, NATIVE).is_err());
        assert!(Hub::parse(r#"{"ren":1,"extra":1}"#, NATIVE).is_err());
    }
}
