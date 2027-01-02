// SPDX-License-Identifier: MIT OR Apache-2.0
//! The layout of the runtime store: one strict-semver folder per installed version,
//! each holding exactly one launcher binary, listed and selected fail-closed.
use std::{
    fmt, io,
    path::{Path, PathBuf},
};

use alef_core::security::manifest::{runtime_requirement_met, validate_package_version};

use crate::consent::runtime_home;

/// `FILE_ATTRIBUTE_REPARSE_POINT`: any link-like Windows object is refused.
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// The binary file name every installed version folder must contain.
#[cfg(windows)]
pub const BINARY_NAME: &str = "alef.exe";
/// The binary file name every installed version folder must contain.
#[cfg(not(windows))]
pub const BINARY_NAME: &str = "alef";

/// The version-independent launcher folder under the runtime home.
pub const LAUNCHER_DIR: &str = "bin";

/// The root folder of the runtime store under the launcher's runtime home.
pub fn root() -> PathBuf {
    runtime_home().join("runtimes")
}

/// One installed runtime version and the path of its binary.
/// Versions stay strings: this crate has no direct dependency on the parser's type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// The exact installed version, a strict `MAJOR.MINOR.PATCH` string.
    pub version: String,
    /// The published binary inside the version folder.
    pub binary: PathBuf,
}

/// Why a store command did not complete.
#[derive(Debug)]
pub enum StoreError {
    /// Exit 2: the inputs themselves are unusable.
    InvalidArgument(String),
    /// Exit 2: the version is already in the store.
    AlreadyInstalled(String),
    /// Exit 1: the store failed.
    Store(io::Error),
}

impl StoreError {
    pub fn exit(&self) -> u8 {
        match self {
            Self::InvalidArgument(_) | Self::AlreadyInstalled(_) => 2,
            Self::Store(_) => 1,
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArgument(message) => write!(f, "INVALID_ARGUMENT: {message}"),
            Self::AlreadyInstalled(message) => write!(f, "ALREADY_INSTALLED: {message}"),
            Self::Store(error) => write!(f, "RUNTIME_STORE: {error}"),
        }
    }
}

/// True only for a strict `MAJOR.MINOR.PATCH` version: no prerelease, no build metadata.
pub(crate) fn is_plain_semver(name: &str) -> bool {
    let version = match validate_package_version(name) {
        Ok(version) => version,
        Err(_) => return false,
    };
    if !version.pre.is_empty() || !version.build.is_empty() {
        return false;
    }
    true
}

/// True only for a plain regular file: no symlink, no Windows reparse attribute.
pub(crate) fn is_regular_file(path: &Path) -> bool {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return false,
    };
    if metadata.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    metadata.is_file()
}

/// True only for a directory itself, not a symlink or reparse point.
pub(crate) fn is_plain_directory(path: &Path) -> bool {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return false,
    };
    if metadata.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    metadata.is_dir()
}

/// Rejects a non-directory root before any traversal; missing roots are allowed.
pub(crate) fn check_root(root: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) if is_plain_directory(root) => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the runtime store root is not a plain directory",
        )),
    }
}

/// Lists every installed version in `root`, oldest first.
pub fn installed_in(root: &Path) -> io::Result<Vec<Installed>> {
    let root = root.components().collect::<PathBuf>();
    check_root(&root)?;
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut installed = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_plain_semver(&name) || !is_plain_directory(&entry.path()) {
            continue;
        }
        if is_regular_file(&entry.path().join(BINARY_NAME)) {
            installed.push(Installed {
                version: name,
                binary: entry.path().join(BINARY_NAME),
            });
        }
    }
    installed.sort_by(|a, b| {
        let a = validate_package_version(&a.version).expect("plain semver checked");
        let b = validate_package_version(&b.version).expect("plain semver checked");
        a.cmp(&b)
    });
    Ok(installed)
}

/// Lists every installed version, oldest first.
pub fn installed() -> io::Result<Vec<Installed>> {
    installed_in(&root())
}

/// The highest installed version in `root` that satisfies `requirement`, if any.
pub fn select_in(root: &Path, requirement: &str) -> io::Result<Option<Installed>> {
    Ok(installed_in(root)?
        .into_iter()
        .rev()
        .find(|entry| runtime_requirement_met(requirement, &entry.version)))
}

