// SPDX-License-Identifier: MIT OR Apache-2.0
//! `shell`: hands a URL or a file to the desktop. `openExternal` needs the URL inside the
//! `shell.openExternal` scope; `openPath` and `showInFolder` read access to the path, `trash` write
//! access. `openPath` does not start a program: what the desktop would run instead of show (an
//! executable, a script, a shortcut, an application bundle) is refused by its extension against a
//! list, otherwise "read and open" would be a way around `cli.exec`. The list is a floor: an
//! extension the user has bound to an interpreter of their own is not known to it.
//! Starting is `launch`, a right of its own (`shell.launch`).
pub mod context_menu;
pub mod dialog;
pub mod icon;
#[cfg(all(unix, not(target_os = "macos")))]
#[path = "icon/linux.rs"]
mod icon_linux;
#[cfg(target_os = "macos")]
#[path = "icon/macos.rs"]
mod icon_macos;
#[cfg(windows)]
#[path = "icon/windows.rs"]
mod icon_windows;
#[cfg(any(windows, target_os = "macos"))]
use std::process::{Command, Stdio};
use std::{
    collections::VecDeque,
    fmt::Debug,
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use alef_core::{
    registry::{command::Reply, context::CallContext, dispatch::Registry},
    security::{
        consent::Decision,
        permissions::{Permission, Reach},
    },
    AlefError, ErrorCode,
};
use serde::Deserialize;

/// What the desktop is asked to do. Calls may block; the module runs them off the async threads.
pub trait ShellBackend: Send + Sync + Debug {
    /// Opens a web address in the browser of the user.
    fn open_external(&self, url: &str) -> Result<(), AlefError>;
    /// Opens a file or folder with the program the desktop has for it.
    fn open_path(&self, path: &Path) -> Result<(), AlefError>;
    /// Does what a double click on the file does: a program is started.
    fn launch(&self, path: &Path) -> Result<(), AlefError> {
        self.open_path(path)
    }
    /// Shows the file in the file manager, selected where the file manager can do that.
    fn show_in_folder(&self, path: &Path) -> Result<(), AlefError>;
    /// Moves the file or folder to the trash.
    fn trash(&self, path: &Path) -> Result<(), AlefError>;
}

/// A request a [`PretendShell`] received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellRequest {
    pub operation: &'static str,
    pub target: String,
}

/// A desktop that says yes and does nothing: for runs that must not open windows, browsers or
/// file managers or delete files of the user. Keeps what it was asked and, when given a file,
/// appends it there as one JSON line per request.
#[derive(Debug, Default)]
pub struct PretendShell {
    log: Option<PathBuf>,
    asked: Mutex<VecDeque<ShellRequest>>,
}

impl PretendShell {
    pub fn logging_to(path: PathBuf) -> Self {
        Self {
            log: Some(path),
            asked: Mutex::default(),
        }
    }

    /// What it was asked, in order.
    pub fn asked(&self) -> Vec<ShellRequest> {
        self.asked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    fn take(&self, operation: &'static str, target: &str) -> Result<(), AlefError> {
        let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        if asked.len() == 256 {
            asked.pop_front();
        }
        asked.push_back(ShellRequest {
            operation,
            target: target.to_owned(),
        });
        if let Some(path) = &self.log {
            let line = serde_json::json!({ "operation": operation, "target": target });
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut file| writeln!(file, "{line}"))
                .map_err(|error| {
                    AlefError::new(ErrorCode::Internal, format!("shell log: {error}"))
                })?;
        }
        Ok(())
    }
}

impl ShellBackend for PretendShell {
    fn open_external(&self, url: &str) -> Result<(), AlefError> {
        self.take("openExternal", url)
    }
    fn open_path(&self, path: &Path) -> Result<(), AlefError> {
        self.take("openPath", &path.to_string_lossy())
    }
    fn launch(&self, path: &Path) -> Result<(), AlefError> {
        self.take("launch", &path.to_string_lossy())
    }
    fn show_in_folder(&self, path: &Path) -> Result<(), AlefError> {
        self.take("showInFolder", &path.to_string_lossy())
    }
    fn trash(&self, path: &Path) -> Result<(), AlefError> {
        self.take("trash", &path.to_string_lossy())
    }
}

/// The desktop of the user.
#[derive(Debug, Default)]
pub struct SystemShell;

fn failed(what: &str, error: impl std::fmt::Display) -> AlefError {
    AlefError::new(ErrorCode::Internal, format!("shell.{what}: {error}"))
}

impl ShellBackend for SystemShell {
    fn open_external(&self, url: &str) -> Result<(), AlefError> {
        opener::open_browser(url).map_err(|error| failed("openExternal", error))
    }

    fn open_path(&self, path: &Path) -> Result<(), AlefError> {
        opener::open(path).map_err(|error| failed("openPath", error))
    }

