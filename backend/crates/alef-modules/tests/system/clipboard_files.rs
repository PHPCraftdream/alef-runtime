// SPDX-License-Identifier: MIT OR Apache-2.0
//! Files on the clipboard: what may be written, and what reading grants.
use std::{fs, path::Path};

use crate::common::Fixture;
use alef_core::{
    registry::command::Reply,
    security::{
        consent::{Consent, Decision, Right},
        permissions::Permission,
    },
    AlefError, ErrorCode,
};
use alef_modules::{ClipboardBackend, FileList, FileOperation, MAX_GRANTED};
use bytes::Bytes;
use serde_json::{json, Value};

const MANIFEST: &str = include_str!("../fixtures/app.ktav");

/// Everything below `folder`, as a scope of the manifest.
fn scope(folder: &Path) -> String {
    format!("{}/**", folder.to_string_lossy().replace('\\', "/"))
}

/// Reading the clipboard allowed; files readable below `read`, writable below `write`.
fn manifest(read: &Path, write: &Path) -> String {
    let text = MANIFEST
        .replace('\r', "")
        .replace("read: false", "read: true")
        .replace("read: []", &format!("read: [ {} ]", scope(read)))
        .replace("write: []", &format!("write: [ {} ]", scope(write)));
    assert!(text.contains("read: true") && !text.contains("read: []"));
    text
}

struct Folders {
    _root: tempfile::TempDir,
    open: std::path::PathBuf,
    editable: std::path::PathBuf,
    outside: std::path::PathBuf,
}

/// `open` is readable, `open/editable` also writable, `outside` neither; each holds `a.txt`.
fn folders() -> Folders {
    let root = tempfile::tempdir().expect("a folder");
    let open = fs::canonicalize(root.path()).expect("canonical");
    // The runtime speaks of paths without the verbatim prefix of Windows.
    let open = open
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_owned();
    let base = std::path::PathBuf::from(open);
    let folders = Folders {
        open: base.join("open"),
        editable: base.join("open").join("editable"),
        outside: base.join("outside"),
        _root: root,
    };
    for folder in [&folders.editable, &folders.outside] {
        fs::create_dir_all(folder).expect("folders");
    }
    for folder in [&folders.open, &folders.editable, &folders.outside] {
        fs::write(folder.join("a.txt"), "x").expect("a file");
    }
    folders
}

