// SPDX-License-Identifier: MIT OR Apache-2.0
//! `HKCU\Software\Classes`: a class of the application per extension, and the extension naming it.
//! Tests write only names of their own, removed after.
use std::ptr;

use alef_core::{security::manifest::FileType, AlefError};
use windows_sys::Win32::{
    System::Registry::{HKEY, HKEY_LOCAL_MACHINE},
    UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST},
};

use super::super::registry::{default_of, delete_if_empty, encoded, Key};
use super::super::{unavailable, windows_quote};
use super::{Association, FileTypeAction};

const CLASSES: &str = "Software\\Classes";

/// The class of the application for an extension.
fn class(association: &Association, extension: &str) -> String {
    format!("{}.{extension}", association.name)
}

/// The command line the system runs for a double click; `%1` is the file.
fn command(association: &Association, option: &str) -> Result<String, AlefError> {
    let parts = association.command(option)?;
    // Explorer expands `%` sequences of a command: a path holding one would be rewritten.
    if parts.iter().any(|part| part.contains('%')) {
        return Err(unavailable("a path with % cannot be registered"));
    }
    let quoted: Vec<String> = parts.iter().map(|part| windows_quote(part)).collect();
    Ok(format!("{} \"%1\"", quoted.join(" ")))
}

pub(super) fn apply(
    association: &Association,
    types: &[FileType],
    action: FileTypeAction,
) -> Result<bool, AlefError> {
    apply_in(association, types, action, (HKEY_LOCAL_MACHINE, CLASSES))
}

