//! Differential harness for Git object hashing: `nix hash path --mode git`
//! and Git itself are the oracles.
//!
//! Nix's `git` ingestion method is what `outputHashMode = "git"` and a
//! fetcher's `treeHash` verify against, so `hash_path` must agree with it
//! byte for byte in both SHA-1 and SHA-256. Git only tracks files, never
//! empty directories, so the Git comparison uses a fixture without them and
//! `git write-tree` on a scratch repository in each object format.

#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use nix_archive::git::{hash_node, hash_path, Hashed, Mode};
use nix_archive::nar::{NamedNode, Node};
use sha1::Sha1;
use sha2::Sha256;

const WEIRD_NAME: &[u8] = b"weird-\xff\xfe-name";
const WEIRD_TARGET: &[u8] = b"target-\xff-bytes";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn have(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn nix_git_hash(path: &Path, algo: &str) -> String {
    let out = Command::new("nix")
        .args([
            "hash",
            "path",
            "--mode",
            "git",
            "--algo",
            algo,
            "--base16",
            "--extra-experimental-features",
            "git-hashing",
        ])
        .arg(path)
        .output()
        .expect("nix failed to spawn");
    assert!(
        out.status.success(),
        "nix hash path --mode git failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Run Git against a scratch repository, isolated from the user's config.
fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.excludesFile=/dev/null",
        ])
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git failed to spawn");
    assert!(
        out.status.success(),
        "git {args:?} failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn git_write_tree(tree: &Path, object_format: &str) -> String {
    let repo = tempfile::tempdir().unwrap();
    git(
        repo.path(),
        &[
            "init",
            "--quiet",
            &format!("--object-format={object_format}"),
        ],
    );
    let work_tree = tree.to_str().expect("fixture path is UTF-8");
    git(
        repo.path(),
        &["--work-tree", work_tree, "add", "--all", "--force", "."],
    );
    let out = git(repo.path(), &["write-tree"]);
    String::from_utf8(out).unwrap().trim().to_owned()
}

/// Regular, executable, empty file, symlink, nesting, non UTF-8 name and
/// target, and the ordering edge that separates Git from NAR: `sub` is a
/// directory, so Git sorts it after `sub-dir` and `sub.txt` while NAR sorts
/// it first.
///
/// Returns whether the non UTF-8 entries exist: APFS on macOS refuses such
/// names with `EILSEQ`, and the fixture then leaves both of them out so the
/// borrowed twin from [`populated_node`] still matches.
fn populated_fixture(root: &Path) -> bool {
    fs::create_dir_all(root.join("sub/deeper")).unwrap();
    fs::create_dir_all(root.join("sub-dir")).unwrap();
    fs::write(root.join("hello.txt"), "hello world\n").unwrap();
    fs::write(root.join("empty"), "").unwrap();
    fs::write(root.join("sub/deeper/file"), "nested\n").unwrap();
    fs::write(root.join("sub-dir/g"), "g\n").unwrap();
    fs::write(root.join("sub.txt"), "not a directory\n").unwrap();
    fs::write(root.join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("hello.txt", root.join("link")).unwrap();
    match fs::write(root.join(OsStr::from_bytes(WEIRD_NAME)), "weird\n") {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => {
            eprintln!("filesystem rejects non UTF-8 names; leaving them out");
            return false;
        }
        Err(error) => panic!("creating the non UTF-8 name: {error}"),
    }
    std::os::unix::fs::symlink(OsStr::from_bytes(WEIRD_TARGET), root.join("weird-link")).unwrap();
    true
}

/// The same tree as a borrowed NAR-ordered node, with or without the non
/// UTF-8 entries to mirror what [`populated_fixture`] could create. The
/// children are leaked so the borrowed tree is `'static`, like the constant
/// parts; the test process reclaims them.
fn populated_node(non_utf8: bool) -> Node<'static> {
    const DEEPER: &[NamedNode<'static>] = &[NamedNode {
        name: b"file",
        node: Node::Regular {
            executable: false,
            contents: b"nested\n",
        },
    }];
    const SUB: &[NamedNode<'static>] = &[NamedNode {
        name: b"deeper",
        node: Node::Directory(DEEPER),
    }];
    const SUB_DIR: &[NamedNode<'static>] = &[NamedNode {
        name: b"g",
        node: Node::Regular {
            executable: false,
            contents: b"g\n",
        },
    }];
    let mut root = vec![
        NamedNode {
            name: b"empty",
            node: Node::Regular {
                executable: false,
                contents: b"",
            },
        },
        NamedNode {
            name: b"hello.txt",
            node: Node::Regular {
                executable: false,
                contents: b"hello world\n",
            },
        },
        NamedNode {
            name: b"link",
            node: Node::Symlink {
                target: b"hello.txt",
            },
        },
        NamedNode {
            name: b"run.sh",
            node: Node::Regular {
                executable: true,
                contents: b"#!/bin/sh\necho hi\n",
            },
        },
        NamedNode {
            name: b"sub",
            node: Node::Directory(SUB),
        },
        NamedNode {
            name: b"sub-dir",
            node: Node::Directory(SUB_DIR),
        },
        NamedNode {
            name: b"sub.txt",
            node: Node::Regular {
                executable: false,
                contents: b"not a directory\n",
            },
        },
    ];
    if non_utf8 {
        // NAR order is bytewise, and 0xff sorts after `l`.
        root.push(NamedNode {
            name: b"weird-link",
            node: Node::Symlink {
                target: WEIRD_TARGET,
            },
        });
        root.push(NamedNode {
            name: WEIRD_NAME,
            node: Node::Regular {
                executable: false,
                contents: b"weird\n",
            },
        });
    }
    Node::Directory(Box::leak(root.into_boxed_slice()))
}