async fn fixture(folders: &Folders) -> Fixture {
    Fixture::new(Some(&manifest(&folders.open, &folders.editable)), &[]).await
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

async fn write(fixture: &Fixture, paths: &[String], operation: &str) -> Result<(), AlefError> {
    let body = Bytes::from(serde_json::to_vec(paths).expect("JSON"));
    fixture
        .call_reply(
            "clipboard.writeFiles",
            json!({ "operation": operation }),
            Some(body),
        )
        .await
        .map(drop)
}

async fn read(fixture: &Fixture) -> Value {
    fixture
        .call("clipboard.readFiles", Value::Null)
        .await
        .expect("read")
}

fn may(fixture: &Fixture, permission: Permission, path: &Path) -> bool {
    fixture
        .permissions()
        .check(permission, path.to_str(), &fixture.session().grants())
        .is_ok()
}

fn put(fixture: &Fixture, paths: &[&Path], operation: FileOperation) {
    fixture
        .clipboard
        .write_files(&FileList {
            paths: paths.iter().map(|path| path.to_path_buf()).collect(),
            operation,
        })
        .expect("put");
}

#[tokio::test]
async fn files_are_written_with_the_operation_and_read_back() {
    let folders = folders();
    let fixture = fixture(&folders).await;
    let empty = json!({ "paths": [], "operation": "copy", "truncated": false });
    assert_eq!(read(&fixture).await, empty);
    let copied = [text(&folders.open.join("a.txt")), text(&folders.editable)];
    write(&fixture, &copied, "copy").await.expect("copy");
    assert_eq!(
        read(&fixture).await,
        json!({ "paths": copied, "operation": "copy", "truncated": false })
    );
    let cut = [text(&folders.editable.join("a.txt"))];
    write(&fixture, &cut, "cut").await.expect("cut");
    assert_eq!(
        read(&fixture).await,
        json!({ "paths": cut, "operation": "cut", "truncated": false })
    );
    fixture.clipboard.write_text("text").expect("text");
    assert_eq!(read(&fixture).await, empty, "one thing at a time");
}

#[tokio::test]
async fn only_what_the_document_may_read_and_for_a_cut_write_goes_on_the_clipboard() {
    let folders = folders();
    let fixture = fixture(&folders).await;
    fixture.clipboard.write_text("kept").expect("text");
    let readable = text(&folders.open.join("a.txt"));
    let outside = text(&folders.outside.join("a.txt"));
    for (name, paths, operation, code) in [
        (
            "unreadable",
            vec![readable.clone(), outside],
            "copy",
            ErrorCode::PermissionDenied,
        ),
        (
            "a cut without write",
            vec![readable.clone()],
            "cut",
            ErrorCode::PermissionDenied,
        ),
        (
            "relative",
            vec!["a.txt".to_owned()],
            "copy",
            ErrorCode::InvalidArgument,
        ),
        (
            "missing",
            vec![text(&folders.open.join("no.txt"))],
            "copy",
            ErrorCode::NotFound,
        ),
        ("nothing", vec![], "copy", ErrorCode::InvalidArgument),
        (
            "an unknown operation",
            vec![readable.clone()],
            "move",
            ErrorCode::InvalidArgument,
        ),
    ] {
        let error = write(&fixture, &paths, operation).await.expect_err(name);
        assert_eq!(error.code, code, "{name}");
    }
    assert_eq!(fixture.clipboard.read_text().unwrap(), "kept");
}

#[tokio::test]
async fn reading_grants_read_and_never_write_on_what_is_there() {
    let folders = folders();
    let fixture = fixture(&folders).await;
    let file = folders.outside.join("a.txt");
    let folder = folders.outside.join("folder");
    let deep = folder.join("deep").join("b.txt");
    let sibling = folders.outside.join("sibling.txt");
    fs::create_dir_all(deep.parent().unwrap()).unwrap();
    fs::write(&deep, "x").unwrap();
    fs::write(&sibling, "x").unwrap();
    assert!(!may(&fixture, Permission::FsRead, &file));
    put(
        &fixture,
        &[
            &file,
            &folders.outside.join("gone.txt"),
            Path::new("relative.txt"),
            &folder,
        ],
        FileOperation::Cut,
    );
    let expected = json!({
        "paths": [text(&file), text(&folder)],
        "operation": "cut",
        "truncated": false
    });
    assert_eq!(read(&fixture).await, expected);
    assert_eq!(read(&fixture).await, expected, "a second read is the same");
    assert!(may(&fixture, Permission::FsRead, &file));
    assert!(may(&fixture, Permission::FsRead, &deep));
    assert!(!may(&fixture, Permission::FsRead, &sibling));
    assert!(!may(&fixture, Permission::FsWrite, &file));
    assert!(!may(&fixture, Permission::FsWrite, &deep));
}

#[tokio::test]
async fn a_read_brings_and_grants_at_most_the_limit() {
    let folders = folders();
    let fixture = fixture(&folders).await;
    let paths: Vec<_> = (0..=MAX_GRANTED)
        .map(|index| folders.outside.join(format!("{index}.txt")))
        .collect();
    for path in &paths {
        fs::write(path, "x").unwrap();
    }
    let all: Vec<&Path> = paths.iter().map(|path| path.as_path()).collect();
    put(&fixture, &all, FileOperation::Copy);
    let back = read(&fixture).await;
    assert_eq!(back["paths"].as_array().map(Vec::len), Some(MAX_GRANTED));
    assert_eq!(back["truncated"], json!(true));
    assert!(may(&fixture, Permission::FsRead, &paths[MAX_GRANTED - 1]));
    assert!(!may(&fixture, Permission::FsRead, &paths[MAX_GRANTED]));
}

#[tokio::test]
async fn already_readable_paths_are_not_truncated_or_counted_against_the_limit() {
    let folders = folders();
    let fixture = fixture(&folders).await;
    let allowed: Vec<_> = (0..MAX_GRANTED + 10)
        .map(|index| folders.open.join(format!("open{index}.txt")))
        .collect();
    for path in &allowed {
        fs::write(path, "x").unwrap();
    }
    let all: Vec<&Path> = allowed.iter().map(|path| path.as_path()).collect();
    put(&fixture, &all, FileOperation::Copy);
    let back = read(&fixture).await;
    assert_eq!(
        back["paths"].as_array().map(Vec::len),
        Some(MAX_GRANTED + 10)
    );
    assert_eq!(back["truncated"], json!(false));

    let outside: Vec<_> = (0..MAX_GRANTED + 1)
        .map(|index| folders.outside.join(format!("new{index}.txt")))
        .collect();
    for path in &outside {
        fs::write(path, "x").unwrap();
    }
    let all: Vec<&Path> = outside.iter().map(|path| path.as_path()).collect();
    put(&fixture, &all, FileOperation::Copy);
    let back = read(&fixture).await;
    assert_eq!(
        back["paths"].as_array().map(Vec::len),
        Some(MAX_GRANTED),
        "first"
    );
    assert_eq!(back["truncated"], json!(true), "first");
    // Reading again keeps the paths already granted and grants the one left out.
    let back = read(&fixture).await;
    assert_eq!(
        back["paths"].as_array().map(Vec::len),
        Some(MAX_GRANTED + 1),
        "second"
    );
    assert_eq!(back["truncated"], json!(false), "second");
}

#[tokio::test]
async fn reading_needs_the_clipboard_right() {
    let fixture = Fixture::new(None, &[]).await;
    let error = fixture
        .call("clipboard.readFiles", Value::Null)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::PermissionDenied);
}

#[tokio::test]
async fn a_substituted_clipboard_reads_and_grants_nothing_real() {
    let folders = folders();
    let mut consent = Consent::undecided();
    consent.set(Right::plain("clipboard.read"), Decision::Substitute);
    let readable = scope(&folders.open);
    consent.set(Right::scoped("fs.read", &readable), Decision::Allow);
    let fixture = fixture(&folders).await.with_consent(consent);
    let secret = folders.outside.join("a.txt");
    put(&fixture, &[&secret], FileOperation::Copy);
    assert_eq!(read(&fixture).await["paths"], json!([]));
    assert!(!may(&fixture, Permission::FsRead, &secret));
    let own = [text(&folders.open.join("a.txt"))];
    write(&fixture, &own, "copy").await.expect("write");
    assert_eq!(read(&fixture).await["paths"], json!(own));
    assert_eq!(
        fixture.clipboard.read_files().unwrap().paths,
        [secret],
        "the clipboard of the user was left alone"
    );
    let reply = fixture
        .call_reply("clipboard.readText", Value::Null, None)
        .await
        .expect("text");
    assert!(matches!(reply, Reply::Bytes(bytes) if bytes.is_empty()));
}
