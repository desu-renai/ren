//! Destination templates (`%APPDATA%\Zed\settings.json`) and ren's own
//! directories.

use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};

/// `%VAR%` expansion against `lookup`; unknown variables stay as written, as
/// ExpandEnvironmentStrings leaves them.
pub fn expand_env(text: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match lookup(name) {
                    Some(v) => out.push_str(&v),
                    None => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A manifest destination as an absolute path. Unlike [`expand_env`], an
/// unknown variable is an error: a directory literally named `%APPDATA%` is
/// never what was meant. Backslashes become `/` off Windows (for tests).
pub fn expand_path(template: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf> {
    let missing = std::cell::RefCell::new(None);
    let expanded = expand_env(template, &|name| {
        let v = lookup(name);
        if v.is_none() {
            missing.borrow_mut().get_or_insert_with(|| name.to_string());
        }
        v
    });
    if let Some(name) = missing.into_inner() {
        bail!("%{name}% is not set");
    }
    let expanded = if cfg!(windows) { expanded.replace('/', "\\") } else { expanded.replace('\\', "/") };
    let path = PathBuf::from(expanded);
    ensure!(path.is_absolute(), "{} is not an absolute path", path.display());
    Ok(path)
}

/// The process environment, for real activations.
pub fn env_lookup(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// `%APPDATA%\ren` on Windows, `~/.config/ren` on Linux,
/// `~/Library/Application Support/ren` on macOS. `$REN_CONFIG_DIR` overrides.
pub fn config_dir() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("REN_CONFIG_DIR") {
        return Ok(PathBuf::from(d));
    }
    Ok(dirs::config_dir().context("no configuration directory for this user")?.join("ren"))
}

/// `%LOCALAPPDATA%\ren` on Windows (generations, state); `$REN_DATA_DIR`
/// overrides.
pub fn data_dir() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("REN_DATA_DIR") {
        return Ok(PathBuf::from(d));
    }
    Ok(dirs::data_local_dir().context("no local data directory for this user")?.join("ren"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_expansion() {
        let env = |n: &str| (n == "LOCALAPPDATA").then(|| "C:\\Users\\u\\AppData\\Local".to_string());
        assert_eq!(expand_env("%LOCALAPPDATA%\\x", &env), "C:\\Users\\u\\AppData\\Local\\x");
        assert_eq!(expand_env("%NOPE%\\x", &env), "%NOPE%\\x");
        assert_eq!(expand_env("100% sure", &env), "100% sure");
        assert_eq!(expand_env("a%%b", &env), "a%%b");
    }

    #[test]
    fn paths_need_known_variables() {
        let env = |n: &str| (n == "HOME").then(|| "/h".to_string());
        assert!(expand_path("%NOPE%\\x", &env).unwrap_err().to_string().contains("%NOPE%"));
        assert!(expand_path("relative\\x", &env).is_err());
        if !cfg!(windows) {
            assert_eq!(expand_path("%HOME%\\.config\\x", &env).unwrap(), PathBuf::from("/h/.config/x"));
        }
    }
}
