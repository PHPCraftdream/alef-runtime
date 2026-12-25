// SPDX-License-Identifier: MIT OR Apache-2.0
//! `$DISKS`, the scope of every disk, and `shell.launch`.
use std::{fs, path::Path};

use alef_core::{
    security::{
        consent::{Decision, Right, RiskLevel},
        grants::Grants,
        permissions::{Permission, PermissionSet, Reach},
    },
    ErrorCode,
};
use serde_json::json;

use super::consent::{consent, policy, set, vars};

const DISKS: &str = "$DISKS/**";

fn disks(root: &Path) -> PermissionSet {
    set(root, json!({"fs": {"read": [DISKS], "write": [DISKS]}}))
}

fn read(set: &PermissionSet, path: &Path) -> Result<Decision, ErrorCode> {
    set.check(Permission::FsRead, path.to_str(), &Grants::new())
        .map_err(|error| error.code)
}

#[test]
fn every_absolute_path_is_inside_and_a_relative_one_is_not() {
    let root = tempfile::tempdir().unwrap();
    let set = disks(root.path());
    let elsewhere = if cfg!(windows) {
        r"C:\alef-nowhere\file"
    } else {
        "/alef-nowhere/file"
    };
    for path in [root.path(), Path::new(elsewhere)] {
        assert_eq!(read(&set, path), Ok(Decision::Allow), "{path:?}");
    }
    assert_eq!(
        read(&set, Path::new("relative/file")),
        Err(ErrorCode::PermissionDenied)
    );
}

#[test]
fn only_the_whole_form_is_accepted_and_ai_builtins_get_none() {
    let root = tempfile::tempdir().unwrap();
    for scope in [
        "$DISKS",
        "$DISKS/",
        "$DISKS/*",
        "$DISKS/**/*.txt",
        "$DISKS/home/**",
        "$DISKS\\**",
        "$HOME/$DISKS/**",
    ] {
        let policy = policy(json!({"fs": {"read": [scope], "write": []}}));
        let error = PermissionSet::from_manifest(&policy, &vars(root.path())).expect_err(scope);
        assert_eq!(error.code, ErrorCode::ManifestInvalid, "{scope}");
    }
    let builtin = policy(json!({"ai": {"roles": [], "tools": [],
        "builtin": [{"name": "fs.read", "scopes": [DISKS]}]}}));
    let error = PermissionSet::from_manifest(&builtin, &vars(root.path())).expect_err("builtin");
    assert_eq!(error.code, ErrorCode::ManifestInvalid);
}

#[test]
fn the_right_to_every_disk_is_risky() {
    assert_eq!(Right::scoped("fs.read", DISKS).level(), RiskLevel::Risky);
    assert_eq!(Right::scoped("fs.write", DISKS).level(), RiskLevel::Risky);
}

#[test]
fn the_strictest_of_the_matching_scopes_decides() {
    let root = tempfile::tempdir().unwrap();
    let narrow = format!("{}/private/**", root.path().display());
    let set = set(
        root.path(),
        json!({"fs": {"read": [DISKS, &narrow], "write": []}}),
    );
    let private = root.path().join("private/file");
    let other = root.path().join("file");
    for (wide, close, at_private, at_other) in [
        (
            Decision::Allow,
            Decision::Deny,
            Err(ErrorCode::PermissionDenied),
            Ok(Decision::Allow),
        ),
        (
            Decision::Substitute,
            Decision::Allow,
            Ok(Decision::Substitute),
            Ok(Decision::Substitute),
        ),
    ] {
        let decided = set.clone().with_consent(consent(&[
            (Right::scoped("fs.read", DISKS), wide),
            (Right::scoped("fs.read", &narrow), close),
        ]));
        assert_eq!(read(&decided, &private), at_private);
        assert_eq!(read(&decided, &other), at_other);
    }
}

