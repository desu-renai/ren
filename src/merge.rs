//! Merging Nix settings into JSON files programs also write (Zed, Windows
//! Terminal...). The operation is a jq program run by jaq, as Home Manager's
//! `mkImpureConfigMerger` runs it, so the same `jqOperation` gives the same
//! result on Linux and here: `$dynamic` is the file (read as JSON5, which
//! also covers JSONC with comments and trailing commas), `$static` the Nix
//! side. Comments do not survive; activation backs the original up once.

use anyhow::{Context, Result, anyhow, bail};
use jaq_core::load::{Arena, File, Loader};
use jaq_core::{Compiler, Ctx, Vars, data, unwrap_valr};
use jaq_json::Val;

/// Runs `op` and returns the new file contents (pretty JSON plus a newline).
pub fn run(op: &str, dynamic: Option<&str>, empty: &str, static_json: &str) -> Result<String> {
    let dynamic = match dynamic {
        Some(text) => read_json5(text).context("reading the existing file")?,
        None => read_json5(empty).context("the merge's `empty` value")?,
    };
    let static_v: serde_json::Value = serde_json::from_str(static_json).context("the Nix settings")?;

    let to_val = |v: &serde_json::Value| -> Result<Val> {
        jaq_json::read::parse_single(serde_json::to_string(v)?.as_bytes()).map_err(|e| anyhow!("{e:?}"))
    };

    let defs = jaq_core::defs().chain(jaq_std::defs()).chain(jaq_json::defs());
    let funs = jaq_core::funs().chain(jaq_std::funs()).chain(jaq_json::funs());
    let arena = Arena::default();
    let modules = Loader::new(defs)
        .load(&arena, File { code: op, path: () })
        .map_err(|e| anyhow!("jq operation does not parse: {e:?}"))?;
    let filter = Compiler::default()
        .with_funs(funs)
        .with_global_vars(["$dynamic", "$static"])
        .compile(modules)
        .map_err(|e| anyhow!("jq operation does not compile: {e:?}"))?;
    let ctx = Ctx::<data::JustLut<Val>>::new(&filter.lut, Vars::new([to_val(&dynamic)?, to_val(&static_v)?]));
    let mut out = filter.id.run((ctx, Val::Null)).map(unwrap_valr);

    let result = match out.next() {
        Some(Ok(v)) => v,
        Some(Err(e)) => bail!("jq operation failed: {e}"),
        None => bail!("jq operation produced no value"),
    };
    if out.next().is_some() {
        bail!("jq operation produced more than one value");
    }
    // Through serde_json for stable 2-space pretty printing (key order kept).
    let value: serde_json::Value = serde_json::from_str(&result.to_string()).context("jq output is not JSON")?;
    Ok(serde_json::to_string_pretty(&value)? + "\n")
}

fn read_json5(text: &str) -> Result<serde_json::Value> {
    let text = text.trim_start_matches('\u{feff}');
    if text.trim().is_empty() {
        bail!("empty file");
    }
    Ok(json5::from_str(text)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_merge_keeps_program_keys_and_drops_comments() {
        let existing = "// written by Zed\n{\n  \"theme\": \"One\",\n  \"vim_mode\": true,\n  \"ui\": {\"a\": 1,},\n}";
        let out = run("$dynamic * $static", Some(existing), "{}", r#"{"theme":"Renai","ui":{"b":2}}"#).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v, serde_json::json!({"theme":"Renai","vim_mode":true,"ui":{"a":1,"b":2}}));
        assert!(out.ends_with("}\n"));
    }

    #[test]
    fn missing_file_uses_empty() {
        let out = run("$dynamic + $static", None, "[]", r#"[{"context":"Editor"}]"#).unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&out).unwrap(), serde_json::json!([{"context":"Editor"}]));
    }

    /// The Windows Terminal operation from a real configuration.
    #[test]
    fn windows_terminal_op() {
        let op = r#"
          $dynamic
          | .profiles |= (if type == "array" then { list: . } elif type == "object" then . else {} end)
          | .profiles.defaults = ((.profiles.defaults // {}) * $static.defaults)
          | .profiles.list = ((.profiles.list // []) | map(
              if .name == $static.name and .guid != $static.wtGuid and .source != null
              then .hidden = true else . end))
          | if $static.defaultProfile != null then .defaultProfile = $static.defaultProfile else . end
        "#;
        let existing = r#"{"profiles":{"list":[{"name":"NixOS","guid":"{1}","source":"Windows.Terminal.Wsl"},{"name":"NixOS","guid":"{me}"}]}}"#;
        let st = r#"{"wtGuid":"{me}","name":"NixOS","defaults":{"font":{"face":"JB"}},"defaultProfile":"{me}"}"#;
        let v: serde_json::Value = serde_json::from_str(&run(op, Some(existing), "{}", st).unwrap()).unwrap();
        assert_eq!(v["defaultProfile"], "{me}");
        assert_eq!(v["profiles"]["defaults"]["font"]["face"], "JB");
        assert_eq!(v["profiles"]["list"][0]["hidden"], true);
        assert!(v["profiles"]["list"][1].get("hidden").is_none());
    }

    #[test]
    fn errors_are_reported() {
        assert!(run("$dynamic *", None, "{}", "{}").is_err());
        assert!(run("error(\"no\")", None, "{}", "{}").is_err());
        assert!(run("$dynamic, $static", None, "{}", "{}").is_err());
        assert!(run(".", Some("not json"), "{}", "{}").is_err());
    }
}
