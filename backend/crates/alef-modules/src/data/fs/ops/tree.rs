// SPDX-License-Identifier: MIT OR Apache-2.0
//! Copying, moving and removing whole trees. What is made is first complete in a hidden folder next
//! to its target and only then takes its name: a failure or a cancellation leaves nothing half made,
//! and "is the target free?" is decided by the system in the step that takes the name, not before it.
use std::{
    fs::{self, Metadata},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use alef_core::{AlefError, ErrorCode};
use serde::Deserialize;

use super::{
    super::{
        meta::{
            dto::TransferProgress,
            fault::{coded, fault, invalid},
        },
        space::Place,
    },
    comparable_path, is_folder,
};

/// What to do with a link met inside a folder; it is never followed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(in crate::data::fs) enum Links {
    /// The copy holds a link to the same place.
    #[default]
    Copy,
    /// The copy lacks it.
    Skip,
}

/// Who watches a transfer: told what is done, asked whether to go on.
pub(in crate::data::fs) struct Watcher<'a> {
    pub cancelled: &'a dyn Fn() -> bool,
    /// Absent when nobody looks: the tree is then not counted beforehand.
    pub report: Option<&'a dyn Fn(TransferProgress)>,
}

impl Watcher<'_> {
    fn go_on(&self) -> Result<(), AlefError> {
        if (self.cancelled)() {
            return Err(cancelled());
        }
        Ok(())
    }
}

fn cancelled() -> AlefError {
    AlefError::new(ErrorCode::Closed, "the operation was cancelled")
}

/// One running transfer: the counters, and the folders whose rights and times are set at the end
/// (a folder without the right to write could not be filled).
struct Transfer<'a> {
    watcher: &'a Watcher<'a>,
    links: Links,
    done: TransferProgress,
    folders: Vec<(PathBuf, Metadata)>,
}

impl Transfer<'_> {
    fn tell(&self) {
        if let Some(report) = self.watcher.report {
            report(self.done);
        }
    }

    fn count(&mut self, path: &Path) -> Result<(), AlefError> {
        self.watcher.go_on()?;
        let meta = fs::symlink_metadata(path).map_err(fault)?;
        if meta.is_dir() {
            for entry in fs::read_dir(path).map_err(fault)? {
                self.count(&entry.map_err(fault)?.path())?;
            }
        } else {
            self.done.total_files += 1;
            self.done.total_bytes += if meta.is_file() { meta.len() } else { 0 };
        }
        Ok(())
    }

    /// `inside` is the place of the entry in the tree, where its folders are found at the end.
    fn copy(&mut self, from: &Path, to: &Path, inside: &Path) -> Result<(), AlefError> {
        self.watcher.go_on()?;
        let meta = fs::symlink_metadata(from).map_err(fault)?;
        let kind = meta.file_type();
        if kind.is_symlink() {
            if self.links == Links::Copy || inside.as_os_str().is_empty() {
                copy_link(from, to).map_err(fault)?;
            }
        } else if kind.is_dir() {
            fs::create_dir(to).map_err(fault)?;
            for entry in fs::read_dir(from).map_err(fault)? {
                let name = entry.map_err(fault)?.file_name();
                self.copy(&from.join(&name), &to.join(&name), &inside.join(&name))?;
            }
            self.folders.push((inside.to_path_buf(), meta));
            return Ok(());
        } else if kind.is_file() {
            let before = self.done.bytes;
            let watcher = self.watcher;
            let mut done = self.done;
            let copied = copy_file(from, to, &meta, &mut |copied| {
                done.bytes = before + copied;
                if let Some(report) = watcher.report {
                    report(done);
                }
                !(watcher.cancelled)()
            });
            self.watcher.go_on()?;
            copied.map_err(fault)?;
            self.done.bytes = before + meta.len();
        } else {
            // Reading a pipe or a device would wait for ever.
            return Err(invalid(
                "only files, folders and links are copied, not pipes, sockets or devices",
            ));
        }
        self.done.files += 1;
        self.tell();
        Ok(())
    }

    /// The rights and times of the folders, the innermost first. The content is in place: what the
    /// file system does not keep is no failure of the copy.
    fn finish(&self, target: &Path) {
        for (inside, meta) in &self.folders {
            let folder = if inside.as_os_str().is_empty() {
                target.to_path_buf()
            } else {
                target.join(inside)
            };
            #[cfg(unix)]
            {
                if let Ok(open) = fs::File::open(&folder) {
                    let _ = keep_times(&open, meta);
                    let _ = open.set_permissions(meta.permissions());
                }
            }
            #[cfg(not(unix))]
            let _ = (folder, meta);
        }
    }
}