/// Syncs `bin_dir` best-effort on Unix and returns `Ok(Some(launcher))`.
pub fn ensure_launcher_in(home: &Path, root: &Path) -> Result<Option<PathBuf>, StoreError> {
    let installed = installed_in(root).map_err(StoreError::Store)?;
    if installed.is_empty() {
        return Ok(None);
    }
    let best = installed
        .iter()
        .max_by(|a, b| version_key(&a.version).cmp(&version_key(&b.version)))
        .expect("non-empty installed list");
    let bin_dir = home.join(LAUNCHER_DIR);
    std::fs::create_dir_all(&bin_dir).map_err(StoreError::Store)?;
    if !is_plain_directory(&bin_dir) {
        return Err(StoreError::Store(io::Error::new(
            io::ErrorKind::InvalidData,
            "the launcher directory is not a plain directory",
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(StoreError::Store)?;
    }
    let launcher = bin_dir.join(BINARY_NAME);
    if is_regular_file(&launcher) {
        return Ok(Some(launcher));
    }
    let (temp, mut file) =
        crate::runtimes::install::new_temp(&bin_dir).map_err(StoreError::Store)?;
    let staged = (|| -> io::Result<()> {
        let mut source = std::fs::File::open(&best.binary)?;
        io::copy(&mut source, &mut file)?;
        std::io::Write::flush(&mut file)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
        }
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(error) = staged {
        let _ = std::fs::remove_file(&temp);
        return Err(StoreError::Store(error));
    }
    let published = publish_launcher(&temp, &launcher);
    match published {
        Ok(()) => {}
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            return Err(StoreError::Store(error));
        }
    }
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(&bin_dir) {
        let _ = dir.sync_all();
    }
    Ok(Some(launcher))
}

/// Publishes the staged launcher no-clobber: a lost race to an existing launcher is success.
#[cfg(unix)]
fn publish_launcher(temp: &Path, launcher: &Path) -> io::Result<()> {
    match std::fs::hard_link(temp, launcher) {
        Ok(()) => {
            let _ = std::fs::remove_file(temp);
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(temp);
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Publishes the staged launcher no-clobber: a lost race to an existing launcher is success.
#[cfg(windows)]
fn publish_launcher(temp: &Path, launcher: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let temp_wide: Vec<u16> = temp.as_os_str().encode_wide().chain(Some(0)).collect();
    let launcher_wide: Vec<u16> = launcher.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: both vectors hold NUL-terminated UTF-16 paths and stay alive for the call;
    // flags 0 never replace a destination.
    if unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(
            temp_wide.as_ptr(),
            launcher_wide.as_ptr(),
            0,
        )
    } != 0
    {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::AlreadyExists || error.raw_os_error() == Some(183) {
        let _ = std::fs::remove_file(temp);
        return Ok(());
    }
    Err(error)
}

/// Publishes the staged launcher no-clobber on platforms without link/rename publishing.
#[cfg(not(any(unix, windows)))]
fn publish_launcher(_temp: &Path, _launcher: &Path) -> io::Result<()> {
    Err(io::Error::other(
        "launcher publication is not supported on this platform",
    ))
}

/// The numeric `MAJOR.MINOR.PATCH` key used to order installed versions.
fn version_key(version: &str) -> (u64, u64, u64) {
    let mut parts = version.split('.');
    let major = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    (major, minor, patch)
}

/// The version-independent launcher path under `home`.
pub fn launcher_path_in(home: &Path) -> PathBuf {
    home.join(LAUNCHER_DIR).join(BINARY_NAME)
}

/// The highest installed version that satisfies `requirement`, if any.
pub fn select(requirement: &str) -> io::Result<Option<Installed>> {
    select_in(&root(), requirement)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtimes::support::Scratch;

    fn place(root: &Path, version: &str) -> PathBuf {
        let folder = root.join(version);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(BINARY_NAME), version.as_bytes()).unwrap();
        folder
    }

    #[test]
    fn installed_ignores_folders_that_are_not_strict_semver_names() {
        let temp = Scratch::new();
        for name in [
            "1.0",
            "1.0.0-beta",
            "1.0.0+build",
            "01.2.3",
            "v1.0.0",
            "notaversion",
        ] {
            place(temp.path(), name);
        }
        assert!(installed_in(temp.path()).unwrap().is_empty());
        assert!(is_plain_semver("1.0.0"));
        assert!(!is_plain_semver("1.0.0-beta+build"));
    }

    #[test]
    fn installed_ignores_a_plain_file_in_place_of_a_version_folder() {
        let temp = Scratch::new();
        std::fs::write(temp.path().join("1.0.0"), "a file").unwrap();
        assert!(installed_in(temp.path()).unwrap().is_empty());
    }

    #[test]
    fn installed_ignores_a_version_folder_without_a_regular_binary() {
        let temp = Scratch::new();
        std::fs::create_dir_all(temp.path().join("1.0.0")).unwrap();
        std::fs::create_dir_all(temp.path().join("2.0.0").join(BINARY_NAME)).unwrap();
        #[cfg(unix)]
        {
            let real = temp.path().join("real");
            std::fs::write(&real, "content").unwrap();
            std::fs::create_dir_all(temp.path().join("3.0.0")).unwrap();
            std::os::unix::fs::symlink(&real, temp.path().join("3.0.0").join(BINARY_NAME)).unwrap();
        }
        assert!(installed_in(temp.path()).unwrap().is_empty());
    }

    #[test]
    fn installed_lists_versions_from_oldest_to_newest() {
        let temp = Scratch::new();
        let root = temp.path();
        place(root, "0.1.0");
        place(root, "0.10.0");
        place(root, "0.2.0");
        place(root, "1.0.0");
        let installed = installed_in(root).unwrap();
        let versions: Vec<&str> = installed.iter().map(|e| e.version.as_str()).collect();
        assert_eq!(versions, ["0.1.0", "0.2.0", "0.10.0", "1.0.0"]);
        for entry in &installed {
            assert_eq!(entry.binary, root.join(&entry.version).join(BINARY_NAME));
        }
    }

    #[test]
    fn a_missing_store_root_counts_as_no_runtimes_installed() {
        let temp = Scratch::new();
        assert_eq!(
            installed_in(&temp.path().join("missing")).unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn select_picks_the_highest_installed_version_that_satisfies_the_requirement() {
        let temp = Scratch::new();
        let root = temp.path();
        place(root, "1.0.0");
        place(root, "1.2.0");
        place(root, "2.0.0");
        assert_eq!(
            select_in(root, "^1").unwrap().map(|e| e.version),
            Some("1.2.0".to_owned())
        );
        assert_eq!(
            select_in(root, "=1.0.0").unwrap().map(|e| e.version),
            Some("1.0.0".to_owned())
        );
        place(root, "0.2.0");
        assert_eq!(select_in(root, "^0.1").unwrap(), None);
    }

    #[test]
    fn select_returns_none_when_no_installed_version_fits() {
        let temp = Scratch::new();
        let root = temp.path();
        place(root, "0.1.0");
        assert_eq!(select_in(root, "^999").unwrap(), None);
        assert_eq!(
            select_in(&temp.path().join("missing"), "^0.1").unwrap(),
            None
        );
    }

    #[test]
    fn ensure_launcher_creates_version_independent_launcher_for_highest_installed() {
        let temp = Scratch::new();
        let home = temp.path().join("home");
        let root = temp.path().join("store");
        place(&root, "1.9.0");
        place(&root, "1.10.0");
        let launcher = ensure_launcher_in(&home, &root).unwrap();
        assert_eq!(launcher, Some(home.join("bin").join(BINARY_NAME)));
        let launcher = launcher.unwrap();
        assert!(is_regular_file(&launcher));
        assert_eq!(std::fs::read(&launcher).unwrap(), b"1.10.0");
        place(&root, "2.0.0");
        let launcher = ensure_launcher_in(&home, &root).unwrap();
        assert_eq!(launcher, Some(home.join("bin").join(BINARY_NAME)));
        assert!(is_regular_file(&launcher.unwrap()));
    }

    #[test]
    fn ensure_launcher_returns_none_when_store_is_empty() {
        let temp = Scratch::new();
        let home = temp.path().join("home");
        let root = temp.path().join("store");
        assert_eq!(ensure_launcher_in(&home, &root).unwrap(), None);
        assert!(!home.join("bin").exists());
    }

    #[cfg(unix)]
    #[test]
    fn listing_refuses_a_link_root_and_ignores_a_link_version_folder() {
        let temp = Scratch::new();
        let outside = Scratch::new();
        place(outside.path(), "1.0.0");
        let linked_root = temp.path().join("linked-root");
        std::os::unix::fs::symlink(outside.path(), &linked_root).unwrap();
        assert!(installed_in(&linked_root).is_err());
        std::os::unix::fs::symlink(outside.path().join("1.0.0"), temp.path().join("2.0.0"))
            .unwrap();
        assert!(installed_in(temp.path()).unwrap().is_empty());
        assert_eq!(
            std::fs::read(outside.path().join("1.0.0").join(BINARY_NAME)).unwrap(),
            b"1.0.0"
        );
    }
}
