// SPDX-License-Identifier: MIT OR Apache-2.0
use std::cell::{Cell, RefCell};

use super::*;

const QUIET: Watcher<'static> = Watcher {
    cancelled: &|| false,
    report: None,
};

fn place(path: &Path) -> Place {
    Place::for_test(path.to_path_buf(), path.to_path_buf(), None)
}

fn copy_of(from: &Path, to: &Path, overwrite: bool) -> Result<(), AlefError> {
    copy(&place(from), &place(to), overwrite, Links::Copy, &QUIET)
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_file_copied_onto_itself_is_refused_and_kept() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("file");
    fs::write(&file, b"content").unwrap();
    for overwrite in [false, true] {
        assert_eq!(
            copy_of(&file, &file, overwrite).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(fs::read(&file).unwrap(), b"content");
    }
}

#[test]
fn a_file_copied_onto_another_name_of_itself_keeps_its_content() {
    let temp = tempfile::tempdir().unwrap();
    let (file, twin) = (temp.path().join("file"), temp.path().join("twin"));
    fs::write(&file, b"content").unwrap();
    fs::hard_link(&file, &twin).unwrap();
    copy_of(&file, &twin, true).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"content");
    assert_eq!(fs::read(&twin).unwrap(), b"content");
}

#[test]
fn an_existing_target_is_replaced_only_when_asked() {
    let temp = tempfile::tempdir().unwrap();
    let (from, to) = (temp.path().join("from"), temp.path().join("to"));
    fs::write(&from, b"new").unwrap();
    fs::write(&to, b"old").unwrap();
    assert_eq!(
        copy_of(&from, &to, false).unwrap_err().code,
        ErrorCode::AlreadyExists
    );
    assert_eq!(
        rename(&place(&from), &place(&to), false, &QUIET)
            .unwrap_err()
            .code,
        ErrorCode::AlreadyExists
    );
    assert_eq!(fs::read(&to).unwrap(), b"old");
    copy_of(&from, &to, true).unwrap();
    assert_eq!(fs::read(&to).unwrap(), b"new");
    fs::write(&from, b"newer").unwrap();
    rename(&place(&from), &place(&to), true, &QUIET).unwrap();
    assert_eq!(fs::read(&to).unwrap(), b"newer");
    assert_eq!(names(temp.path()), ["to"], "nothing of the work is left");
}

#[test]
fn the_name_is_taken_only_while_it_is_free() {
    let temp = tempfile::tempdir().unwrap();
    let (from, to) = (temp.path().join("from"), temp.path().join("to"));
    fs::write(&from, b"new").unwrap();
    fs::write(&to, b"old").unwrap();
    assert_eq!(
        rename_free(&from, &to).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&to).unwrap(), b"old");
    fs::remove_file(&to).unwrap();
    rename_free(&from, &to).unwrap();
    assert_eq!(names(temp.path()), ["to"]);
}

#[test]
fn a_name_may_change_its_case() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let (from, to) = (root.join("name"), root.join("NAME"));
    fs::write(&from, b"content").unwrap();
    rename(&place(&from), &place(&to), false, &QUIET).unwrap();
    assert_eq!(names(&root), ["NAME"]);
}