#[cfg(unix)]
fn keep_times(file: &fs::File, meta: &Metadata) -> io::Result<()> {
    file.set_times(fs::FileTimes::new().set_modified(meta.modified()?))
}

/// Copies one file with its rights and its time; `step` is told how much is done and says whether
/// to go on.
#[cfg(unix)]
fn copy_file(
    from: &Path,
    to: &Path,
    meta: &Metadata,
    step: &mut dyn FnMut(u64) -> bool,
) -> io::Result<()> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    /// Between two looks at the cancellation.
    const PIECE: u64 = 8 * 1024 * 1024;
    // A clone shares the blocks of the original and takes no time; only within one APFS volume.
    #[cfg(target_os = "macos")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        /// `sys/clonefile.h`; libc lacks it.
        const CLONE_NOFOLLOW: u32 = 0x1;
        let source = CString::new(from.as_os_str().as_bytes())?;
        let target = CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: both are NUL-terminated strings that outlive the call.
        if unsafe { libc::clonefile(source.as_ptr(), target.as_ptr(), CLONE_NOFOLLOW) } == 0 {
            step(meta.len());
            return Ok(());
        }
    }
    let source = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(from)?;
    let mut target = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let mut copied = 0;
    loop {
        let piece = io::copy(&mut (&source).take(PIECE), &mut target)?;
        if piece == 0 {
            break;
        }
        copied += piece;
        if !step(copied) {
            return Err(ErrorKind::Interrupted.into());
        }
    }
    // Extended attributes and access lists; without them the file is still whole.
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: both descriptors are open for the whole call and no state is passed.
        unsafe {
            libc::fcopyfile(
                source.as_raw_fd(),
                target.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_METADATA,
            );
        }
    }
    let _ = keep_times(&target, meta);
    // A FAT or network disk may not keep rights.
    let _ = target.set_permissions(meta.permissions());
    Ok(())
}

/// The copy of the system: it keeps the time, the attributes and the alternate streams.
#[cfg(windows)]
fn copy_file(
    from: &Path,
    to: &Path,
    _meta: &Metadata,
    step: &mut dyn FnMut(u64) -> bool,
) -> io::Result<()> {
    use std::ffi::c_void;
    use windows_sys::Win32::{Foundation::HANDLE, Storage::FileSystem::CopyFileExW};
    const COPY_FILE_FAIL_IF_EXISTS: u32 = 0x1;
    /// A link put in place of the file meanwhile is copied as a link.
    const COPY_FILE_COPY_SYMLINK: u32 = 0x800;
    const PROGRESS_CONTINUE: u32 = 0;
    const PROGRESS_CANCEL: u32 = 1;

    type Step<'a> = &'a mut dyn FnMut(u64) -> bool;

    #[allow(clippy::too_many_arguments)]
    unsafe extern "system" fn progress(
        _total: i64,
        copied: i64,
        _stream_size: i64,
        _stream_copied: i64,
        _stream: u32,
        _reason: u32,
        _from: HANDLE,
        _to: HANDLE,
        data: *const c_void,
    ) -> u32 {
        // SAFETY: `data` is the `Step` below; it lives through the call, on this same thread.
        let step = unsafe { &mut *data.cast_mut().cast::<Step<'_>>() };
        if step(copied.unsigned_abs()) {
            PROGRESS_CONTINUE
        } else {
            PROGRESS_CANCEL
        }
    }

    let (from, to) = (wide(from), wide(to));
    let mut step: Step<'_> = step;
    // SAFETY: the paths are NUL-terminated and, like `step`, outlive the call.
    let copied = unsafe {
        CopyFileExW(
            from.as_ptr(),
            to.as_ptr(),
            Some(progress),
            (&raw mut step).cast(),
            std::ptr::null_mut(),
            COPY_FILE_FAIL_IF_EXISTS | COPY_FILE_COPY_SYMLINK,
        )
    };
    if copied == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The path for a call of the system, in the form that has no limit of 260 characters.
#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::{
        ffi::OsString,
        os::windows::ffi::OsStrExt,
        path::{Component, Prefix},
    };
    // Collected anew: in this form the system does not take `/` for a separator.
    let plain: PathBuf = path.components().collect();
    let mut text = OsString::new();
    match plain.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(_) => {
                text.push(r"\\?\");
                text.push(&plain);
            }
            Prefix::UNC(server, share) => {
                text.push(r"\\?\UNC\");
                text.push(server);
                text.push(r"\");
                text.push(share);
                for part in plain.components().skip(1) {
                    if let Component::Normal(name) = part {
                        text.push(r"\");
                        text.push(name);
                    }
                }
            }
            _ => text.push(&plain),
        },
        _ => text.push(&plain),
    }
    text.encode_wide().chain(Some(0)).collect()
}

#[cfg(unix)]
fn copy_link(from: &Path, to: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(from)?, to)
}

/// Windows lets only some users make links: the others get `PERMISSION_DENIED`.
#[cfg(windows)]
fn copy_link(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file, FileTypeExt};
    /// "A required privilege is not held by the client."
    const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
    let target = fs::read_link(from)?;
    // A junction is told apart by its attributes: it is a link to a folder.
    let folder = fs::symlink_metadata(from)?.file_type().is_symlink_dir();
    if folder {
        symlink_dir(target, to)
    } else {
        symlink_file(target, to)
    }
    .map_err(|error| match error.raw_os_error() {
        Some(ERROR_PRIVILEGE_NOT_HELD) => ErrorKind::PermissionDenied.into(),
        _ => error,
    })
}

