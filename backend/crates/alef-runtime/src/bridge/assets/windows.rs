// SPDX-License-Identifier: MIT OR Apache-2.0
//! Minimal ntdll bindings checked against Windows SDK/windows-sys 0.52 declarations.
use std::{
    ffi::c_void,
    fs::{File, OpenOptions},
    io,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle},
    },
    path::Path,
    ptr,
};
type Handle = *mut c_void;
#[repr(C)]
struct Unicode {
    length: u16,
    maximum: u16,
    buffer: *mut u16,
}
#[repr(C)]
struct Attributes {
    length: u32,
    root: Handle,
    name: *mut Unicode,
    flags: u32,
    security: *mut c_void,
    quality: *mut c_void,
}
#[repr(C)]
struct Status {
    status: usize,
    information: usize,
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileType(handle: Handle) -> u32;
}
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCreateFile(
        handle: *mut Handle,
        access: u32,
        attributes: *const Attributes,
        status: *mut Status,
        allocation: *const i64,
        flags: u32,
        share: u32,
        disposition: u32,
        options: u32,
        ea: *const c_void,
        ea_length: u32,
    ) -> i32;
    fn NtQueryDirectoryFile(
        handle: Handle,
        event: Handle,
        apc: *const c_void,
        context: *const c_void,
        status: *mut Status,
        buffer: *mut c_void,
        length: u32,
        class: u32,
        single: u8,
        pattern: *const Unicode,
        restart: u8,
    ) -> i32;
    fn NtQueryInformationFile(
        handle: Handle,
        status: *mut Status,
        buffer: *mut c_void,
        length: u32,
        class: u32,
    ) -> i32;
    fn RtlNtStatusToDosError(status: i32) -> u32;
}
fn error(status: i32) -> io::Error {
    // SAFETY: pure conversion of an NTSTATUS; no pointers or owned resources.
    io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)
}
fn verify(file: File) -> io::Result<File> {
    // SAFETY: borrowed live handle; GetFileType does not take ownership.
    if unsafe { GetFileType(file.as_raw_handle()) } != 1 {
        return Err(super::denied());
    }
    let meta = file.metadata()?;
    if meta.file_attributes() & 0x400 != 0 || (!meta.is_dir() && !meta.is_file()) {
        return Err(super::denied());
    }
    Ok(file)
}
pub(super) fn root(path: &Path) -> io::Result<File> {
    // BACKUP_SEMANTICS | OPEN_REPARSE_POINT applies to the application itself, not ancestors.
    let file = verify(
        OpenOptions::new()
            .read(true)
            .custom_flags(0x02000000 | 0x00200000)
            .open(path)?,
    )?;
    if !file.metadata()?.is_dir() {
        return Err(super::denied());
    }
    Ok(file)
}
fn open(directory: &File, name: &str, kind: u32) -> io::Result<File> {
    // NT relative empty name reopens the directory itself; NT does not accept Win32 ".".
    let mut wide: Vec<u16> = if name == "." {
        Vec::new()
    } else {
        name.encode_utf16().collect()
    };
    let length = u16::try_from(wide.len() * 2).map_err(|_| super::invalid())?;
    let mut unicode = Unicode {
        length,
        maximum: length,
        buffer: wide.as_mut_ptr(),
    };
    let attributes = Attributes {
        length: size_of::<Attributes>() as u32,
        root: directory.as_raw_handle(),
        name: &mut unicode,
        flags: 0,
        security: ptr::null_mut(),
        quality: ptr::null_mut(),
    };
    let mut status = Status {
        status: 0,
        information: 0,
    };
    let mut handle = ptr::null_mut();
    // SAFETY: live directory handle; one validated component (or internal "."); UTF16 buffer
    // and repr(C) outputs live through synchronous call. FILE_OPEN never creates. No case folding,
    // OPEN_REPARSE_POINT never follows the leaf. Every intermediate directory is already opened.
    let result = unsafe {
        NtCreateFile(
            &mut handle,
            0x00100081,
            &attributes,
            &mut status,
            ptr::null(),
            0,
            7,
            1,
            0x00200000 | 0x20 | kind,
            ptr::null(),
            0,
        )
    };
    if result < 0 {
        return Err(error(result));
    }
    // SAFETY: successful NtCreateFile transferred a unique owned handle, closed by File.
    let file = verify(unsafe { File::from_raw_handle(handle) })?;
    if name != "." {
        verify_name(&file, name)?;
    }
    Ok(file)
}
// Enumeration-before-open rejects aliases. Verify the opened object's name too, so a rename
// between enumeration and open cannot change exact long-name selection into alias selection.
fn verify_name(file: &File, expected: &str) -> io::Result<()> {
    let mut buffer = vec![0u32; 16384];
    let mut status = Status {
        status: 0,
        information: 0,
    };
    // SAFETY: live handle, aligned writable buffer, synchronous query. FileNormalizedNameInformation
    // (48) gives the stored long name; FileNameInformation (9) echoes a short alias as opened.
    let code = unsafe {
        NtQueryInformationFile(
            file.as_raw_handle(),
            &mut status,
            buffer.as_mut_ptr().cast(),
            (buffer.len() * size_of::<u32>()) as u32,
            48,
        )
    };
    if code < 0 {
        return Err(error(code));
    }
    let length = buffer[0] as usize;
    if status.information < 4
        || !length.is_multiple_of(2)
        || length + 4 > status.information
        || status.information > buffer.len() * size_of::<u32>()
    {
        return Err(super::invalid());
    }
    // SAFETY: checked returned length and alignment; FileNameInformation starts UTF16 at byte 4.
    let wide =
        unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u16>().add(2), length / 2) };
    let path = String::from_utf16(wide).map_err(|_| super::invalid())?;
    if path.rsplit('\\').next() != Some(expected) {
        return Err(super::denied());
    }
    Ok(())
}
pub(super) fn child(directory: &File, name: &str, is_directory: bool) -> io::Result<File> {
    open(directory, name, if is_directory { 1 } else { 0x40 })
}
pub(super) fn any_child(directory: &File, name: &str) -> io::Result<File> {
    open(directory, name, 0)
}
const STATUS_BUFFER_OVERFLOW: u32 = 0x8000_0005;
const STATUS_NO_MORE_FILES: u32 = 0x8000_0006;

