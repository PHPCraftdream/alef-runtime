// SPDX-License-Identifier: MIT OR Apache-2.0
//! Per extension: a MIME type with its glob, a desktop entry that opens it, and that entry as the
//! default. An extension the MIME database already knows is never taken over.
#[cfg(target_os = "linux")]
use std::path::PathBuf;

use alef_core::{security::manifest::FileType, AlefError};

use super::super::files::desktop_argument;
use super::Association;
#[cfg(target_os = "linux")]
use super::FileTypeAction;

/// The MIME type an extension declared by an application gets.
fn mime(extension: &str) -> String {
    format!("application/x-alef-{extension}")
}

/// The name, without a suffix, of the files of an application for an extension.
fn stem(association: &Association, extension: &str) -> String {
    format!("{}-{extension}", association.name)
}

/// The desktop entry that opens files of the type.
fn entry(association: &Association, one: &FileType) -> Result<String, AlefError> {
    let mut exec = Vec::new();
    for part in association.command(&one.argument)? {
        exec.push(desktop_argument(&part)?);
    }
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName={}\nExec={} %f\nMimeType={};\nNoDisplay=true\nTerminal=false\n",
        one.description.replace('\\', "\\\\"),
        exec.join(" "),
        mime(&one.extension)
    ))
}

/// The package of the shared MIME database that names the type.
fn package(one: &FileType) -> String {
    let description = one
        .description
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<mime-info xmlns=\"http://www.freedesktop.org/standards/shared-mime-info\">\n  <mime-type type=\"{}\">\n    <comment>{description}</comment>\n    <glob pattern=\"*.{}\"/>\n  </mime-type>\n</mime-info>\n",
        mime(&one.extension),
        one.extension
    )
}

/// Whether a `globs2` file of the database gives the extension to a type that is not ours.
fn known(globs: &str, extension: &str) -> bool {
    let pattern = format!("*.{extension}");
    let ours = mime(extension);
    globs.lines().any(|line| {
        let mut fields = line.split(':');
        let (_weight, kind, glob) = (fields.next(), fields.next(), fields.next());
        glob.is_some_and(|glob| glob.eq_ignore_ascii_case(&pattern)) && kind != Some(ours.as_str())
    })
}

/// The data folder of the user.
#[cfg(target_os = "linux")]
fn data_home() -> Result<PathBuf, AlefError> {
    let from = |variable: &str| {
        std::env::var_os(variable)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let data = from("XDG_DATA_HOME")
        .or_else(|| from("HOME").map(|home| home.join(".local/share")))
        .ok_or_else(|| super::super::unavailable("HOME is not set"))?;
    if !data.is_absolute() {
        return Err(super::super::unavailable(
            "the data folder must be absolute",
        ));
    }
    Ok(data)
}

#[cfg(target_os = "linux")]
pub(super) fn apply(
    association: &Association,
    types: &[FileType],
    action: FileTypeAction,
) -> Result<bool, AlefError> {
    use super::super::files::{command, enabled, forget, put};

    let data = data_home()?;
    let mime_home = data.join("mime");
    let packages = mime_home.join("packages");
    let applications = data.join("applications");
    let desktop_of = |one: &FileType| format!("{}.desktop", stem(association, &one.extension));
    let package_of =
        |one: &FileType| packages.join(format!("{}.xml", stem(association, &one.extension)));
    match action {
        FileTypeAction::Query => {
            for one in types {
                let desktop = desktop_of(one);
                let registered = enabled(&applications.join(&desktop), &entry(association, one)?)?
                    && enabled(&package_of(one), &package(one))?
                    && command("xdg-mime", &["query", "default", &mime(&one.extension)])?
                        == desktop;
                if !registered {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        FileTypeAction::Register => {
            // Every extension is checked before anything is written.
            let databases = [PathBuf::from("/usr/share/mime"), mime_home.clone()];
            for database in &databases {
                let globs = std::fs::read_to_string(database.join("globs2")).unwrap_or_default();
                if let Some(one) = types.iter().find(|one| known(&globs, &one.extension)) {
                    return Err(super::super::unavailable(format!(
                        ".{} is a type the system already knows",
                        one.extension
                    )));
                }
            }
            for one in types {
                put(
                    &applications.join(desktop_of(one)),
                    &entry(association, one)?,
                )?;
                put(&package_of(one), &package(one))?;
            }
            command("update-mime-database", &[&mime_home.to_string_lossy()])?;
            for one in types {
                command(
                    "xdg-mime",
                    &["default", &desktop_of(one), &mime(&one.extension)],
                )?;
            }
            Ok(true)
        }
        FileTypeAction::Unregister => {
            let mut changed = false;
            for one in types {
                changed |= forget(&applications.join(desktop_of(one)))?;
                changed |= forget(&package_of(one))?;
            }
            if changed {
                command("update-mime-database", &[&mime_home.to_string_lossy()])?;
            }
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn association() -> Association {
        Association {
            name: "alef-6f".to_owned(),
            exe: PathBuf::from("/opt/alef"),
            target: Some("/home/u/My Apps/a.alef".to_owned()),
        }
    }

    fn file_type() -> FileType {
        FileType {
            extension: "alefproject".to_owned(),
            description: "A <project> & more".to_owned(),
            argument: "project".to_owned(),
        }
    }

    #[test]
    fn the_entry_passes_the_file_to_the_option_and_the_package_names_the_glob() {
        let entry = entry(&association(), &file_type()).unwrap();
        assert!(entry.contains(
            "Exec=\"/opt/alef\" \"--from-shell\" \"run\" \"/home/u/My Apps/a.alef\" \"--\" \"--project\" %f\n"
        ));
        assert!(entry.contains("MimeType=application/x-alef-alefproject;\n"));
        let package = package(&file_type());
        assert!(package.contains("<comment>A &lt;project&gt; &amp; more</comment>"));
        assert!(package.contains("<glob pattern=\"*.alefproject\"/>"));
        assert_eq!(stem(&association(), "alefproject"), "alef-6f-alefproject");
    }

    #[test]
    fn an_extension_the_database_knows_under_another_type_is_taken() {
        let globs =
            "# comment\n50:text/plain:*.txt\n50:application/x-alef-alefproject:*.alefproject\n";
        assert!(known(globs, "txt"));
        assert!(known(globs, "TXT") || known("50:text/plain:*.TXT\n", "txt"));
        assert!(!known(globs, "alefproject"));
        assert!(!known(globs, "xt"));
    }
}