    fn launch(&self, path: &Path) -> Result<(), AlefError> {
        start(path).map_err(|error| failed("launch", error))
    }

    fn show_in_folder(&self, path: &Path) -> Result<(), AlefError> {
        reveal(path).map_err(|error| failed("showInFolder", error))
    }

    fn trash(&self, path: &Path) -> Result<(), AlefError> {
        trash::delete(path).map_err(|error| failed("trash", error))
    }
}

/// Opens the file as `ShellExecute` does by default, with its own folder as the working one.
#[cfg(windows)]
fn start(path: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    fn wide(path: &Path) -> std::io::Result<Vec<u16>> {
        let mut text: Vec<u16> = path.as_os_str().encode_wide().collect();
        if text.contains(&0) {
            return Err(ErrorKind::InvalidInput.into());
        }
        text.push(0);
        Ok(text)
    }
    let file = wide(path)?;
    let folder = path.parent().map(wide).transpose()?;
    // SAFETY: both strings are NUL-terminated and outlive the call; null means "no value".
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            std::ptr::null(),
            file.as_ptr(),
            std::ptr::null(),
            folder.as_ref().map_or(std::ptr::null(), |f| f.as_ptr()),
            SW_SHOWNORMAL,
        )
    };
    // The documented contract: a value above 32 is success.
    if result as usize > 32 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn start(path: &Path) -> std::io::Result<()> {
    opener::open(path).map_err(std::io::Error::other)
}

/// A file manager runs desktop entries and programs itself: `xdg-open` would show them.
#[cfg(all(unix, not(target_os = "macos")))]
fn start(path: &Path) -> std::io::Result<()> {
    if is_trusted_entry(path) {
        return start_entry(path);
    }
    if is_native_program(path) {
        return spawn_detached(path);
    }
    opener::open(path).map_err(std::io::Error::other)
}

/// A `.desktop` file is started only with an execute bit, the mark of trust file managers ask for.
#[cfg(all(unix, not(target_os = "macos")))]
fn is_trusted_entry(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.extension().is_some_and(|e| e == "desktop")
        && fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// `Exec`, `Path` and `Terminal` of the entry are read by the desktop library.
#[cfg(all(unix, not(target_os = "macos")))]
fn start_entry(path: &Path) -> std::io::Result<()> {
    use gio::prelude::AppInfoExt;
    let entry = gio::DesktopAppInfo::from_filename(path)
        .ok_or_else(|| std::io::Error::other("not a desktop entry that can be started"))?;
    entry
        .launch(&[], None::<&gio::AppLaunchContext>)
        .map_err(std::io::Error::other)
}

/// A file with an execute bit that the kernel runs: an ELF binary or a `#!` script.
#[cfg(all(unix, not(target_os = "macos")))]
fn is_native_program(path: &Path) -> bool {
    use std::{io::Read, os::unix::fs::PermissionsExt};
    let executable = fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
    let mut head = [0; 4];
    executable
        && fs::File::open(path)
            .and_then(|mut file| file.read_exact(&mut head))
            .is_ok()
        && (head == *b"\x7fELF" || head.starts_with(b"#!"))
}

/// Starts the program in its folder, in a process group of its own, without a shell or arguments.
#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_detached(path: &Path) -> std::io::Result<()> {
    use std::{
        os::unix::process::CommandExt,
        process::{Command, Stdio},
    };
    let mut command = Command::new(path);
    if let Some(folder) = path.parent() {
        command.current_dir(folder);
    }
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // Reaped when it ends, so that it leaves no zombie.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Starts the file manager on the file and returns without waiting for it.
#[cfg(windows)]
fn reveal(path: &Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    // Explorer reads the whole tail as one argument; a path never holds a quote on Windows.
    Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

#[cfg(target_os = "macos")]
fn reveal(path: &Path) -> std::io::Result<()> {
    let status = Command::new("open")
        .arg("-R")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "open -R exited with {status}"
        )));
    }
    Ok(())
}

/// There is no common way to select a file: the folder that holds it is opened.
#[cfg(not(any(windows, target_os = "macos")))]
fn reveal(path: &Path) -> std::io::Result<()> {
    let folder = if path.is_dir() {
        Some(path)
    } else {
        path.parent()
    };
    let folder = folder.ok_or_else(|| std::io::Error::from(ErrorKind::NotFound))?;
    opener::open(folder).map_err(std::io::Error::other)
}