// Walks packed FILE_NAMES_INFORMATION (class 12) entries: NextEntryOffset at byte 0,
// FileIndex at byte 4, FileNameLength at byte 8, UTF-16 FileName at byte 12.
fn parse_names_buffer(buffer: &[u32], valid_bytes: usize, out: &mut Vec<String>) -> io::Result<()> {
    let mut offset = 0usize;
    while offset < valid_bytes {
        if valid_bytes - offset < 12 || !offset.is_multiple_of(4) {
            return Err(super::invalid());
        }
        let entry = &buffer[offset / 4..valid_bytes / 4];
        let next = entry[0] as usize;
        let length = entry[2] as usize;
        let available = if next == 0 {
            valid_bytes - offset
        } else {
            next
        };
        if valid_bytes - offset < available
            || !available.is_multiple_of(4)
            || !length.is_multiple_of(2)
            || length + 12 > available
            || (next != 0 && next < 12)
        {
            return Err(super::invalid());
        }
        // SAFETY: bounds and even byte length checked above; buffer is u32-aligned and UTF-16 starts at byte 12 of the entry.
        let wide =
            unsafe { std::slice::from_raw_parts(entry.as_ptr().cast::<u16>().add(6), length / 2) };
        let name = String::from_utf16(wide).map_err(|_| super::invalid())?;
        if name != "." && name != ".." {
            out.push(name);
        }
        if next == 0 {
            break;
        }
        offset += next;
    }
    Ok(())
}

pub(super) fn names(directory: &File) -> io::Result<Vec<String>> {
    // A separate open description prevents concurrent requests sharing an enumeration cursor.
    let scan = child(directory, ".", true)?;
    let mut result = Vec::new();
    let mut buffer = [0u32; 4096];
    let mut restart = 1;
    loop {
        let mut status = Status {
            status: 0,
            information: 0,
        };
        // SAFETY: synchronous handle, no callbacks; aligned writable buffer of stated size.
        // FileNamesInformation (12) returns the long name, never its DOS short alias.
        let code = unsafe {
            NtQueryDirectoryFile(
                scan.as_raw_handle(),
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                &mut status,
                buffer.as_mut_ptr().cast(),
                size_of_val(&buffer) as u32,
                12,
                0,
                ptr::null(),
                restart,
            )
        };
        restart = 0;
        if code as u32 == STATUS_NO_MORE_FILES {
            break;
        }
        if code < 0 && code as u32 != STATUS_BUFFER_OVERFLOW {
            return Err(error(code));
        }
        if status.information == 0 {
            if code as u32 == STATUS_BUFFER_OVERFLOW {
                return Err(super::invalid());
            }
            continue;
        }
        if status.information > size_of_val(&buffer) || !status.information.is_multiple_of(4) {
            return Err(super::invalid());
        }
        parse_names_buffer(&buffer, status.information, &mut result)?;
    }
    Ok(result)
}

