// SPDX-License-Identifier: MIT OR Apache-2.0
//! Files on the X11 clipboard (under Wayland through XWayland, as the rest of the clipboard here):
//! `x-special/gnome-copied-files` (GNOME, Xfce, Cinnamon, MATE), `text/uri-list` and
//! `application/x-kde-cutselection` (KDE). arboard offers one target only, so a thread of its own
//! owns the selection after a write, until another owner takes it or the process ends.
use std::{
    path::PathBuf,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use alef_core::{AlefError, ErrorCode};
use x11rb::{
    connection::{Connection, RequestConnection},
    protocol::{
        xproto::{
            AtomEnum, ConnectionExt, CreateWindowAux, EventMask, PropMode, Property,
            SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass,
            SELECTION_NOTIFY_EVENT,
        },
        Event,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
    COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME, NONE,
};

use super::{FileList, FileOperation};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        CLIPBOARD,
        TARGETS,
        INCR,
        ALEF_FILES,
        GNOME: b"x-special/gnome-copied-files",
        URI_LIST: b"text/uri-list",
        KDE_CUT: b"application/x-kde-cutselection",
    }
}

/// How long the owner of the selection has for each answer.
const PATIENCE: Duration = Duration::from_secs(4);
/// The most a foreign owner is read for.
const MAX_READ: usize = 8 * 1024 * 1024;

fn failed(error: impl std::fmt::Display) -> AlefError {
    AlefError::new(ErrorCode::Internal, format!("clipboard: {error}"))
}

fn uri(path: &std::path::Path) -> Result<String, AlefError> {
    url::Url::from_file_path(path)
        .map(String::from)
        .map_err(|()| failed("a path that has no file URI"))
}

/// The local paths among the lines; comments and other schemes are left out.
fn paths_of<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<PathBuf> {
    lines
        .filter_map(|line| url::Url::parse(line.trim_end_matches(['\r', '\0'])).ok())
        .filter(|url| url.scheme() == "file")
        .filter_map(|url| url.to_file_path().ok())
        .collect()
}

/// `copy` or `cut`, then one URI a line.
fn parse_gnome(data: &[u8]) -> FileList {
    let text = String::from_utf8_lossy(data);
    let mut lines = text.lines();
    let operation = match lines.next().map(str::trim) {
        Some("cut") => FileOperation::Cut,
        _ => FileOperation::Copy,
    };
    FileList {
        paths: paths_of(lines),
        operation,
    }
}

/// The targets a write offers, with their data.
fn offers(atoms: &Atoms, files: &FileList) -> Result<Vec<(u32, Vec<u8>)>, AlefError> {
    let uris = files
        .paths
        .iter()
        .map(|path| uri(path))
        .collect::<Result<Vec<_>, _>>()?;
    let cut = files.operation == FileOperation::Cut;
    let verb = if cut { "cut" } else { "copy" };
    let mut offers = vec![
        (
            atoms.GNOME,
            format!("{verb}\n{}", uris.join("\n")).into_bytes(),
        ),
        (
            atoms.URI_LIST,
            uris.iter()
                .map(|uri| format!("{uri}\r\n"))
                .collect::<String>()
                .into_bytes(),
        ),
    ];
    if cut {
        offers.push((atoms.KDE_CUT, b"1".to_vec()));
    }
    Ok(offers)
}

/// A connection with an invisible window of its own.
struct Desk {
    connection: RustConnection,
    window: Window,
    atoms: Atoms,
}