/// Gives `from` the name `to` in one step of the system, only when the name is free.
fn rename_free(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        let (from, to) = (wide(from), wide(to));
        // SAFETY: both are NUL-terminated strings that outlive the call. Without flags the call
        // neither replaces nor copies to another disk.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let source = CString::new(from.as_os_str().as_bytes())?;
        let target = CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: both are NUL-terminated strings that outlive the call.
        #[cfg(target_os = "linux")]
        let status = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                target.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        // SAFETY: as above.
        #[cfg(target_os = "macos")]
        let status =
            unsafe { libc::renamex_np(source.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) };
        if status == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            // This file system has no such step.
            Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP) => rename_looking_first(from, to),
            // Only the case of the name changes, on a disk that does not tell cases apart.
            Some(libc::EEXIST) if other_case(from, to) => fs::rename(from, to),
            _ => Err(error),
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    rename_looking_first(from, to)
}

/// The next best thing: a file made between the look and the step is lost.
#[cfg(unix)]
fn rename_looking_first(from: &Path, to: &Path) -> io::Result<()> {
    match fs::symlink_metadata(to) {
        Ok(_) if !other_case(from, to) => Err(ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => fs::rename(from, to),
    }
}

/// Whether the two names differ in case only and lead to one entry.
#[cfg(unix)]
fn other_case(from: &Path, to: &Path) -> bool {
    let lower = |path: &Path| path.to_string_lossy().to_lowercase();
    from != to && lower(from) == lower(to) && same_entry(from, to)
}

#[cfg(unix)]
fn same_entry(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

fn take_name(from: &Path, to: &Path, overwrite: bool) -> io::Result<()> {
    if overwrite {
        fs::rename(from, to)
    } else {
        rename_free(from, to)
    }
}

/// Refuses a target that is the source or lies inside it.
fn apart(from: &Path, to: &Path) -> Result<(), AlefError> {
    let (source, target) = (comparable_path(from), comparable_path(to));
    if source == target {
        return Err(invalid("the source and the target are the same"));
    }
    if target.starts_with(&source) {
        return Err(invalid("a folder cannot be put into itself"));
    }
    Ok(())
}

/// Copies what `from` is (a link is copied as a link) under the name `to`.
fn transfer(
    from: &Path,
    to: &Path,
    overwrite: bool,
    links: Links,
    watcher: &Watcher<'_>,
) -> Result<(), AlefError> {
    let folder = to
        .parent()
        .ok_or_else(|| invalid("the target has no name"))?;
    // Told before gigabytes are copied; `take_name` decides.
    if !overwrite && fs::symlink_metadata(to).is_ok() {
        return Err(coded(ErrorCode::AlreadyExists));
    }
    let mut transfer = Transfer {
        watcher,
        links,
        done: TransferProgress::default(),
        folders: Vec::new(),
    };
    if watcher.report.is_some() {
        transfer.count(from)?;
        transfer.tell();
    }
    let stage = tempfile::Builder::new()
        .prefix(".alef-")
        .suffix(".part")
        .tempdir_in(folder)
        .map_err(fault)?;
    let made = stage.path().join("entry");
    transfer.copy(from, &made, Path::new(""))?;
    watcher.go_on()?;
    take_name(&made, to, overwrite).map_err(fault)?;
    transfer.finish(to);
    Ok(())
}

pub(in crate::data::fs) fn copy(
    from: &Place,
    to: &Place,
    overwrite: bool,
    links: Links,
    watcher: &Watcher<'_>,
) -> Result<(), AlefError> {
    from.prepare().map_err(fault)?;
    to.prepare().map_err(fault)?;
    let meta = fs::metadata(&from.real).map_err(fault)?;
    apart(&from.real, &to.real)?;
    if is_folder(to) {
        // Folders are not merged, a file does not replace a folder.
        return Err(coded(if meta.is_dir() {
            ErrorCode::AlreadyExists
        } else {
            ErrorCode::IsADirectory
        }));
    }
    transfer(&from.real, &to.real, overwrite, links, watcher)
}

pub(in crate::data::fs) fn rename(
    from: &Place,
    to: &Place,
    overwrite: bool,
    watcher: &Watcher<'_>,
) -> Result<(), AlefError> {
    from.prepare().map_err(fault)?;
    to.prepare().map_err(fault)?;
    if from.real == to.real {
        fs::symlink_metadata(&from.real).map_err(fault)?;
        return Ok(());
    }
    // The same entry in another case is no other place: `apart` would refuse to rename it.
    if comparable_path(&from.real) != comparable_path(&to.real) {
        apart(&from.real, &to.real)?;
    }
    watcher.go_on()?;
    match take_name(&from.real, &to.real, overwrite) {
        Ok(()) => Ok(()),
        // Another disk, or a stand-in on another disk: copy, then remove.
        Err(error) if error.kind() == ErrorKind::CrossesDevices => {
            move_by_copy(&from.real, &to.real, overwrite, watcher)
        }
        Err(error) => Err(fault(error)),
    }
}

/// The source goes only after the copy is whole and has its name.
fn move_by_copy(
    from: &Path,
    to: &Path,
    overwrite: bool,
    watcher: &Watcher<'_>,
) -> Result<(), AlefError> {
    transfer(from, to, overwrite, Links::Copy, watcher)?;
    remove_entry(from, true)
}

fn remove_entry(path: &Path, recursive: bool) -> Result<(), AlefError> {
    let meta = fs::symlink_metadata(path).map_err(fault)?;
    if meta.is_dir() {
        if recursive {
            fs::remove_dir_all(path)
        } else {
            fs::remove_dir(path)
        }
    } else if meta.file_type().is_symlink() {
        // A link to a folder is removed like a folder on Windows.
        fs::remove_file(path).or_else(|_| fs::remove_dir(path))
    } else {
        fs::remove_file(path)
    }
    .map_err(fault)
}

/// Removes the entry. A cancellation is seen between the entries of the folder itself; what was
/// removed until then is gone.
pub(in crate::data::fs) fn remove(
    place: &Place,
    recursive: bool,
    watcher: &Watcher<'_>,
) -> Result<(), AlefError> {
    place.prepare().map_err(fault)?;
    let meta = fs::symlink_metadata(&place.real).map_err(fault)?;
    if recursive && meta.is_dir() {
        for entry in fs::read_dir(&place.real).map_err(fault)? {
            watcher.go_on()?;
            remove_entry(&entry.map_err(fault)?.path(), true)?;
        }
    }
    watcher.go_on()?;
    remove_entry(&place.real, recursive)
}

#[cfg(all(test, any(windows, unix)))]
#[path = "tree_tests.rs"]
mod tests;