const WINDOWS_PROGRAMS: &[&str] = &[
    "exe",
    "com",
    "bat",
    "cmd",
    "ps1",
    "psm1",
    "vbs",
    "vbe",
    "js",
    "jse",
    "wsf",
    "wsh",
    "msi",
    "msp",
    "scr",
    "lnk",
    "url",
    "hta",
    "cpl",
    "reg",
    "pif",
    "jar",
    "msc",
    "application",
    "gadget",
    "appref-ms",
    "mht",
    "settingcontent-ms",
    "py",
    "pyw",
    "pyz",
    "pyzw",
    "ahk",
    "rb",
    "pl",
    "vb",
    "wsc",
    "sct",
    "ws",
    "job",
    "msu",
    "msix",
    "msixbundle",
    "appx",
    "appxbundle",
    "appinstaller",
    "jnlp",
    "vsto",
    "xll",
    "wll",
    "scf",
    "inf",
    "ins",
    "isp",
    "xbap",
    "library-ms",
    "theme",
    "themepack",
    "diagcab",
    "diagcfg",
    "diagpkg",
    "shs",
    "shb",
    "msh",
    "msh1",
    "msh2",
    "mshxml",
    "msh1xml",
    "msh2xml",
    "ps1xml",
    "psc1",
    "psc2",
    "chm",
    "hlp",
    "mst",
    "ops",
    "prf",
    "prg",
    "pcd",
    "ade",
    "adp",
    "mde",
    "fxp",
    "plg",
    "xnk",
    "pyc",
    "pyo",
    "rbw",
    "au3",
    "website",
    "mhtml",
    "searchconnector-ms",
    "wsb",
    "mda",
    "mdb",
    "accde",
];

const MAC_PROGRAMS: &[&str] = &[
    "app", "command", "sh", "tool", "pkg", "mpkg", "scpt", "workflow", "terminal", "jar",
    "inetloc", "fileloc", "webloc",
];

/// Whether Windows associates the extension with a dangerous file type.
#[cfg(windows)]
fn assoc_is_dangerous(extension: &str) -> bool {
    let assoc: Vec<u16> = format!(".{extension}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `assoc` is a NUL-terminated UTF-16 string that outlives the call, and the
    // function only reads it for the duration of the call.
    unsafe { windows_sys::Win32::UI::Shell::AssocIsDangerous(assoc.as_ptr()) != 0 }
}

/// Whether opening the path would run something instead of showing it. Judged on the name on
/// every system (a file renamed to `.bat` and copied to Windows is still a script) and, where
/// there are execute bits, on those too.
pub(crate) fn opens_by_running(path: &Path) -> bool {
    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if WINDOWS_PROGRAMS.contains(&extension.as_str())
        || MAC_PROGRAMS.contains(&extension.as_str())
        || extension == "desktop"
    {
        return true;
    }
    #[cfg(windows)]
    if !extension.is_empty() && assoc_is_dangerous(&extension) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(path) {
            return meta.is_file() && meta.permissions().mode() & 0o111 != 0;
        }
    }
    false
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UrlArgs {
    url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathArgs {
    path: String,
}

async fn blocking(
    backend: &Arc<dyn ShellBackend>,
    work: impl FnOnce(&dyn ShellBackend) -> Result<(), AlefError> + Send + 'static,
) -> Result<(), AlefError> {
    let backend = backend.clone();
    tokio::task::spawn_blocking(move || work(backend.as_ref()))
        .await
        .map_err(|error| AlefError::new(ErrorCode::Internal, format!("shell: {error}")))?
}

fn missing(path: &Path) -> AlefError {
    AlefError::new(
        ErrorCode::NotFound,
        format!("shell: {} does not exist", path.display()),
    )
}

/// The path must be there (a dangling link counts as there); the answer is the same whichever
/// desktop is behind the module.
fn existing(path: &Path) -> Result<(), AlefError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Err(missing(path)),
        Err(error) => Err(failed("path", error)),
    }
}

/// The desktop of the user and the stand-in for a command whose right was given as a stand-in.
struct Pair {
    real: Arc<dyn ShellBackend>,
    stand_in: Arc<dyn ShellBackend>,
}

impl Pair {
    /// What the user decided for the right of this command (the address, the path) picks the desktop.
    fn pick(&self, ctx: &CallContext) -> Arc<dyn ShellBackend> {
        self.backend(ctx.decision())
    }
    /// The desktop of a decision: the stand-in when the user chose one.
    fn backend(&self, decision: Decision) -> Arc<dyn ShellBackend> {
        if decision == Decision::Substitute {
            self.stand_in.clone()
        } else {
            self.real.clone()
        }
    }
}