#[cfg(test)]
mod abi_tests {
    use super::*;
    #[test]
    fn native_layout_matches_the_windows_sdk() {
        assert_eq!(size_of::<Status>(), 2 * size_of::<usize>());
        assert_eq!(
            std::mem::offset_of!(Unicode, buffer),
            if size_of::<usize>() == 8 { 8 } else { 4 }
        );
        assert_eq!(
            size_of::<Attributes>(),
            if size_of::<usize>() == 8 { 48 } else { 24 }
        );
        assert_eq!(
            std::mem::offset_of!(Attributes, root),
            if size_of::<usize>() == 8 { 8 } else { 4 }
        );
    }
    fn packed_entries(names: &[&str]) -> Vec<u32> {
        let mut chunks = Vec::new();
        for name in names {
            let wide: Vec<u16> = name.encode_utf16().collect();
            let mut bytes = vec![0u8; (12 + wide.len() * 2).div_ceil(4) * 4];
            bytes[8..12].copy_from_slice(&((wide.len() * 2) as u32).to_le_bytes());
            for (i, unit) in wide.iter().enumerate() {
                bytes[12 + i * 2..14 + i * 2].copy_from_slice(&unit.to_le_bytes());
            }
            chunks.push(bytes);
        }
        let mut all = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let mut bytes = chunk.clone();
            let next = if i + 1 == chunks.len() {
                0u32
            } else {
                chunk.len() as u32
            };
            bytes[0..4].copy_from_slice(&next.to_le_bytes());
            all.extend(bytes);
        }
        all.chunks_exact(4)
            .map(|chunk| u32::from_le_bytes(chunk.try_into().unwrap()))
            .collect()
    }
    fn assert_invalid(result: io::Result<()>) {
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
    #[test]
    fn parse_names_buffer_walks_packed_entries_and_skips_dots() {
        let buffer = packed_entries(&[".", "..", "alpha.js", "Beta file.txt"]);
        let mut names = Vec::new();
        parse_names_buffer(&buffer, buffer.len() * 4, &mut names).unwrap();
        assert_eq!(names, ["alpha.js", "Beta file.txt"]);
    }
    #[test]
    fn parse_names_buffer_rejects_malformed_entries() {
        let valid = packed_entries(&["alpha.js"]);
        let entry_size = valid.len() as u32 * 4;
        let mut out = Vec::new();
        assert_invalid(parse_names_buffer(&valid, 8, &mut out));
        let mut misaligned = packed_entries(&["alpha.js"]);
        misaligned[0] = 13;
        assert_invalid(parse_names_buffer(&misaligned, valid.len() * 4, &mut out));
        let mut out_of_bounds = packed_entries(&["alpha.js"]);
        out_of_bounds[0] = entry_size + 8;
        assert_invalid(parse_names_buffer(
            &out_of_bounds,
            valid.len() * 4,
            &mut out,
        ));
        let mut odd_length = packed_entries(&["alpha.js"]);
        odd_length[2] = 3;
        assert_invalid(parse_names_buffer(&odd_length, valid.len() * 4, &mut out));
        let mut overflowing = packed_entries(&["alpha.js"]);
        overflowing[2] = 24;
        assert_invalid(parse_names_buffer(&overflowing, valid.len() * 4, &mut out));
    }
    #[test]
    fn names_enumerates_large_directory_and_empty_directory() {
        let temporary = tempfile::tempdir().unwrap();
        let label = |i: usize| format!("file-{i:03}-{}.txt", "x".repeat(90));
        for i in 0..150 {
            std::fs::write(temporary.path().join(label(i)), b"").unwrap();
        }
        let entries = names(&root(temporary.path()).unwrap()).unwrap();
        assert_eq!(entries.len(), 150);
        assert!(entries.contains(&label(0)));
        assert!(entries.contains(&label(149)));
        let empty = tempfile::tempdir().unwrap();
        assert!(names(&root(empty.path()).unwrap()).unwrap().is_empty());
    }
}
