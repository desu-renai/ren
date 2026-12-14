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
    let m = Manifest { ren: 1, files: vec![owned("files/a", r"%USERPROFILE%\.config\x.toml")], ..Default::default() };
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
    let out =
        Activation { gen_dir: &fx.gen_dir, manifest: &m, lookup: &lookup, dry_run: false }.run(&mut State::default());
    assert_eq!(out.failures.len(), 1);
    assert!(fx.home.join("a").is_file());
}