#[test]
fn protected_folders_stay_out_of_reach() {
    let root = tempfile::tempdir().unwrap();
    let decisions = root.path().join("decisions");
    fs::create_dir_all(&decisions).unwrap();
    fs::create_dir_all(root.path().join("project/.rush")).unwrap();
    fs::write(root.path().join("plain"), "x").unwrap();
    let set = disks(root.path()).with_protected(&decisions);
    for inside in ["decisions", "decisions/app.ktav", "project/.rush/rush.db"] {
        for permission in [Permission::FsRead, Permission::FsWrite] {
            let target = root.path().join(inside);
            let error = set
                .check(permission, target.to_str(), &Grants::new())
                .expect_err(inside);
            assert_eq!(error.code, ErrorCode::PermissionDenied, "{inside}");
        }
    }
    assert_eq!(read(&set, &root.path().join("plain")), Ok(Decision::Allow));
}

/// Another spelling of a local folder: the administrative share on Windows, the data volume of
/// macOS. Linux has none without the rights of root.
#[test]
fn another_spelling_of_a_protected_folder_is_refused_too() {
    let root = tempfile::tempdir().unwrap();
    let real = fs::canonicalize(root.path()).unwrap();
    let real = real.to_string_lossy();
    let real = real.trim_start_matches(r"\\?\");
    let alias = if cfg!(windows) {
        format!(r"\\localhost\{}", real.replacen(':', "$", 1))
    } else if cfg!(target_os = "macos") {
        format!("/System/Volumes/Data{real}")
    } else {
        return;
    };
    let alias = Path::new(&alias);
    let decisions = root.path().join("decisions");
    fs::create_dir_all(&decisions).unwrap();
    fs::write(decisions.join("app.ktav"), "x").unwrap();
    fs::write(root.path().join("plain"), "x").unwrap();
    if fs::metadata(alias.join("plain")).is_err() {
        eprintln!("skipped: {} is not reachable", alias.display());
        return;
    }
    let set = disks(root.path()).with_protected(&decisions);
    assert_eq!(read(&set, &alias.join("plain")), Ok(Decision::Allow));
    assert_eq!(
        read(&set, &alias.join("decisions").join("app.ktav")),
        Err(ErrorCode::PermissionDenied)
    );
}

#[test]
fn the_stand_in_of_a_disk_is_a_relative_place_that_names_the_disk() {
    let root = tempfile::tempdir().unwrap();
    let set = disks(root.path()).with_consent(consent(&[(
        Right::scoped("fs.read", DISKS),
        Decision::Substitute,
    )]));
    let target = root.path().join("file");
    let authorized = set
        .authorize_at(
            Permission::FsRead,
            target.to_str(),
            &Grants::new(),
            Reach::Through,
        )
        .unwrap();
    let shadow = authorized.shadow.expect("a stand-in");
    assert!(shadow.inside.is_relative(), "{:?}", shadow.inside);
    assert!(shadow.inside.ends_with("file"));
    let folder = Path::new("stand-in");
    assert!(folder.join(&shadow.inside).starts_with(folder));
    if cfg!(windows) {
        assert!(shadow.scope.starts_with("$DISKS/**@"), "{}", shadow.scope);
        assert!(shadow.scope.ends_with(':'), "{}", shadow.scope);
    } else {
        assert_eq!(shadow.scope, DISKS);
    }
}

#[test]
fn starting_programs_is_a_red_right_of_its_own() {
    let root = tempfile::tempdir().unwrap();
    let right = Right::plain("shell.launch");
    assert_eq!(right.level(), RiskLevel::Red);
    for (shell, asked) in [
        (json!({"openExternal": []}), false),
        (json!({"openExternal": [], "launch": false}), false),
        (json!({"openExternal": [], "launch": true}), true),
    ] {
        let set = set(root.path(), json!({ "shell": shell }));
        assert_eq!(set.rights().contains(&right), asked);
        let checked = set.check(Permission::ShellLaunch, None, &Grants::new());
        assert_eq!(checked.is_ok(), asked);
    }
}