#[test]
fn a_folder_goes_neither_into_itself_nor_over_another() {
    let temp = tempfile::tempdir().unwrap();
    let (folder, other) = (temp.path().join("folder"), temp.path().join("other"));
    fs::create_dir(&folder).unwrap();
    fs::create_dir(&other).unwrap();
    let inside = folder.join("inside");
    assert_eq!(
        copy_of(&folder, &inside, false).unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        rename(&place(&folder), &place(&inside), false, &QUIET)
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    for overwrite in [false, true] {
        assert_eq!(
            copy_of(&folder, &other, overwrite).unwrap_err().code,
            ErrorCode::AlreadyExists
        );
    }
    assert!(names(&folder).is_empty() && names(&other).is_empty());
}

#[test]
fn a_copy_keeps_the_time_and_is_told_from_the_first_byte_to_the_last() {
    let temp = tempfile::tempdir().unwrap();
    let from = temp.path().join("from");
    fs::create_dir_all(from.join("deep")).unwrap();
    fs::write(from.join("a"), vec![1; 3000]).unwrap();
    fs::write(from.join("deep").join("b"), vec![2; 500]).unwrap();
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    fs::File::options()
        .write(true)
        .open(from.join("a"))
        .unwrap()
        .set_modified(time)
        .unwrap();
    let told = RefCell::new(Vec::new());
    let watcher = Watcher {
        cancelled: &|| false,
        report: Some(&|done| told.borrow_mut().push(done)),
    };
    let to = temp.path().join("to");
    copy(&place(&from), &place(&to), false, Links::Copy, &watcher).unwrap();
    let copied = fs::metadata(to.join("a")).unwrap();
    assert_eq!(copied.modified().unwrap(), time);
    assert_eq!(fs::read(to.join("deep").join("b")).unwrap(), vec![2; 500]);
    let told = told.into_inner();
    let whole = |bytes, files| TransferProgress {
        bytes,
        total_bytes: 3500,
        files,
        total_files: 2,
    };
    assert_eq!(told.first(), Some(&whole(0, 0)));
    assert_eq!(told.last(), Some(&whole(3500, 2)));
    assert!(told
        .windows(2)
        .all(|pair| pair[0].bytes <= pair[1].bytes && pair[0].files <= pair[1].files));
}

#[test]
fn a_cancelled_copy_leaves_nothing_and_a_cancelled_move_keeps_the_source() {
    let temp = tempfile::tempdir().unwrap();
    let from = temp.path().join("from");
    fs::create_dir(&from).unwrap();
    for name in ["a", "b", "c"] {
        fs::write(from.join(name), name).unwrap();
    }
    let looks = Cell::new(0);
    let watcher = Watcher {
        cancelled: &|| {
            looks.set(looks.get() + 1);
            looks.get() > 4
        },
        report: None,
    };
    let to = temp.path().join("to");
    let error = move_by_copy(&from, &to, false, &watcher).unwrap_err();
    assert_eq!(error.code, ErrorCode::Closed);
    assert_eq!(names(temp.path()), ["from"]);
    assert_eq!(names(&from), ["a", "b", "c"]);
}

#[test]
fn a_cancelled_removal_stops() {
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().join("folder");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("a"), b"a").unwrap();
    let watcher = Watcher {
        cancelled: &|| true,
        report: None,
    };
    assert_eq!(
        remove(&place(&folder), true, &watcher).unwrap_err().code,
        ErrorCode::Closed
    );
    assert_eq!(names(&folder), ["a"]);
    remove(&place(&folder), true, &QUIET).unwrap();
    assert!(names(temp.path()).is_empty());
}

#[cfg(unix)]
mod links {
    use std::os::unix::fs::{symlink, PermissionsExt};

    use super::*;

    #[test]
    fn a_link_moved_to_another_disk_stays_a_link() {
        let temp = tempfile::tempdir().unwrap();
        let secret = temp.path().join("secret");
        fs::write(&secret, b"outside the scope").unwrap();
        let (from, to) = (temp.path().join("from"), temp.path().join("to"));
        symlink(&secret, &from).unwrap();
        move_by_copy(&from, &to, false, &QUIET).unwrap();
        assert_eq!(fs::read_link(&to).unwrap(), secret);
        assert_eq!(names(temp.path()), ["secret", "to"]);
        assert_eq!(fs::read(&secret).unwrap(), b"outside the scope");
    }

    #[test]
    fn a_link_inside_a_folder_is_copied_or_skipped_and_never_followed() {
        let temp = tempfile::tempdir().unwrap();
        let from = temp.path().join("from");
        fs::create_dir(&from).unwrap();
        fs::write(from.join("file"), b"x").unwrap();
        symlink("nowhere", from.join("link")).unwrap();
        for (links, expected) in [
            (Links::Copy, vec!["file", "link"]),
            (Links::Skip, vec!["file"]),
        ] {
            let to = temp.path().join(format!("{links:?}"));
            copy(&place(&from), &place(&to), false, links, &QUIET).unwrap();
            assert_eq!(names(&to), expected);
        }
        assert_eq!(
            fs::read_link(temp.path().join("Copy").join("link")).unwrap(),
            Path::new("nowhere")
        );
    }

    #[test]
    fn a_folder_without_the_right_to_write_is_copied_with_its_rights() {
        let temp = tempfile::tempdir().unwrap();
        let (from, to) = (temp.path().join("from"), temp.path().join("to"));
        fs::create_dir(&from).unwrap();
        fs::write(from.join("file"), b"x").unwrap();
        fs::set_permissions(&from, fs::Permissions::from_mode(0o555)).unwrap();
        copy_of(&from, &to, false).unwrap();
        let mode = fs::metadata(&to).unwrap().permissions().mode() & 0o777;
        for folder in [&from, &to] {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(mode, 0o555);
        assert_eq!(names(&to), ["file"]);
    }

    #[test]
    fn a_pipe_is_refused_and_nothing_is_left() {
        let temp = tempfile::tempdir().unwrap();
        let from = temp.path().join("from");
        fs::create_dir(&from).unwrap();
        let pipe =
            std::ffi::CString::new(from.join("pipe").to_string_lossy().into_owned()).unwrap();
        // SAFETY: a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        assert_eq!(
            copy_of(&from, &temp.path().join("to"), false)
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(names(temp.path()), ["from"]);
    }
}