/// `machine` is where the types of every user are looked up.
fn apply_in(
    association: &Association,
    types: &[FileType],
    action: FileTypeAction,
    machine: (HKEY, &str),
) -> Result<bool, AlefError> {
    match action {
        FileTypeAction::Query => {
            for one in types {
                if !is_registered(association, one)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        FileTypeAction::Register => {
            // Every extension is checked before anything is written.
            for one in types {
                free(association, &one.extension, machine)?;
            }
            for one in types {
                write(association, one)?;
            }
            notify();
            Ok(true)
        }
        FileTypeAction::Unregister => {
            for one in types {
                remove(association, &one.extension)?;
            }
            notify();
            Ok(false)
        }
    }
}

/// Refuses an extension that another program handles, for this user or for the whole machine.
fn free(
    association: &Association,
    extension: &str,
    (root, classes): (HKEY, &str),
) -> Result<(), AlefError> {
    let ours = encoded(&class(association, extension));
    let empty = encoded("");
    let user = match Key::at(&format!("{CLASSES}\\.{extension}"), false)? {
        Some(key) => key.read_default()?,
        None => None,
    };
    let taken = match user {
        Some(value) if value == ours => false,
        Some(value) if value != empty => true,
        _ => default_of(root, &format!("{classes}\\.{extension}"))?
            .is_some_and(|value| value != empty && value != ours),
    };
    if taken {
        return Err(unavailable(format!(
            ".{extension} is handled by another program"
        )));
    }
    Ok(())
}

fn is_registered(association: &Association, one: &FileType) -> Result<bool, AlefError> {
    let class = class(association, &one.extension);
    let Some(extension) = Key::at(&format!("{CLASSES}\\.{}", one.extension), false)? else {
        return Ok(false);
    };
    if extension.read_default()? != Some(encoded(&class)) {
        return Ok(false);
    }
    let path = format!("{CLASSES}\\{class}\\shell\\open\\command");
    let Some(key) = Key::at(&path, false)? else {
        return Ok(false);
    };
    Ok(key.read_default()? == Some(encoded(&command(association, &one.argument)?)))
}

/// The class first, then the extension: a half-written class is named by nothing.
fn write(association: &Association, one: &FileType) -> Result<(), AlefError> {
    let class = class(association, &one.extension);
    let command = command(association, &one.argument)?;
    let icon = format!(
        "{},0",
        windows_quote(&association.command(&one.argument)?[0])
    );
    for (path, value) in [
        (format!("{CLASSES}\\{class}"), one.description.as_str()),
        (format!("{CLASSES}\\{class}\\DefaultIcon"), icon.as_str()),
        (
            format!("{CLASSES}\\{class}\\shell\\open\\command"),
            command.as_str(),
        ),
        (format!("{CLASSES}\\.{}", one.extension), class.as_str()),
    ] {
        Key::at(&path, true)?
            .ok_or_else(|| unavailable("missing registry key"))?
            .set("", value)?;
    }
    Ok(())
}

/// Takes back what is named after the application; keys go only while they are empty.
fn remove(association: &Association, extension: &str) -> Result<(), AlefError> {
    let class = class(association, extension);
    let dotted = format!("{CLASSES}\\.{extension}");
    if let Some(key) = Key::at(&dotted, false)? {
        key.remove_if("", &class)?;
        drop(key);
        delete_if_empty(&dotted)?;
    }
    let root = format!("{CLASSES}\\{class}");
    for suffix in [
        "\\shell\\open\\command",
        "\\shell\\open",
        "\\shell",
        "\\DefaultIcon",
        "",
    ] {
        let path = format!("{root}{suffix}");
        if let Some(key) = Key::at(&path, false)? {
            key.remove("")?;
            drop(key);
            delete_if_empty(&path)?;
        }
    }
    Ok(())
}

/// Tells the shell that associations changed, so that it forgets what it remembered.
fn notify() {
    // SAFETY: this event takes no items; both pointers are null and nothing is retained.
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as _,
            SHCNF_IDLIST as _,
            ptr::null(),
            ptr::null(),
        )
    };
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use windows_sys::Win32::System::Registry::{RegDeleteTreeW, HKEY_CURRENT_USER};

    use super::super::super::registry::wide;
    use super::*;

    /// A name no other test and no program has.
    fn unique() -> String {
        static SERIAL: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        format!(
            "au{:x}x{}",
            nanos & 0xffff_ffff_ffff,
            SERIAL.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// Removes a key of this test with everything below it.
    struct Tree(String);
    impl Drop for Tree {
        fn drop(&mut self) {
            let path = wide(&self.0);
            // SAFETY: predefined HKCU and a terminated path of a key this test made.
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, path.as_ptr()) };
        }
    }

    fn association(target: &str) -> Association {
        Association {
            name: unique(),
            exe: PathBuf::from(r"C:\unit\alef.exe"),
            target: Some(target.to_owned()),
        }
    }

    fn file_type(extension: &str) -> FileType {
        FileType {
            extension: extension.to_owned(),
            description: "Unit file".to_owned(),
            argument: "project".to_owned(),
        }
    }

    fn value(path: &str) -> Option<Vec<u8>> {
        Key::at(path, false)
            .unwrap()
            .and_then(|key| key.read_default().unwrap())
    }

    #[test]
    fn the_command_quotes_every_part_and_refuses_percent() {
        let made = command(&association(r"C:\My Apps\a.alef"), "project").unwrap();
        assert_eq!(
            made,
            r#""C:\unit\alef.exe" "--from-shell" "run" "C:\My Apps\a.alef" "--" "--project" "%1""#
        );
        assert!(command(&association(r"C:\100%\a.alef"), "project").is_err());
    }

    #[test]
    fn a_type_is_registered_followed_and_removed_with_its_keys() {
        let first = association(r"C:\unit\one.alef");
        let types = [file_type(&unique())];
        let dotted = format!("{CLASSES}\\.{}", types[0].extension);
        let class_path = format!("{CLASSES}\\{}", class(&first, &types[0].extension));
        let _cleanup = (Tree(dotted.clone()), Tree(class_path.clone()));
        let query = |who: &Association| apply(who, &types, FileTypeAction::Query).unwrap();
        assert!(!query(&first));
        for _ in 0..2 {
            assert!(apply(&first, &types, FileTypeAction::Register).unwrap());
            assert!(query(&first));
        }
        assert_eq!(
            value(&dotted),
            Some(encoded(&class(&first, &types[0].extension)))
        );
        // The same application started from another place takes its own class over.
        let moved = Association {
            name: first.name.clone(),
            exe: first.exe.clone(),
            target: Some(r"C:\unit\two.alef".to_owned()),
        };
        assert!(!query(&moved));
        assert!(apply(&moved, &types, FileTypeAction::Register).unwrap());
        assert!(query(&moved));
        for _ in 0..2 {
            assert!(!apply(&moved, &types, FileTypeAction::Unregister).unwrap());
            assert!(Key::at(&dotted, false).unwrap().is_none());
            assert!(Key::at(&class_path, false).unwrap().is_none());
        }
    }

    #[test]
    fn an_extension_of_another_program_is_neither_taken_nor_removed() {
        let ours = association(r"C:\unit\one.alef");
        let types = [file_type(&unique()), file_type(&unique())];
        let taken = format!("{CLASSES}\\.{}", types[1].extension);
        let free_path = format!("{CLASSES}\\.{}", types[0].extension);
        let _cleanup = (Tree(taken.clone()), Tree(free_path.clone()));
        Key::at(&taken, true)
            .unwrap()
            .unwrap()
            .set("", "Other.Program")
            .unwrap();
        assert!(apply(&ours, &types, FileTypeAction::Register).is_err());
        assert!(
            Key::at(&free_path, false).unwrap().is_none(),
            "nothing is written when one of the batch is refused"
        );
        apply(&ours, &types[1..], FileTypeAction::Unregister).unwrap();
        assert_eq!(value(&taken), Some(encoded("Other.Program")));
    }

    #[test]
    fn an_extension_the_machine_handles_is_not_shadowed() {
        let ours = association(r"C:\unit\one.alef");
        let types = [file_type(&unique())];
        let machine = format!("Software\\{}", unique());
        let classes = format!("{machine}\\Classes");
        let dotted = format!("{CLASSES}\\.{}", types[0].extension);
        let _cleanup = (Tree(machine), Tree(dotted.clone()));
        Key::at(&format!("{classes}\\.{}", types[0].extension), true)
            .unwrap()
            .unwrap()
            .set("", "Machine.Program")
            .unwrap();
        let root = (HKEY_CURRENT_USER, classes.as_str());
        assert!(apply_in(&ours, &types, FileTypeAction::Register, root).is_err());
        assert!(Key::at(&dotted, false).unwrap().is_none());
    }
}
