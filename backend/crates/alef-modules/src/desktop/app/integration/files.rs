// SPDX-License-Identifier: MIT OR Apache-2.0
//! Exact-content ownership and atomic creation; never replace a foreign entry.
#![cfg_attr(windows, allow(dead_code))] // Unix encoders are also tested on Windows.
use super::{text, unavailable, Launch};
use alef_core::AlefError;
use std::{fs, io::Write, path::Path};

fn contents(path: &Path) -> Result<Option<Vec<u8>>, AlefError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            Err(unavailable("integration entry is not a regular file"))
        }
        Ok(_) => fs::read(path).map(Some).map_err(unavailable),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(unavailable(e)),
    }
}

pub(in crate::desktop::app) fn enabled(path: &Path, expected: &str) -> Result<bool, AlefError> {
    Ok(contents(path)?.is_some_and(|bytes| bytes == expected.as_bytes()))
}

pub(in crate::desktop::app) fn change(
    path: &Path,
    expected: &str,
    enable: bool,
) -> Result<(), AlefError> {
    if let Some(bytes) = contents(path)? {
        if bytes != expected.as_bytes() {
            return Err(unavailable(
                "entry belongs to another command; refusing to change it",
            ));
        }
        if !enable {
            match fs::remove_file(path) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(unavailable(e)),
            }
        }
        return Ok(());
    }
    if !enable {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| unavailable("entry has no parent"))?;
    fs::create_dir_all(parent).map_err(unavailable)?;
    let mut pending = tempfile::NamedTempFile::new_in(parent).map_err(unavailable)?;
    pending
        .write_all(expected.as_bytes())
        .map_err(unavailable)?;
    pending.as_file().sync_all().map_err(unavailable)?;
    match pending.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(_e) if enabled(path, expected)? => Ok(()),
        Err(e) => Err(unavailable(e.error)),
    }
}

/// Writes a file whose name belongs to the application, replacing what an earlier start wrote.
#[cfg(target_os = "linux")]
pub(in crate::desktop::app) fn put(path: &Path, content: &str) -> Result<(), AlefError> {
    if contents(path)?.is_some_and(|bytes| bytes == content.as_bytes()) {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| unavailable("entry has no parent"))?;
    fs::create_dir_all(parent).map_err(unavailable)?;
    let mut pending = tempfile::NamedTempFile::new_in(parent).map_err(unavailable)?;
    pending.write_all(content.as_bytes()).map_err(unavailable)?;
    pending.as_file().sync_all().map_err(unavailable)?;
    pending.persist(path).map_err(unavailable)?;
    Ok(())
}

/// Removes a file whose name belongs to the application; whether there was one.
#[cfg(target_os = "linux")]
pub(in crate::desktop::app) fn forget(path: &Path) -> Result<bool, AlefError> {
    if contents(path)?.is_none() {
        return Ok(false);
    }
    fs::remove_file(path).map_err(unavailable)?;
    Ok(true)
}

