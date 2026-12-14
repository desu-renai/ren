//! Getting a generation onto this machine, without Nix installed here.
//!
//! - **Resolve** (`ssh`): the builder runs `nix build` on the flake and reports
//!   the store path, its NAR hash and its references. A generation must have
//!   none: it is copied out of the store, never linked into it.
//! - **Download**: from a binary cache when one is configured and has it
//!   (narinfo signature checked against the configured keys), otherwise
//!   `nix-store --dump` over the same SSH. Either way the NAR's hash is
//!   checked before anything is unpacked.
//!
//! `ssh` and `curl` are the system's own: Windows 10 and later ship both
//! (OpenSSH client, curl.exe), and they bring the user's keys, agents, proxy
//! and certificate settings with them.

use std::io::Read;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use nix_derivation::{NixHash, StoreDir};
use nix_narinfo::{Compression, NarInfo, TrustedPublicKey};
use sha2::{Digest, Sha256};

use crate::config::{Cache, Config};

/// A built generation on the builder.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub store_path: String,
    /// SHA-256 of its NAR, when the builder reported it.
    pub nar_hash: Option<[u8; 32]>,
}

/// One remote command line, safe for any POSIX-ish login shell (bash, zsh,
/// fish): single-quoted words, and nothing inside them that needs escaping.
fn remote(words: &[&str]) -> Result<String> {
    let mut out = vec![];
    for w in words {
        ensure!(!w.contains(['\'', '\\', '\n', '\r', '\0']), "{w:?} cannot be passed to the builder safely");
        out.push(format!("'{w}'"));
    }
    Ok(out.join(" "))
}

fn ssh(host: &str, command: &str) -> Command {
    let mut c = Command::new(ssh_program());
    // `--` so a host can never be read as an option.
    c.args(["-o", "BatchMode=no", "--", host, command]);
    c
}

fn ssh_program() -> String {
    if cfg!(windows)
        && let Some(root) = std::env::var_os("SystemRoot")
    {
        let p = std::path::Path::new(&root).join(r"System32\OpenSSH\ssh.exe");
        if p.exists() {
            return p.to_string_lossy().into_owned();
        }
    }
    "ssh".into()
}

/// Builds `installable` on the builder (build logs go to this terminal).
pub fn resolve(cfg: &Config) -> Result<Resolved> {
    let host = &cfg.ssh.as_ref().context("no builder configured ([ssh] host); run `ren init`")?.host;
    let installable = cfg.installable()?;
    // One connection: build, then the path, its hash and its references, one per line.
    // No quotes or backslashes, so it reads the same to sh, bash, zsh and fish.
    let script = "p=$(nix --extra-experimental-features nix-command --extra-experimental-features flakes \
                  build --no-link --print-out-paths --refresh \"$1\") \
                  && echo \"$p\" && nix-store -q --hash \"$p\" && nix-store -q --references \"$p\"";
    let command = remote(&["sh", "-c", script, "ren", &installable])?;
    crate::ui::header(&format!("Building {installable} on {host}"));
    let out = ssh(host, &command).stderr(Stdio::inherit()).output().context("running ssh")?;
    ensure!(out.status.success(), "the build on {host} failed ({})", out.status);
    parse_resolution(&String::from_utf8_lossy(&out.stdout))
}

fn parse_resolution(text: &str) -> Result<Resolved> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let store_path = lines.next().context("the builder printed no store path")?.to_string();
    crate::store_path_hash(&store_path)?;
    let hash = NixHash::parse(lines.next().context("the builder printed no hash")?)
        .map_err(|e| anyhow::anyhow!("NAR hash: {e}"))?;
    let refs: Vec<&str> = lines.filter(|r| *r != store_path).collect();
    ensure!(
        refs.is_empty(),
        "{store_path} refers to other store paths ({}); a Windows generation must be self-contained",
        refs.join(", ")
    );
    Ok(Resolved { store_path, nar_hash: Some(sha256_of(&hash)?) })
}

fn sha256_of(hash: &NixHash) -> Result<[u8; 32]> {
    hash.digest_as_bytes().try_into().map_err(|_| anyhow::anyhow!("not a SHA-256 hash"))
}

/// The NAR of `r`, from the cache if configured and present, else over SSH.
pub fn download(cfg: &Config, r: &Resolved) -> Result<Vec<u8>> {
    if let Some(cache) = &cfg.cache {
        match from_cache(cache, &r.store_path)? {
            Some(nar) => return check(nar, r),
            None => crate::ui::warn(&format!("{} is not in {}; fetching it over SSH", r.store_path, cache.url)),
        }
    }
    let host = &cfg.ssh.as_ref().context("the path is not in a cache and no builder is configured")?.host;
    let out = ssh(host, &remote(&["nix-store", "--dump", &r.store_path])?)
        .stderr(Stdio::inherit())
        .output()
        .context("running ssh")?;
    ensure!(out.status.success(), "nix-store --dump on {host} failed ({})", out.status);
    check(out.stdout, r)
}

fn check(nar: Vec<u8>, r: &Resolved) -> Result<Vec<u8>> {
    if let Some(want) = r.nar_hash {
        let got: [u8; 32] = Sha256::digest(&nar).into();
        ensure!(got == want, "the NAR of {} does not match its hash", r.store_path);
    }
    Ok(nar)
}

