//! Unpacking a generation's NAR with nix-archive (Cachix), whose restore
//! works on Windows too (directories held open against rename, names checked
//! against NTFS rules).
//!
//! A generation must be plain files and directories: Windows needs Developer
//! Mode or elevation for a symlink, and a link into /nix/store means nothing
//! there. That is checked over the whole archive before anything is written.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use nix_archive::nar::{CaseHack, Event, decode_events, restore};

/// Unpacks `nar` into `dest`, which must not exist yet. The top node must be
/// a directory.
pub fn unpack(nar: &[u8], dest: &Path) -> Result<()> {
    let mut first = true;
    let mut problem: Option<String> = None;
    decode_events(nar, |event| {
        if problem.is_none() {
            match event {
                Event::DirectoryStart { name: None } => {}
                _ if first => problem = Some("the generation is not a directory".into()),
                Event::Symlink { name, .. } => {
                    let name = String::from_utf8_lossy(name.unwrap_or_default());
                    problem = Some(format!("the generation contains a symlink ({name}); copy the file in instead"));
                }
                _ => {}
            }
        }
        first = false;
        Ok(())
    })
    .context("reading the NAR")?;
    if let Some(p) = problem {
        bail!(p);
    }
    ensure!(!dest.exists(), "{} already exists", dest.display());
    // Case collisions fail rather than being renamed: a generation's file
    // names are what its manifest refers to.
    restore(nar, dest, CaseHack::Disabled).with_context(|| format!("unpacking into {}", dest.display()))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use nix_archive::nar::{NamedNode, Node, encode_tree};
    use std::fs;

    /// A directory NAR from (path, contents) pairs; a path may hold one `/`.
    pub fn dir_nar(files: &[(&str, &str)]) -> Vec<u8> {
        let mut top: Vec<(String, Vec<(String, String)>)> = vec![];
        let mut plain: Vec<(String, String)> = vec![];
        for (path, body) in files {
            match path.split_once('/') {
                Some((d, rest)) => match top.iter_mut().find(|(n, _)| n == d) {
                    Some((_, v)) => v.push((rest.into(), body.to_string())),
                    None => top.push((d.into(), vec![(rest.into(), body.to_string())])),
                },
                None => plain.push((path.to_string(), body.to_string())),
            }
        }
        let subdirs: Vec<(String, Vec<NamedNode>)> = top
            .iter()
            .map(|(d, entries)| {
                let mut nodes: Vec<NamedNode> = entries
                    .iter()
                    .map(|(n, b)| NamedNode {
                        name: n.as_bytes(),
                        node: Node::Regular { executable: false, contents: b.as_bytes() },
                    })
                    .collect();
                nodes.sort_by(|a, b| a.name.cmp(b.name));
                (d.clone(), nodes)
            })
            .collect();
        let mut children: Vec<NamedNode> = plain
            .iter()
            .map(|(n, b)| NamedNode {
                name: n.as_bytes(),
                node: Node::Regular { executable: false, contents: b.as_bytes() },
            })
            .chain(subdirs.iter().map(|(d, nodes)| NamedNode { name: d.as_bytes(), node: Node::Directory(nodes) }))
            .collect();
        children.sort_by(|a, b| a.name.cmp(b.name));
        let mut out = vec![];
        encode_tree(&mut out, &Node::Directory(&children)).unwrap();
        out
    }

    #[test]
    fn unpacks_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("g");
        unpack(&dir_nar(&[("ren-generation.json", "{}"), ("files/a", "hello")]), &dest).unwrap();
        assert_eq!(fs::read_to_string(dest.join("files").join("a")).unwrap(), "hello");
        assert_eq!(fs::read_to_string(dest.join("ren-generation.json")).unwrap(), "{}");
    }

    #[test]
    fn refuses_symlinks_and_bare_files() {
        let tmp = tempfile::tempdir().unwrap();
        let link = [NamedNode { name: b"l", node: Node::Symlink { target: b"/nix/store/x" } }];
        let mut nar = vec![];
        encode_tree(&mut nar, &Node::Directory(&link)).unwrap();
        let err = unpack(&nar, &tmp.path().join("a")).unwrap_err().to_string();
        assert!(err.contains("symlink"), "{err}");
        assert!(!tmp.path().join("a").exists());

        let mut file = vec![];
        encode_tree(&mut file, &Node::Regular { executable: false, contents: b"x" }).unwrap();
        assert!(unpack(&file, &tmp.path().join("b")).is_err());
    }

    #[test]
    fn refuses_existing_destination() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(unpack(&dir_nar(&[("a", "1")]), tmp.path()).is_err());
    }
}