#[test]
fn borrowed_tree_and_filesystem_agree() {
    let dir = tempfile::tempdir().unwrap();
    let node = populated_node(populated_fixture(dir.path()));
    // The borrowed twin must be a valid NAR tree, in NAR order, so that the
    // comparison proves the Git re-sort rather than relying on it.
    let _ = nix_archive::nar::hash_tree(&node).expect("fixture is in NAR order");
    let from_path = hash_path::<Sha1>(dir.path()).unwrap();
    let from_node = hash_node::<Sha1>(&node).unwrap();
    assert_eq!(from_path, from_node);
    assert_eq!(from_path.mode, Mode::Directory);

    let from_path = hash_path::<Sha256>(dir.path()).unwrap();
    let from_node = hash_node::<Sha256>(&node).unwrap();
    assert_eq!(from_path, from_node);
}

#[test]
fn matches_git_write_tree() {
    if !have("git", &["--version"]) {
        eprintln!("git not available; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    populated_fixture(dir.path());
    assert_eq!(
        hex(&hash_path::<Sha1>(dir.path()).unwrap().hash),
        git_write_tree(dir.path(), "sha1")
    );
    assert_eq!(
        hex(&hash_path::<Sha256>(dir.path()).unwrap().hash),
        git_write_tree(dir.path(), "sha256")
    );
}

#[test]
fn matches_nix_hash_path_mode_git() {
    if !have("nix", &["--version"]) {
        eprintln!("nix not available; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let non_utf8 = populated_fixture(dir.path());
    // Nix hashes empty directories as empty trees, which Git never tracks.
    fs::create_dir(dir.path().join("sub/empty-dir")).unwrap();

    for algo in ["sha1", "sha256"] {
        let ours = match algo {
            "sha1" => hex(&hash_path::<Sha1>(dir.path()).unwrap().hash),
            _ => hex(&hash_path::<Sha256>(dir.path()).unwrap().hash),
        };
        assert_eq!(ours, nix_git_hash(dir.path(), algo), "{algo} tree");
    }

    // Standalone roots of every kind.
    let symlink = if non_utf8 { "weird-link" } else { "link" };
    let cases: [(&str, Mode); 4] = [
        ("hello.txt", Mode::Regular),
        ("run.sh", Mode::Executable),
        (symlink, Mode::Symlink),
        ("sub", Mode::Directory),
    ];
    for (name, mode) in cases {
        let path = dir.path().join(name);
        let Hashed { mode: ours, hash } = hash_path::<Sha1>(&path).unwrap();
        assert_eq!(ours, mode, "{name} mode");
        assert_eq!(hex(&hash), nix_git_hash(&path, "sha1"), "{name} sha1");
    }
}

#[test]
fn rejects_special_files() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("fifo");
    let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    assert!(matches!(
        hash_path::<Sha1>(&fifo),
        Err(nix_archive::git::Error::UnsupportedFileType(_))
    ));
    assert!(matches!(
        hash_path::<Sha1>(dir.path()),
        Err(nix_archive::git::Error::UnsupportedFileType(_))
    ));
}