pub(crate) fn register(
    registry: &mut Registry,
    backend: Arc<dyn ShellBackend>,
) -> Result<(), AlefError> {
    icon::register(registry)?;
    let pair = Arc::new(Pair {
        real: backend.clone(),
        stand_in: Arc::new(PretendShell::default()),
    });
    let this = pair.clone();
    registry
        .command::<UrlArgs>("shell.openExternal")?
        .permission(Permission::ShellOpenExternal, |args| Some(args.url.clone()))
        .substitutes()
        .handler(move |ctx, args| {
            let backend = this.pick(&ctx);
            async move {
                blocking(&backend, move |b| b.open_external(&args.url)).await?;
                Ok(Reply::Json(serde_json::Value::Null))
            }
        })?;
    let this = pair.clone();
    registry
        .command::<PathArgs>("shell.openPath")?
        .permission(Permission::FsRead, |args| Some(args.path.clone()))
        .substitutes()
        .handler(move |ctx, args| {
            let backend = this.pick(&ctx);
            async move {
                let path = ctx.permissions.authorize_path(
                    Permission::FsRead,
                    Some(&args.path),
                    &ctx.grants(),
                )?;
                existing(&path)?;
                if opens_by_running(&path) {
                    return Err(AlefError::new(
                        ErrorCode::PermissionDenied,
                        "shell.openPath does not start programs",
                    ));
                }
                blocking(&backend, move |b| b.open_path(&path)).await?;
                Ok(Reply::Json(serde_json::Value::Null))
            }
        })?;
    let this = pair.clone();
    registry
        .command::<PathArgs>("shell.launch")?
        .permission(Permission::ShellLaunch, |_| None)
        .substitutes()
        .handler(move |ctx, args| {
            let this = this.clone();
            async move {
                let (path, read) = ctx.permissions.authorize(
                    Permission::FsRead,
                    Some(&args.path),
                    &ctx.grants(),
                )?;
                // A stand-in for either right starts nothing.
                let backend = if ctx.decision().stricter(read) == Decision::Substitute {
                    this.stand_in.clone()
                } else {
                    this.real.clone()
                };
                existing(&path)?;
                blocking(&backend, move |b| b.launch(&path)).await?;
                Ok(Reply::Json(serde_json::Value::Null))
            }
        })?;
    let this = pair.clone();
    registry
        .command::<PathArgs>("shell.showInFolder")?
        .permission(Permission::FsRead, |args| Some(args.path.clone()))
        .substitutes()
        .handler(move |ctx, args| {
            let backend = this.pick(&ctx);
            async move {
                let path = ctx.permissions.authorize_path(
                    Permission::FsRead,
                    Some(&args.path),
                    &ctx.grants(),
                )?;
                existing(&path)?;
                blocking(&backend, move |b| b.show_in_folder(&path)).await?;
                Ok(Reply::Json(serde_json::Value::Null))
            }
        })?;
    let this = pair.clone();
    registry
        .command::<PathArgs>("shell.trash")?
        // A link is trashed itself, not what it leads to; a dangling link is still an entry.
        .handler(move |ctx, args| {
            let this = this.clone();
            async move {
                let grants = ctx.grants();
                let authorized = ctx
                    .permissions
                    .clone()
                    .authorize_at_async(
                        Permission::FsWrite,
                        Some(&args.path),
                        &grants,
                        Reach::Entry,
                    )
                    .await?;
                let path = authorized.path;
                let backend = this.backend(authorized.decision);
                ctx.permissions.check_tree(Permission::FsWrite, &path)?;
                existing(&path)?;
                blocking(&backend, move |b| b.trash(&path)).await?;
                Ok(Reply::Json(serde_json::Value::Null))
            }
        })?;
    context_menu::register(registry, backend)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_programs_open_by_running() {
        for extension in [
            "pyc",
            "pyo",
            "rbw",
            "au3",
            "website",
            "mhtml",
            "searchconnector-ms",
            "wsb",
            "mda",
            "mdb",
            "accde",
            "inetloc",
            "fileloc",
            "webloc",
            "PYC",
        ] {
            let path = PathBuf::from(format!("file.{extension}"));
            assert!(opens_by_running(&path), "{extension} should be refused");
        }
    }

    #[test]
    fn ordinary_files_do_not_open_by_running() {
        for extension in ["txt", "png", "rs"] {
            let path = PathBuf::from(format!("file.{extension}"));
            assert!(!opens_by_running(&path), "{extension} should be allowed");
        }
    }

    #[test]
    fn pretend_shell_keeps_last_256_requests() {
        let shell = PretendShell::default();
        for index in 0..300 {
            shell.take("openPath", &format!("file-{index}")).unwrap();
        }
        let asked = shell.asked();
        assert_eq!(asked.len(), 256);
        for (offset, request) in asked.iter().enumerate() {
            assert_eq!(request.target, format!("file-{}", offset + 44));
        }
    }

    #[test]
    fn pretend_shell_keeps_ten_requests_in_order() {
        let shell = PretendShell::default();
        for index in 0..10 {
            shell.take("openPath", &format!("file-{index}")).unwrap();
        }
        let asked = shell.asked();
        assert_eq!(asked.len(), 10);
        for (index, request) in asked.iter().enumerate() {
            assert_eq!(request.target, format!("file-{index}"));
            assert_eq!(request.operation, "openPath");
        }
    }
}
