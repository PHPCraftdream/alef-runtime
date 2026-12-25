// SPDX-License-Identifier: MIT OR Apache-2.0
//! Files on the macOS pasteboard: one `public.file-url` item per path. The system has no mark for a
//! cut (Finder decides when pasting), so a private type keeps it for readers that are this runtime.
//! Written here because arboard has no such type and resolves links in the paths.
use std::path::PathBuf;

use alef_core::{AlefError, ErrorCode};
use objc2::{rc::autoreleasepool, runtime::ProtocolObject};
use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardTypeFileURL, NSPasteboardWriting};
use objc2_foundation::{NSArray, NSString, NSURL};

use super::{FileList, FileOperation};

const CUT: &str = "org.alef-runtime.file-cut";

fn failed(what: &str) -> AlefError {
    AlefError::new(ErrorCode::Internal, format!("clipboard: {what} failed"))
}

pub(super) fn write(files: &FileList) -> Result<(), AlefError> {
    autoreleasepool(|_| {
        let cut = NSString::from_str(CUT);
        let mut items = Vec::with_capacity(files.paths.len());
        for path in &files.paths {
            let path = path
                .to_str()
                .ok_or_else(|| failed("reading a path as text"))?;
            let url = NSURL::fileURLWithPath(&NSString::from_str(path))
                .absoluteString()
                .ok_or_else(|| failed("making a file URL"))?;
            let item = NSPasteboardItem::new();
            // SAFETY: a constant of AppKit.
            if !item.setString_forType(&url, unsafe { NSPasteboardTypeFileURL }) {
                return Err(failed("setting a file URL"));
            }
            if files.operation == FileOperation::Cut
                && items.is_empty()
                && !item.setString_forType(&NSString::from_str("cut"), &cut)
            {
                return Err(failed("marking the cut"));
            }
            let item: objc2::rc::Retained<ProtocolObject<dyn NSPasteboardWriting>> =
                ProtocolObject::from_retained(item);
            items.push(item);
        }
        let board = NSPasteboard::generalPasteboard();
        board.clearContents();
        if !board.writeObjects(&NSArray::from_retained_slice(&items)) {
            return Err(failed("writing to the pasteboard"));
        }
        Ok(())
    })
}

pub(super) fn read() -> Result<FileList, AlefError> {
    autoreleasepool(|_| {
        let cut = NSString::from_str(CUT);
        let mut files = FileList::default();
        let Some(items) = NSPasteboard::generalPasteboard().pasteboardItems() else {
            return Ok(files);
        };
        for item in items.iter() {
            if item.stringForType(&cut).is_some() {
                files.operation = FileOperation::Cut;
            }
            // SAFETY: a constant of AppKit.
            let url = item.stringForType(unsafe { NSPasteboardTypeFileURL });
            // `path` also resolves the file reference URLs that Finder may give.
            let path = url
                .and_then(|url| NSURL::URLWithString(&url))
                .filter(|url| url.isFileURL())
                .and_then(|url| url.path());
            if let Some(path) = path {
                files.paths.push(PathBuf::from(path.to_string()));
            }
        }
        Ok(files)
    })
}