/// Some(NAR) when the cache has `store_path` with a trusted signature; None
/// when it does not have it at all.
pub fn from_cache(cache: &Cache, store_path: &str) -> Result<Option<Vec<u8>>> {
    let hash = crate::store_path_hash(store_path)?;
    let base = cache.url.trim_end_matches('/');
    let Some(text) = curl(&format!("{base}/{hash}.narinfo"))? else { return Ok(None) };
    let store_dir = StoreDir::default();
    let info = NarInfo::parse_in(&store_dir, &text).map_err(|e| anyhow::anyhow!("narinfo: {e}"))?;
    ensure!(info.store_path().to_string() == store_path, "the cache answered for a different path");
    let keys: Vec<TrustedPublicKey> = cache
        .public_keys
        .iter()
        .map(|k| TrustedPublicKey::parse(k).map_err(|e| anyhow::anyhow!("public key {k:?}: {e}")))
        .collect::<Result<_>>()?;
    ensure!(info.has_valid_signature(&store_dir, &keys), "{store_path}: no valid signature from a configured key");
    ensure!(
        info.references().iter().all(|r| r == info.store_path()),
        "{store_path} refers to other store paths; a Windows generation must be self-contained"
    );
    let url = if info.url().contains("://") { info.url().to_string() } else { format!("{base}/{}", info.url()) };
    let compressed = curl(&url)?.with_context(|| format!("{url}: not found"))?;
    let nar = decompress(info.compression(), &compressed)?;
    ensure!(nar.len() as u64 == info.nar_size(), "NAR size does not match the narinfo");
    let got: [u8; 32] = Sha256::digest(&nar).into();
    ensure!(got == sha256_of(info.nar_hash())?, "NAR hash does not match the narinfo");
    Ok(Some(nar))
}

fn decompress(compression: &Compression, data: &[u8]) -> Result<Vec<u8>> {
    let mut out = vec![];
    match compression {
        Compression::None => out.extend_from_slice(data),
        Compression::Zstd => {
            ruzstd::decoding::StreamingDecoder::new(data)
                .map_err(|e| anyhow::anyhow!("zstd: {e}"))?
                .read_to_end(&mut out)?;
        }
        Compression::Xz => {
            lzma_rust2::XzReader::new(data, true).read_to_end(&mut out)?;
        }
        other => bail!("NAR compression {other:?} is not supported (use zstd, xz or none)"),
    }
    Ok(out)
}

/// GET `url`: Some(body), or None on 404.
fn curl(url: &str) -> Result<Option<Vec<u8>>> {
    let tmp = tempfile::NamedTempFile::new()?;
    let out = Command::new(curl_program())
        .args([
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https,http",
            "--write-out",
            "%{http_code}",
            "--output",
        ])
        .arg(tmp.path())
        .arg(url)
        .stderr(Stdio::inherit())
        .output()
        .context("running curl")?;
    let code = String::from_utf8_lossy(&out.stdout).trim().to_string();
    ensure!(out.status.success(), "curl {url} failed ({})", out.status);
    match code.as_str() {
        "200" => Ok(Some(std::fs::read(tmp.path())?)),
        "404" | "403" => Ok(None),
        other => bail!("{url}: HTTP {other}"),
    }
}

fn curl_program() -> String {
    if cfg!(windows)
        && let Some(root) = std::env::var_os("SystemRoot")
    {
        let p = std::path::Path::new(&root).join(r"System32\curl.exe");
        if p.exists() {
            return p.to_string_lossy().into_owned();
        }
    }
    "curl".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/nix/store/n37303pwr38aig1b5rxm1i7s8n0bk2s7-ren-generation";

    #[test]
    fn resolution_needs_a_self_contained_path() {
        let text = format!("{PATH}\nsha256:1g6nlxk4js9m3j0vkrmnh5l9pswicyw13f1hm8fgcfzrrrxx3arp\n{PATH}\n");
        let r = parse_resolution(&text).unwrap();
        assert_eq!(r.store_path, PATH);
        assert!(r.nar_hash.is_some());
        let with_ref = format!("{text}/nix/store/00000000000000000000000000000000-glibc\n");
        assert!(parse_resolution(&with_ref).unwrap_err().to_string().contains("self-contained"));
        assert!(parse_resolution("not a path\nsha256:x\n").is_err());
    }

    #[test]
    fn remote_words_are_quoted_and_checked() {
        assert_eq!(remote(&["nix-store", "--dump", PATH]).unwrap(), format!("'nix-store' '--dump' '{PATH}'"));
        assert!(remote(&["a'b"]).is_err());
        assert!(remote(&["a\\b"]).is_err());
    }

    #[test]
    fn hash_is_checked() {
        let nar = b"nar".to_vec();
        let ok = Resolved { store_path: PATH.into(), nar_hash: Some(Sha256::digest(&nar).into()) };
        assert!(check(nar.clone(), &ok).is_ok());
        let bad = Resolved { store_path: PATH.into(), nar_hash: Some([0; 32]) };
        assert!(check(nar, &bad).is_err());
    }

    /// A real cache end to end: narinfo, signature, download, zstd, size and hash.
    #[test]
    #[ignore = "network: cargo test -- --ignored"]
    fn real_cache() {
        let cache = Cache {
            url: "https://cache.nixos.org".into(),
            public_keys: vec!["cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=".into()],
        };
        let path = "/nix/store/wj7phsmi7ncidl8k00p489krqss7n9sd-hello-2.12.3.tar.gz";
        let nar = from_cache(&cache, path).unwrap().expect("in the cache");
        assert_eq!(nar.len(), 1189320);
        let wrong_key = Cache {
            public_keys: vec!["cache.nixos.org-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into()],
            ..cache.clone()
        };
        assert!(from_cache(&wrong_key, path).unwrap_err().to_string().contains("signature"));
        let absent = "/nix/store/00000000000000000000000000000000-absent";
        assert!(from_cache(&cache, absent).unwrap().is_none());
    }

    #[test]
    fn decompresses_what_caches_serve() {
        assert_eq!(decompress(&Compression::None, b"x").unwrap(), b"x");
        assert!(decompress(&Compression::Bzip2, b"x").is_err());
    }
}