impl Desk {
    fn open() -> Result<Self, AlefError> {
        let (connection, screen) = x11rb::connect(None).map_err(|error| {
            AlefError::new(ErrorCode::NotAvailable, format!("clipboard: {error}"))
        })?;
        let window = connection.generate_id().map_err(failed)?;
        let root = connection
            .setup()
            .roots
            .get(screen)
            .ok_or_else(|| failed("no screen"))?
            .root;
        connection
            .create_window(
                COPY_DEPTH_FROM_PARENT,
                window,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                COPY_FROM_PARENT,
                &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .map_err(failed)?;
        let atoms = Atoms::new(&connection)
            .map_err(failed)?
            .reply()
            .map_err(failed)?;
        Ok(Self {
            connection,
            window,
            atoms,
        })
    }

    fn own(&self) -> Result<(), AlefError> {
        self.connection
            .set_selection_owner(self.window, self.atoms.CLIPBOARD, CURRENT_TIME)
            .map_err(failed)?;
        let owner = self
            .connection
            .get_selection_owner(self.atoms.CLIPBOARD)
            .map_err(failed)?
            .reply()
            .map_err(failed)?
            .owner;
        if owner != self.window {
            return Err(AlefError::new(
                ErrorCode::Busy,
                "clipboard: another program holds it",
            ));
        }
        Ok(())
    }

    /// Answers requests until the selection is taken over or the connection ends.
    fn serve(&self, offers: &[(u32, Vec<u8>)]) {
        while let Ok(event) = self.connection.wait_for_event() {
            match event {
                Event::SelectionRequest(request) => {
                    // A requestor that went away is no reason to stop.
                    let _ = self.answer(&request, offers);
                }
                Event::SelectionClear(clear) if clear.selection == self.atoms.CLIPBOARD => return,
                _ => {}
            }
        }
    }

    fn answer(
        &self,
        request: &SelectionRequestEvent,
        offers: &[(u32, Vec<u8>)],
    ) -> Result<(), x11rb::errors::ConnectionError> {
        // Obsolete clients name no property.
        let property = match request.property {
            NONE => request.target,
            property => property,
        };
        let given = if request.target == self.atoms.TARGETS {
            let mut targets = vec![self.atoms.TARGETS];
            targets.extend(offers.iter().map(|(target, _)| *target));
            self.connection.change_property32(
                PropMode::REPLACE,
                request.requestor,
                property,
                AtomEnum::ATOM,
                &targets,
            )?;
            true
        } else if let Some((target, data)) =
            offers.iter().find(|(target, _)| *target == request.target)
        {
            self.connection.change_property8(
                PropMode::REPLACE,
                request.requestor,
                property,
                *target,
                data,
            )?;
            true
        } else {
            false
        };
        self.connection.send_event(
            false,
            request.requestor,
            EventMask::NO_EVENT,
            SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: request.time,
                requestor: request.requestor,
                selection: request.selection,
                target: request.target,
                property: if given { property } else { NONE },
            },
        )?;
        self.connection.flush()
    }

    fn wait<T>(&self, mut wanted: impl FnMut(Event) -> Option<T>) -> Result<T, AlefError> {
        let deadline = Instant::now() + PATIENCE;
        while Instant::now() < deadline {
            match self.connection.poll_for_event().map_err(failed)? {
                Some(event) => {
                    if let Some(found) = wanted(event) {
                        return Ok(found);
                    }
                }
                None => thread::sleep(Duration::from_millis(2)),
            }
        }
        Err(AlefError::new(
            ErrorCode::Busy,
            "clipboard: its owner does not answer",
        ))
    }

    /// Takes the property of the own window: its type and bytes.
    fn take(&self) -> Result<(u32, Vec<u8>), AlefError> {
        let reply = self
            .connection
            .get_property(
                true,
                self.window,
                self.atoms.ALEF_FILES,
                AtomEnum::ANY,
                0,
                (MAX_READ / 4) as u32,
            )
            .map_err(failed)?
            .reply()
            .map_err(failed)?;
        if reply.bytes_after != 0 {
            return Err(failed("the content is too large"));
        }
        Ok((reply.type_, reply.value))
    }

    /// The bytes of one target; `None` when there is no owner or it does not offer it.
    fn read(&self, target: u32) -> Result<Option<Vec<u8>>, AlefError> {
        self.connection
            .convert_selection(
                self.window,
                self.atoms.CLIPBOARD,
                target,
                self.atoms.ALEF_FILES,
                CURRENT_TIME,
            )
            .map_err(failed)?;
        self.connection.flush().map_err(failed)?;
        let property = self.wait(|event| match event {
            Event::SelectionNotify(notify) if notify.target == target => Some(notify.property),
            _ => None,
        })?;
        if property == NONE {
            return Ok(None);
        }
        let (kind, data) = self.take()?;
        if kind != self.atoms.INCR {
            return Ok(Some(data));
        }
        // In pieces: taking the property asks for the next one, an empty one ends.
        let mut whole = Vec::new();
        loop {
            self.connection.flush().map_err(failed)?;
            self.wait(|event| match event {
                Event::PropertyNotify(notify)
                    if notify.atom == self.atoms.ALEF_FILES
                        && notify.state == Property::NEW_VALUE =>
                {
                    Some(())
                }
                _ => None,
            })?;
            let (kind, piece) = self.take()?;
            // The announcement of the property that said INCR may still be queued.
            if kind == NONE {
                continue;
            }
            if piece.is_empty() {
                return Ok(Some(whole));
            }
            whole.extend(piece);
            if whole.len() > MAX_READ {
                return Err(failed("the content is too large"));
            }
        }
    }
}