/// Runs a tool of the desktop and gives its short answer; the wait is bounded.
#[cfg(target_os = "linux")]
pub(in crate::desktop::app) fn command(program: &str, args: &[&str]) -> Result<String, AlefError> {
    use std::{
        io::{Read, Seek},
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    // Redirect stdout to a file rather than a pipe: a noisy child cannot deadlock the wait.
    // Only this owned child handle is killed. Every wait, including post-kill reaping, is bounded.
    let output = tempfile::tempfile().map_err(unavailable)?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(output.try_clone().map_err(unavailable)?)
        .stderr(Stdio::null())
        .spawn()
        .map_err(unavailable)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().map_err(unavailable)? {
            if !status.success() {
                return Err(unavailable(format!("{program} failed")));
            }
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let reap = Instant::now() + Duration::from_secs(1);
            while Instant::now() < reap {
                if child.try_wait().map_err(unavailable)?.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            return Err(unavailable(format!("{program} timed out")));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if output.metadata().map_err(unavailable)?.len() > 8192 {
        return Err(unavailable(format!("{program} output too large")));
    }
    let mut output = output;
    output.rewind().map_err(unavailable)?;
    let mut result = String::new();
    output
        .take(8193)
        .read_to_string(&mut result)
        .map_err(unavailable)?;
    Ok(result.trim().to_owned())
}

/// Desktop Entry string escaping is applied after Exec argument escaping (two parsing layers).
#[cfg(any(target_os = "linux", test))]
pub(in crate::desktop::app) fn desktop_argument(value: &str) -> Result<String, AlefError> {
    text(value)?;
    let mut exec = String::from("\"");
    for ch in value.chars() {
        match ch {
            '%' => exec.push_str("%%"),
            '\\' | '"' | '`' | '$' => {
                exec.push('\\');
                exec.push(ch);
            }
            _ => exec.push(ch),
        }
    }
    exec.push('"');
    Ok(exec.replace('\\', "\\\\"))
}

#[cfg(any(target_os = "linux", test))]
pub(in crate::desktop::app) fn desktop(launch: &Launch) -> Result<String, AlefError> {
    let args = launch
        .arguments()?
        .into_iter()
        .map(desktop_argument)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName={}\nExec={}\nTerminal=false\n",
        launch.name,
        args.join(" ")
    ))
}
#[cfg(any(target_os = "macos", test))]
fn xml(value: &str) -> Result<String, AlefError> {
    text(value)?;
    Ok(value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;"))
}
#[cfg(any(target_os = "macos", test))]
pub(in crate::desktop::app) fn plist(launch: &Launch) -> Result<String, AlefError> {
    let mut args = String::new();
    for arg in launch.arguments()? {
        args.push_str(&format!("<string>{}</string>", xml(arg)?));
    }
    Ok(format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>{}</string><key>ProgramArguments</key><array>{args}</array><key>RunAtLoad</key><true/></dict></plist>\n", launch.name))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn atomic_owned_entries_are_idempotent_and_foreign_entries_survive() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("autostart/test.desktop");
        change(&path, "owned", false).unwrap();
        assert!(!enabled(&path, "owned").unwrap());
        change(&path, "owned", true).unwrap();
        change(&path, "owned", true).unwrap();
        assert!(enabled(&path, "owned").unwrap());
        fs::write(&path, "foreign").unwrap();
        assert!(!enabled(&path, "owned").unwrap());
        assert!(change(&path, "owned", true).is_err());
        assert!(change(&path, "owned", false).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "foreign");
        fs::write(&path, "owned").unwrap();
        change(&path, "owned", false).unwrap();
        assert!(!path.exists());
        change(&path, "owned", false).unwrap();
    }
    #[test]
    fn platform_encodings_preserve_reserved_characters() {
        assert_eq!(
            desktop_argument("a% b\\\"$`").unwrap(),
            "\"a%% b\\\\\\\\\\\\\"\\\\$\\\\`\""
        );
        assert!(desktop_argument("a\nb").is_err());
        assert_eq!(xml("<&>\"'").unwrap(), "&lt;&amp;&gt;&quot;&apos;");
        let scratch = tempfile::tempdir().unwrap();
        let launch = Launch::resolve("org.test", scratch.path()).unwrap();
        let entry = desktop(&launch).unwrap();
        assert!(entry.starts_with("[Desktop Entry]\nType=Application\n"));
        assert!(entry.contains("\"--app\""));
        let entry = plist(&launch).unwrap();
        assert!(entry.contains("<key>RunAtLoad</key><true/>"));
        assert!(entry.contains("<string>--app</string>"));
        assert_eq!(entry.matches("<string>").count(), 4);
    }
    #[test]
    fn installed_package_entry_and_plist_run_the_source() {
        let installed = crate::desktop::app::Source::Installed("org.example.app".into());
        let launch = Launch::resolve_source("org.example.app", None, Some(&installed)).unwrap();
        let entry = desktop(&launch).unwrap();
        assert!(entry.contains("\"--from-shell\" \"run\" \"org.example.app\""));
        let entry = plist(&launch).unwrap();
        assert!(entry.contains(
            "<string>--from-shell</string><string>run</string><string>org.example.app</string>"
        ));
        assert_eq!(entry.matches("<string>").count(), 5);
    }
}
