// SPDX-License-Identifier: MIT OR Apache-2.0
//! Files on the Windows clipboard: `CF_HDROP` with `Preferred DropEffect`, both set in one opening
//! of the clipboard. Written here because arboard has no effect and resolves links in the paths.
use std::{
    ffi::OsString,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    ptr, thread,
    time::Duration,
};

use alef_core::{AlefError, ErrorCode};
use windows_sys::{
    w,
    Win32::{
        Foundation::GlobalFree,
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard,
                RegisterClipboardFormatW, SetClipboardData,
            },
            Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE},
            Ole::{CF_HDROP, DROPEFFECT_COPY, DROPEFFECT_MOVE},
        },
        UI::Shell::{DragQueryFileW, DROPFILES},
    },
};

use super::{FileList, FileOperation};

const ATTEMPTS: u32 = 20;

fn failed(what: &str) -> AlefError {
    let error = std::io::Error::last_os_error();
    AlefError::new(ErrorCode::Internal, format!("clipboard: {what}: {error}"))
}

/// The open clipboard, closed on drop.
struct Open;

impl Open {
    fn new() -> Result<Self, AlefError> {
        for _ in 0..ATTEMPTS {
            // SAFETY: a null owner is allowed; a success is paired with CloseClipboard in drop.
            if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
                return Ok(Self);
            }
            thread::sleep(Duration::from_millis(10));
        }
        Err(AlefError::new(
            ErrorCode::Busy,
            "clipboard: another program holds it",
        ))
    }

    /// Hands a copy of `bytes` to the clipboard.
    fn set(&self, format: u32, bytes: &[u8]) -> Result<(), AlefError> {
        // SAFETY: the block has the length of `bytes` and is written while locked; the clipboard
        // owns it after a successful SetClipboardData, else it is freed here.
        unsafe {
            let block = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
            if block.is_null() {
                return Err(failed("GlobalAlloc"));
            }
            let target = GlobalLock(block);
            if target.is_null() {
                let error = failed("GlobalLock");
                GlobalFree(block);
                return Err(error);
            }
            ptr::copy_nonoverlapping(bytes.as_ptr(), target.cast::<u8>(), bytes.len());
            GlobalUnlock(block);
            if SetClipboardData(format, block).is_null() {
                let error = failed("SetClipboardData");
                GlobalFree(block);
                return Err(error);
            }
        }
        Ok(())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: this value exists only while the clipboard is open.
        unsafe { CloseClipboard() };
    }
}

fn drop_effect() -> Result<u32, AlefError> {
    // SAFETY: the name is a terminated wide string.
    match unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) } {
        0 => Err(failed("RegisterClipboardFormat")),
        format => Ok(format),
    }
}

/// `DROPFILES`, then the wide paths, each terminated, then one more terminator.
fn hdrop(paths: &[PathBuf]) -> Vec<u8> {
    let header = std::mem::size_of::<DROPFILES>();
    let mut bytes = vec![0; header];
    bytes[..4].copy_from_slice(&(header as u32).to_le_bytes());
    // fWide is the last field.
    bytes[header - 4..header].copy_from_slice(&1i32.to_le_bytes());
    let names = paths
        .iter()
        .flat_map(|path| path.as_os_str().encode_wide().chain([0]))
        .chain([0]);
    bytes.extend(names.flat_map(u16::to_le_bytes));
    bytes
}

pub(super) fn write(files: &FileList) -> Result<(), AlefError> {
    let format = drop_effect()?;
    let effect = match files.operation {
        FileOperation::Copy => DROPEFFECT_COPY,
        FileOperation::Cut => DROPEFFECT_MOVE,
    };
    let open = Open::new()?;
    // SAFETY: the clipboard is open.
    if unsafe { EmptyClipboard() } == 0 {
        return Err(failed("EmptyClipboard"));
    }
    // The effect first: a failure between the two must not leave a cut to be read as a copy.
    open.set(format, &effect.to_le_bytes())?;
    open.set(u32::from(CF_HDROP), &hdrop(&files.paths))
}

pub(super) fn read() -> Result<FileList, AlefError> {
    let format = drop_effect()?;
    let _open = Open::new()?;
    let mut files = FileList::default();
    // SAFETY: the handles belong to the clipboard, which stays open; each is checked before use.
    unsafe {
        let dropped = GetClipboardData(u32::from(CF_HDROP));
        if dropped.is_null() {
            return Ok(files);
        }
        let count = DragQueryFileW(dropped, u32::MAX, ptr::null_mut(), 0);
        for index in 0..count {
            let length = DragQueryFileW(dropped, index, ptr::null_mut(), 0);
            let mut name = vec![0u16; length as usize + 1];
            let written = DragQueryFileW(dropped, index, name.as_mut_ptr(), length + 1);
            name.truncate(written as usize);
            files.paths.push(OsString::from_wide(&name).into());
        }
        let effect = GetClipboardData(format);
        if !effect.is_null() && GlobalSize(effect) >= 4 {
            let value = GlobalLock(effect);
            if !value.is_null() {
                if value.cast::<u32>().read_unaligned() & DROPEFFECT_MOVE != 0 {
                    files.operation = FileOperation::Cut;
                }
                GlobalUnlock(effect);
            }
        }
    }
    Ok(files)
}