pub(super) fn write(files: &FileList) -> Result<(), AlefError> {
    let desk = Desk::open()?;
    let offers = offers(&desk.atoms, files)?;
    // No pieces are sent: what does not fit in one request is refused.
    let most = desk.connection.maximum_request_bytes().saturating_sub(64);
    if offers.iter().any(|(_, data)| data.len() > most) {
        return Err(AlefError::new(
            ErrorCode::InvalidArgument,
            "clipboard: too many files for the clipboard",
        ));
    }
    let (ready, owned) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("alef-clipboard-files".to_owned())
        .spawn(move || {
            let result = desk.own();
            let serving = result.is_ok();
            if ready.send(result).is_ok() && serving {
                desk.serve(&offers);
            }
        })
        .map_err(failed)?;
    owned.recv().map_err(failed)?
}

pub(super) fn read() -> Result<FileList, AlefError> {
    let desk = Desk::open()?;
    if let Some(data) = desk.read(desk.atoms.GNOME)? {
        return Ok(parse_gnome(&data));
    }
    let Some(data) = desk.read(desk.atoms.URI_LIST)? else {
        return Ok(FileList::default());
    };
    let paths = paths_of(String::from_utf8_lossy(&data).lines());
    let cut = desk
        .read(desk.atoms.KDE_CUT)?
        .is_some_and(|mark| mark.starts_with(b"1"));
    Ok(FileList {
        paths,
        operation: if cut {
            FileOperation::Cut
        } else {
            FileOperation::Copy
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ATOMS: Atoms = Atoms {
        CLIPBOARD: 1,
        TARGETS: 2,
        INCR: 3,
        ALEF_FILES: 4,
        GNOME: 5,
        URI_LIST: 6,
        KDE_CUT: 7,
    };

    fn files(operation: FileOperation) -> FileList {
        FileList {
            paths: vec!["/tmp/a b#1.txt".into(), "/tmp/ї%".into()],
            operation,
        }
    }

    #[test]
    fn a_cut_is_marked_for_every_family_and_reads_back() {
        let offers = offers(&ATOMS, &files(FileOperation::Cut)).unwrap();
        let text = |target| {
            let (_, data) = offers.iter().find(|(t, _)| *t == target).unwrap();
            String::from_utf8(data.clone()).unwrap()
        };
        assert_eq!(
            text(ATOMS.GNOME),
            "cut\nfile:///tmp/a%20b%231.txt\nfile:///tmp/%D1%97%25"
        );
        assert_eq!(
            text(ATOMS.URI_LIST),
            "file:///tmp/a%20b%231.txt\r\nfile:///tmp/%D1%97%25\r\n"
        );
        assert_eq!(text(ATOMS.KDE_CUT), "1");
        assert_eq!(
            parse_gnome(text(ATOMS.GNOME).as_bytes()),
            files(FileOperation::Cut)
        );
        assert_eq!(
            paths_of(text(ATOMS.URI_LIST).lines()),
            files(FileOperation::Copy).paths
        );
    }

    #[test]
    fn a_copy_has_no_cut_mark_and_foreign_lines_are_left_out() {
        let offers = offers(&ATOMS, &files(FileOperation::Copy)).unwrap();
        assert!(offers.iter().all(|(target, _)| *target != ATOMS.KDE_CUT));
        let read = parse_gnome(
            b"copy\nhttps://example.org/a\nfile://elsewhere/b\nfile://localhost/c\n# d\n\0",
        );
        assert_eq!(read.paths, [PathBuf::from("/c")]);
        assert_eq!(read.operation, FileOperation::Copy);
    }
}
