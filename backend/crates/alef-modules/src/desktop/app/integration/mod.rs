// SPDX-License-Identifier: MIT OR Apache-2.0
//! Shared native integration identity and launch command. Never captures process arguments or grants.
pub(super) mod deeplink_platform;
pub(super) mod file_types;
#[cfg(any(target_os = "linux", target_os = "macos", test))]
pub(super) mod files;
pub(super) mod launch;
#[cfg(windows)]
pub(super) mod registry;

use self::file_types::Source;
use alef_core::{AlefError, ErrorCode};
use std::path::{Path, PathBuf};

pub(super) fn unavailable(message: impl std::fmt::Display) -> AlefError {
    AlefError::new(
        ErrorCode::NotAvailable,
        format!("app integration: {message}"),
    )
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn data_home_from(
    xdg_data_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Result<PathBuf, AlefError> {
    let from =
        |value: Option<std::ffi::OsString>| value.filter(|v| !v.is_empty()).map(PathBuf::from);
    let data = from(xdg_data_home)
        .or_else(|| from(home).map(|home| home.join(".local/share")))
        .ok_or_else(|| unavailable("HOME is not set"))?;
    if !data.is_absolute() {
        return Err(unavailable("the data folder must be absolute"));
    }
    Ok(data)
}

#[cfg(target_os = "linux")]
pub(super) fn data_home() -> Result<PathBuf, AlefError> {
    data_home_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
}

pub(super) fn text(value: &str) -> Result<&str, AlefError> {
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(unavailable("empty text or control character"));
    }
    Ok(value)
}

/// Hex is reversible, case-insensitive-filesystem safe and cannot inject a path separator.
pub(super) fn safe_id(id: &str) -> Result<String, AlefError> {
    text(id)?;
    if id.len() > 100 {
        return Err(unavailable("application identity exceeds 100 UTF-8 bytes"));
    }
    let mut result = String::from("alef-");
    use std::fmt::Write;
    for byte in id.bytes() {
        write!(&mut result, "{byte:02x}").map_err(unavailable)?;
    }
    Ok(result)
}

pub(super) fn path_text(path: &Path) -> Result<&str, AlefError> {
    text(
        path.to_str()
            .ok_or_else(|| unavailable("path is not Unicode"))?,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchTarget {
    Folder(PathBuf),
    Source(Source),
}

#[derive(Debug)]
pub(super) struct Launch {
    pub name: String,
    pub exe: PathBuf,
    /// A directory launch or an installed/path source launch.
    pub target: LaunchTarget,
}
impl Launch {
    fn current_exe() -> Result<PathBuf, AlefError> {
        let exe = std::env::current_exe()
            .map_err(unavailable)?
            .canonicalize()
            .map_err(unavailable)?;
        #[cfg(windows)]
        let exe = shell_path(&exe)?;
        path_text(&exe)?;
        Ok(exe)
    }
    pub fn resolve(id: &str, folder: &Path) -> Result<Self, AlefError> {
        let name = safe_id(id)?;
        path_text(folder)?;
        if !folder.is_absolute() {
            return Err(unavailable("application folder must be absolute"));
        }
        let folder = folder.canonicalize().map_err(unavailable)?;
        if !folder.is_dir() {
            return Err(unavailable("application folder is not a directory"));
        }
        #[cfg(windows)]
        let folder = shell_path(&folder)?;
        path_text(&folder)?;
        Ok(Self {
            name,
            exe: Self::current_exe()?,
            target: LaunchTarget::Folder(folder),
        })
    }
    pub fn resolve_for(
        id: &str,
        folder: Option<&Path>,
        source: Option<&Source>,
    ) -> Result<Self, AlefError> {
        if let Some(folder) = folder {
            return Self::resolve(id, folder);
        }
        let name = safe_id(id)?;
        match source {
            Some(Source::Installed(pkg_id)) => {
                text(pkg_id)?;
                Ok(Self {
                    name,
                    exe: Self::current_exe()?,
                    target: LaunchTarget::Source(Source::Installed(pkg_id.clone())),
                })
            }
            Some(Source::Path(path)) => {
                let path = path.canonicalize().map_err(unavailable)?;
                #[cfg(windows)]
                let path = shell_path(&path)?;
                path_text(&path)?;
                Ok(Self {
                    name,
                    exe: Self::current_exe()?,
                    target: LaunchTarget::Source(Source::Path(path)),
                })
            }
            None => Err(unavailable(
                "native registration requires an installed application",
            )),
        }
    }
    #[cfg(windows)]
    pub fn windows_command(&self) -> Result<String, AlefError> {
        Ok(self
            .arguments()?
            .into_iter()
            .map(windows_quote)
            .collect::<Vec<_>>()
            .join(" "))
    }
    pub fn arguments(&self) -> Result<Vec<&str>, AlefError> {
        let exe = path_text(&self.exe)?;
        match &self.target {
            LaunchTarget::Folder(folder) => Ok(vec![exe, "--app", path_text(folder)?]),
            LaunchTarget::Source(Source::Installed(id)) => {
                Ok(vec![exe, "--from-shell", "run", text(id)?])
            }
            LaunchTarget::Source(Source::Path(path)) => {
                Ok(vec![exe, "--from-shell", "run", path_text(path)?])
            }
        }
    }
    /// The folder or `alef run` target an ownership marker is tied to.
    pub fn location(&self) -> Result<&str, AlefError> {
        match &self.target {
            LaunchTarget::Folder(folder) => path_text(folder),
            LaunchTarget::Source(Source::Installed(id)) => text(id),
            LaunchTarget::Source(Source::Path(path)) => path_text(path),
        }
    }
}

/// Shell registrations use ordinary drive/UNC paths, not canonicalization's verbatim prefix.
#[cfg(windows)]
fn shell_path(path: &Path) -> Result<PathBuf, AlefError> {
    let value = path_text(path)?;
    let ordinary = if let Some(unc) = value.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(drive) = value.strip_prefix(r"\\?\") {
        let bytes = drive.as_bytes();
        if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || &bytes[1..3] != b":\\" {
            return Err(unavailable("unsupported verbatim shell path"));
        }
        drive.to_owned()
    } else {
        value.to_owned()
    };
    Ok(PathBuf::from(ordinary))
}

/// Windows CommandLineToArgvW/CRT quoting, including trailing backslashes.
#[cfg(any(windows, test))]
pub(super) fn windows_quote(value: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for ch in value.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        out.extend(std::iter::repeat_n(
            '\\',
            if ch == '"' { slashes * 2 + 1 } else { slashes },
        ));
        slashes = 0;
        out.push(ch);
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_are_reversible_and_commands_quote_boundaries() {
        assert_eq!(safe_id("A/é").unwrap(), "alef-412fc3a9");
        assert_ne!(safe_id("A").unwrap(), safe_id("a").unwrap());
        assert!(safe_id("bad\nidentity").is_err());
        assert!(safe_id("").is_err());
        assert!(safe_id(&"x".repeat(101)).is_err());
        assert_eq!(windows_quote("a b\\"), "\"a b\\\\\"");
        assert_eq!(windows_quote("a\"b"), "\"a\\\"b\"");
    }
    #[test]
    fn canonical_launch_only_has_the_mandated_arguments() {
        let scratch = tempfile::tempdir().unwrap();
        let launch = Launch::resolve("test", scratch.path()).unwrap();
        assert_eq!(launch.arguments().unwrap()[1], "--app");
        let expected = scratch.path().canonicalize().unwrap();
        #[cfg(windows)]
        let expected = shell_path(&expected).unwrap();
        assert_eq!(launch.target, LaunchTarget::Folder(expected));
        assert!(Launch::resolve("test", Path::new("relative")).is_err());
        assert!(Launch::resolve("test", Path::new(".")).is_err());
        assert!(text("bad\0value").is_err());
    }
    #[test]
    fn source_launch_runs_installed_packages_and_package_paths() {
        let installed = Source::Installed("org.example.app".into());
        let launch = Launch::resolve_for("org.example.app", None, Some(&installed)).unwrap();
        let args = launch.arguments().unwrap();
        assert_eq!(args.len(), 4);
        assert_eq!(args[1], "--from-shell");
        assert_eq!(args[2], "run");
        assert_eq!(args[3], "org.example.app");
        assert_eq!(launch.location().unwrap(), "org.example.app");
        let scratch = tempfile::tempdir().unwrap();
        let path = Source::Path(scratch.path().to_path_buf());
        let launch = Launch::resolve_for("org.example.path", None, Some(&path)).unwrap();
        let args = launch.arguments().unwrap();
        assert_eq!(args[1], "--from-shell");
        assert_eq!(args[2], "run");
        let expected = scratch.path().canonicalize().unwrap();
        #[cfg(windows)]
        let expected = shell_path(&expected).unwrap();
        assert_eq!(args[3], path_text(&expected).unwrap());
        let launch =
            Launch::resolve_for("org.example.dir", Some(scratch.path()), Some(&installed)).unwrap();
        assert_eq!(launch.arguments().unwrap()[1], "--app");
        let error = Launch::resolve_for("org.example.none", None, None).unwrap_err();
        assert_eq!(error.code, ErrorCode::NotAvailable);
        assert!(error
            .message
            .contains("native registration requires an installed application"));
    }
    #[test]
    fn resolve_for_installed_source_without_a_folder_uses_from_shell_run() {
        let source = Source::Installed("org.example.app".into());
        let launch = Launch::resolve_for("org.example.app", None, Some(&source)).unwrap();
        let args = launch.arguments().unwrap();
        assert_eq!(args.len(), 4);
        assert_eq!(args[1], "--from-shell");
        assert_eq!(args[2], "run");
        assert_eq!(args[3], "org.example.app");
        assert_eq!(launch.location().unwrap(), "org.example.app");
        assert_eq!(
            launch.target,
            LaunchTarget::Source(Source::Installed("org.example.app".into()))
        );
    }
    #[cfg(windows)]
    #[test]
    fn native_parser_round_trips_the_registered_command_without_registry_calls() {
        #[link(name = "shell32")]
        extern "system" {
            fn CommandLineToArgvW(command: *const u16, count: *mut i32) -> *mut *mut u16;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        }
        let parse = |command: &str| {
            let wide: Vec<u16> = command.encode_utf16().chain(Some(0)).collect();
            let mut count = 0;
            // SAFETY: terminated input and writable count; returned allocation is read then freed once.
            unsafe {
                let argv = CommandLineToArgvW(wide.as_ptr(), &mut count);
                assert!(!argv.is_null());
                let result: Vec<String> = std::slice::from_raw_parts(argv, count as usize)
                    .iter()
                    .map(|&arg| {
                        let mut len = 0;
                        while *arg.add(len) != 0 {
                            len += 1;
                        }
                        String::from_utf16(std::slice::from_raw_parts(arg, len)).unwrap()
                    })
                    .collect();
                LocalFree(argv.cast());
                result
            }
        };
        let scratch = tempfile::tempdir().unwrap();
        let launch = Launch::resolve("test", scratch.path()).unwrap();
        assert!(!path_text(&launch.exe).unwrap().starts_with(r"\\?\"));
        let expected: Vec<String> = launch
            .arguments()
            .unwrap()
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(parse(&launch.windows_command().unwrap()), expected);
        let launch = Launch {
            name: "test".into(),
            exe: PathBuf::from(r"C:\Program Files\Alef\alef.exe"),
            target: LaunchTarget::Folder(PathBuf::from(r"C:\app folder\")),
        };
        let expected: Vec<String> = launch
            .arguments()
            .unwrap()
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(parse(&launch.windows_command().unwrap()), expected);
        assert_eq!(
            parse(&format!("alef.exe {}", windows_quote("a\"b\\"))),
            ["alef.exe", "a\"b\\"]
        );
        assert_eq!(
            shell_path(Path::new(r"\\?\UNC\server\share\app")).unwrap(),
            PathBuf::from(r"\\server\share\app")
        );
        assert!(shell_path(Path::new(r"\\?\Volume{invalid}\app")).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn non_unicode_paths_are_rejected() {
        use std::os::unix::ffi::OsStringExt;
        let path = PathBuf::from(std::ffi::OsString::from_vec(vec![255]));
        assert!(path_text(&path).is_err());
    }
}
