// SPDX-License-Identifier: MIT OR Apache-2.0
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};

use super::{
    super::super::{meta::dto::SearchHit, space::Place},
    matcher::Matcher,
    walk::walk,
    Kind, Pattern, Query, Span, Tally,
};

fn pattern(text: &str, kind: Kind) -> Option<Pattern> {
    Some(Pattern {
        text: text.to_owned(),
        kind,
        case_sensitive: false,
    })
}

fn place(path: &Path) -> Place {
    Place::for_test(path.to_path_buf(), path.to_path_buf(), None)
}

/// A tree with a few files, hidden and binary ones among them, and a folder `closed`.
fn tree() -> tempfile::TempDir {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    for inner in ["notes/deep", ".hidden", "closed"] {
        fs::create_dir_all(root.join(inner)).unwrap();
    }
    let wide: Vec<u8> = [0xFF, 0xFE]
        .into_iter()
        .chain("раз\nдва слова\n".encode_utf16().flat_map(u16::to_le_bytes))
        .collect();
    fs::write(root.join("readme.md"), "first\nThe Needle is here\n").unwrap();
    fs::write(root.join("notes/todo.txt"), "\u{feff}needle\n").unwrap();
    fs::write(root.join("notes/deep/wide.txt"), wide).unwrap();
    fs::write(root.join("notes/deep/blob.bin"), b"needle\0needle").unwrap();
    fs::write(root.join(".hidden/secret.txt"), "needle").unwrap();
    fs::write(root.join("closed/inside.txt"), "needle").unwrap();
    folder
}

/// The hits by the path below the root, in order, and the counts of the walk.
fn run(root: &Path, query: Query) -> (Vec<(String, Option<u32>)>, Tally) {
    let matcher = Matcher::new(&query).unwrap();
    let tally = Tally::default();
    let stop = AtomicBool::new(false);
    let hits: Mutex<Vec<SearchHit>> = Mutex::new(Vec::new());
    let gate = |path: &Path| (!path.ends_with("closed")).then(|| place(path));
    walk(place(root), &matcher, &gate, &tally, &stop, &|hit| {
        hits.lock().unwrap().push(hit);
        true
    });
    let mut found: Vec<_> = hits
        .into_inner()
        .unwrap()
        .into_iter()
        .map(|hit| {
            let below = PathBuf::from(&hit.entry.path);
            let below = below.strip_prefix(root).unwrap().to_string_lossy();
            (below.replace('\\', "/"), hit.line)
        })
        .collect();
    found.sort();
    (found, tally)
}

fn names(found: &[(String, Option<u32>)]) -> Vec<&str> {
    found.iter().map(|(name, _)| name.as_str()).collect()
}

#[test]
fn a_mask_covers_a_name_and_a_refused_or_hidden_folder_is_not_walked() {
    let folder = tree();
    let (found, tally) = run(
        folder.path(),
        Query {
            name: pattern("*.TXT; readme.??", Kind::Mask),
            ..Query::default()
        },
    );
    assert_eq!(
        names(&found),
        ["notes/deep/wide.txt", "notes/todo.txt", "readme.md"]
    );
    assert_eq!(
        tally.skipped.load(Ordering::SeqCst),
        1,
        "the refused folder"
    );
    let (found, _) = run(
        folder.path(),
        Query {
            name: pattern("secret", Kind::Text),
            hidden: true,
            ..Query::default()
        },
    );
    assert_eq!(names(&found), [".hidden/secret.txt"]);
}

#[test]
fn the_content_is_matched_line_by_line_in_text_files_only() {
    let folder = tree();
    let search = |content| {
        run(
            folder.path(),
            Query {
                content,
                ..Query::default()
            },
        )
        .0
    };
    assert_eq!(
        search(pattern("needle", Kind::Text)),
        [
            ("notes/todo.txt".to_owned(), Some(1)),
            ("readme.md".to_owned(), Some(2))
        ]
    );
    assert_eq!(
        search(pattern("^needle$", Kind::Regex)),
        [("notes/todo.txt".to_owned(), Some(1))]
    );
    assert_eq!(
        search(pattern("ДВА*сло?а", Kind::Mask)),
        [("notes/deep/wide.txt".to_owned(), Some(2))]
    );
}

#[test]
fn times_narrow_and_the_limit_ends_the_walk() {
    let folder = tree();
    let span = |from, to| Some(Span { from, to });
    let (found, _) = run(
        folder.path(),
        Query {
            modified: span(None, Some(0.0)),
            ..Query::default()
        },
    );
    assert!(found.is_empty());
    let (found, tally) = run(
        folder.path(),
        Query {
            created: span(Some(0.0), None),
            accessed: span(Some(0.0), None),
            limit: Some(2),
            ..Query::default()
        },
    );
    assert_eq!(found.len(), 2);
    assert!(tally.truncated.load(Ordering::SeqCst));
}

#[test]
fn a_bad_expression_is_an_invalid_argument() {
    let query = Query {
        name: pattern("(", Kind::Regex),
        ..Query::default()
    };
    let error = Matcher::new(&query).unwrap_err();
    assert_eq!(error.code, alef_core::ErrorCode::InvalidArgument);
}
