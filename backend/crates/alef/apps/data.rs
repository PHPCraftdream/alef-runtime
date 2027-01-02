// SPDX-License-Identifier: MIT OR Apache-2.0
//! Export and import of the data of one application: a `.zip` archive of its data directory
//! with a Ktav manifest (`alef-data.ktav`) that lists every file with its size and SHA-256.
//! The Servo browser profile and file locks never travel: they are runtime-owned, not user data.
use alef_core::security::{authority::Authority, consent::Identity};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::zip::{ZipArchive, ZipWriter};

/// The archive file that carries the manifest.
pub const MANIFEST_NAME: &str = "alef-data.ktav";
const FORMAT: u32 = 1;
/// zip32 holds at most 65 534 entries and the manifest is one of them.
const MAX_FILES: usize = 65_533;
const MAX_TOTAL: u64 = 64 << 30;
/// zip32 per-entry limit; `0xFFFFFFFF` marks zip64, which this format refuses.
const MAX_FILE: u64 = u32::MAX as u64 - 1;

/// What an export archived or an import replaced.
#[derive(Debug, Clone, Default)]
pub struct DataStats {
    pub files: u64,
    pub bytes: u64,
    /// Where the replaced data of the import were kept (`None` on export).
    pub backup: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    id: String,
    created: String,
    files: Vec<ManifestFile>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestFile {
    path: String,
    size: u64,
    sha256: String,
}

/// UTC RFC3339 for a Unix timestamp in seconds: `1970-01-01T00:00:00Z`.
fn rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn now() -> u64 {
    UNIX_EPOCH
        .elapsed()
        .map(|t| t.as_secs())
        .unwrap_or_default()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Whether a relative path is excluded from the archive: the Servo profile, file locks and
/// anything that is not a plain file.
fn excluded(relative: &Path, is_dir: bool, metadata: &fs::Metadata) -> bool {
    if relative
        .components()
        .next()
        .and_then(|part| part.as_os_str().to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("servo"))
    {
        return true;
    }
    if relative
        .file_name()
        .is_some_and(|name| name.to_string_lossy().ends_with(".lock"))
    {
        return true;
    }
    if is_dir {
        return false;
    }
    if metadata.is_symlink() {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let kind = metadata.file_type();
        if kind.is_socket() || kind.is_fifo() {
            return true;
        }
    }
    false
}

/// Collects the archived files of `data_dir` in a deterministic order.
fn collect(data_dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut stack = vec![PathBuf::new()];
    let mut files = Vec::new();
    while let Some(relative) = stack.pop() {
        let full = data_dir.join(&relative);
        let read = fs::read_dir(&full)
            .map_err(|error| format!("cannot read {}: {error}", full.display()))?;
        let mut children = Vec::new();
        for entry in read {
            children
                .push(entry.map_err(|error| format!("cannot read {}: {error}", full.display()))?);
        }
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let child_relative = relative.join(child.file_name());
            let metadata = fs::symlink_metadata(child.path())
                .map_err(|error| format!("cannot read {}: {error}", child.path().display()))?;
            if excluded(&child_relative, metadata.is_dir(), &metadata) {
                continue;
            }
            if metadata.is_dir() {
                stack.push(child_relative);
            } else if metadata.is_file() {
                let name = child_relative.to_str().ok_or_else(|| {
                    format!(
                        "the data folder holds a name that is not UTF-8: {}",
                        child_relative.display()
                    )
                })?;
                files.push((name.replace(std::path::MAIN_SEPARATOR, "/"), child.path()));
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Serializes a manifest the way the one Ktav codec of the runtime writes its state files.
fn manifest_bytes(manifest: &Manifest) -> Result<Vec<u8>, String> {
    alef_core::security::permissions::store::to_bytes(manifest)
        .map_err(|error| format!("cannot write the manifest: {error}"))
}

fn parse_manifest(bytes: &[u8]) -> Result<Manifest, String> {
    let manifest: Manifest = alef_core::security::permissions::store::from_bytes(bytes)
        .map_err(|error| format!("the manifest does not parse: {error}"))?;
    if manifest.format != FORMAT {
        return Err(format!(
            "unsupported archive format {} (this build reads {FORMAT})",
            manifest.format
        ));
    }
    Ok(manifest)
}

/// One validation pass over an archive for the confirmation dialog and before every import:
/// manifest present and sane, every path safe, the limits kept and every checksum right.
/// The archive is read exactly once.
pub fn inspect_archive(archive: &Path, app_id: &str) -> Result<DataStats, String> {
    let bytes = fs::read(archive).map_err(|error| format!("cannot read the archive: {error}"))?;
    inspect_bytes(&bytes, app_id)
}

fn inspect_bytes(bytes: &[u8], app_id: &str) -> Result<DataStats, String> {
    let parsed = ZipArchive::parse(bytes)?;
    let mut paths = HashSet::new();
    let mut data_files = 0u64;
    let mut total = 0u64;
    let mut manifest: Option<Manifest> = None;
    if parsed
        .entries()
        .filter(|entry| entry.name.eq_ignore_ascii_case(MANIFEST_NAME))
        .count()
        > 1
    {
        return Err(format!("duplicate archive entry {MANIFEST_NAME}"));
    }
    for entry in parsed.entries() {
        if entry.is_dir() {
            continue;
        }
        if entry.name == MANIFEST_NAME {
            let bytes = parsed.read(bytes, entry.name, MAX_FILE)?;
            let parsed_manifest = parse_manifest(&bytes)?;
            if parsed_manifest.id != app_id {
                return Err(format!(
                    "the archive belongs to app {}, not {app_id}",
                    parsed_manifest.id
                ));
            }
            manifest = Some(parsed_manifest);
            continue;
        }
        if entry.name.eq_ignore_ascii_case(MANIFEST_NAME) {
            return Err(format!(
                "archive entry {} conflicts with {MANIFEST_NAME}",
                entry.name
            ));
        }
        check_path(entry.name)?;
        if !paths.insert(entry.name.to_lowercase()) {
            return Err(format!("duplicate archive entry {}", entry.name));
        }
        data_files += 1;
        if data_files > MAX_FILES as u64 {
            return Err(format!("the archive holds more than {MAX_FILES} files"));
        }
        let uncompressed = u64::from(entry.uncompressed_size);
        if uncompressed > MAX_FILE {
            return Err(format!("{} exceeds the 4 GiB entry limit", entry.name));
        }
        // No compression-ratio rule: the preallocated files of an application (a journal of zeros)
        // compress a thousandfold. The limits above and the totals shown before the import bound it.
        total = within_total(total, uncompressed)?;
    }
    let manifest =
        manifest.ok_or_else(|| format!("the archive has no {MANIFEST_NAME} manifest"))?;
    if manifest.files.len() > MAX_FILES {
        return Err(format!("the archive holds more than {MAX_FILES} files"));
    }
    let mut listed = HashSet::new();
    let mut listed_total = 0u64;
    for file in &manifest.files {
        check_path(&file.path)?;
        if file.path.eq_ignore_ascii_case(MANIFEST_NAME) {
            return Err("the manifest lists itself".into());
        }
        let key = file.path.to_lowercase();
        if !listed.insert(key.clone()) {
            return Err(format!("duplicate archive entry {}", file.path));
        }
        if !paths.contains(&key) {
            return Err(format!(
                "the manifest lists {} which the archive lacks",
                file.path
            ));
        }
        listed_total += file.size;
    }
    if listed.len() != paths.len() {
        return Err("the archive holds files that the manifest does not list".into());
    }
    if listed_total > MAX_TOTAL {
        return Err("the archive expands above 64 GiB (archive bomb?)".into());
    }
    // Verify every checksum before anything touches the disk.
    let mut files = 0u64;
    let mut bytes_total = 0u64;
    for file in &manifest.files {
        let contents = parsed.read(bytes, &file.path, MAX_FILE)?;
        if contents.len() as u64 != file.size || sha256_hex(&contents) != file.sha256 {
            return Err(format!("archive integrity check failed: {}", file.path));
        }
        files += 1;
        bytes_total += contents.len() as u64;
    }
    Ok(DataStats {
        files,
        bytes: bytes_total,
        backup: None,
    })
}

/// Every reason a relative archive path must never reach the disk.
fn check_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("empty entry path".into());
    }
    if path.contains('\\') {
        return Err(format!("backslash in entry path {path}"));
    }
    if path.starts_with('/') {
        return Err(format!("absolute entry path {path}"));
    }
    if path.contains(':') {
        return Err(format!("colon in entry path {path}"));
    }
    if path.chars().any(|c| c.is_control() || c == '\0') {
        return Err(format!("control character in entry path {path}"));
    }
    if path
        .split('/')
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("servo"))
    {
        return Err(format!(
            "the web profile path is not allowed in an archive: {path}"
        ));
    }
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(format!("bad path component in {path}"));
        }
        if component.ends_with('.') || component.ends_with(' ') {
            return Err(format!("trailing dot or space in entry path {path}"));
        }
        let stem = component.split('.').next().unwrap_or(component);
        if matches!(
            stem.to_ascii_uppercase().as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        ) {
            return Err(format!("reserved name in entry path {path}"));
        }
    }
    Ok(())
}

/// Refuses to archive what an import would refuse: an invalid name, two names that differ only
/// in case, or the name the manifest itself needs.
/// The size of all the data so far with `add` more, unless it would pass what an import takes.
fn within_total(total: u64, add: u64) -> Result<u64, String> {
    total
        .checked_add(add)
        .filter(|sum| *sum <= MAX_TOTAL)
        .ok_or_else(|| "the archive expands above 64 GiB (archive bomb?)".into())
}

fn check_export_paths(files: &[(String, PathBuf)]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for (relative, _) in files {
        check_path(relative)?;
        if relative.eq_ignore_ascii_case(MANIFEST_NAME) {
            return Err(format!(
                "the data folder holds {relative}, which the archive manifest needs"
            ));
        }
        if !seen.insert(relative.to_lowercase()) {
            return Err(format!(
                "the data folder holds two names that differ only in case: {relative}"
            ));
        }
    }
    Ok(())
}

/// Archives the data directory of an application. The Servo profile, file locks, symlinks and
/// Unix sockets or pipes are left out; an empty directory archives as just the manifest.
/// The archive appears at `dest` only once it is complete.
pub fn export_app_data(data_dir: &Path, app_id: &str, dest: &Path) -> Result<DataStats, String> {
    if !data_dir.is_dir() {
        return Err(format!("no data directory for app {app_id}"));
    }
    let _lock = match try_exclusive(data_dir) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            return Err(format!(
                "app {app_id} appears to be running; close it before exporting data"
            ))
        }
        Err(error) => return Err(format!("cannot lock the data of {app_id}: {error}")),
    };
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let files = collect(data_dir)?;
    check_export_paths(&files)?;
    let stamp = now();
    let mut manifest_files = Vec::with_capacity(files.len());
    let mut stats = DataStats::default();
    let payload = |writer: &mut ZipWriter<Vec<u8>>| -> Result<(), String> {
        for (relative, full) in &files {
            let contents = fs::read(full)
                .map_err(|error| format!("cannot read {}: {error}", full.display()))?;
            manifest_files.push(ManifestFile {
                path: relative.clone(),
                size: contents.len() as u64,
                sha256: sha256_hex(&contents),
            });
            writer
                .add(relative, &contents)
                .map_err(|error| error.to_string())?;
            stats.files += 1;
            // An export an import would refuse must not succeed.
            stats.bytes = within_total(stats.bytes, contents.len() as u64)?;
        }
        let manifest = Manifest {
            format: FORMAT,
            id: app_id.to_owned(),
            created: rfc3339(stamp),
            files: manifest_files,
        };
        let bytes = manifest_bytes(&manifest)?;
        writer
            .add(MANIFEST_NAME, &bytes)
            .map_err(|error| error.to_string())
    };
    let mut writer = ZipWriter::new(Vec::new(), stamp);
    payload(&mut writer)?;
    let archive = writer.finish().map_err(|error| error.to_string())?;
    // Replace `dest` only once the complete archive is in hand: a temporary sibling, then rename.
    let temp = dest.with_file_name(format!(
        "{}.export-{}-{}",
        dest.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id(),
        now()
    ));
    if let Err(error) = fs::write(&temp, &archive) {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot write the archive: {error}"));
    }
    place_file(&temp, dest)?;
    Ok(stats)
}

fn place_file(temp: &Path, dest: &Path) -> Result<(), String> {
    // `fs::rename` replaces an existing file on every supported platform.
    if let Err(error) = fs::rename(temp, dest) {
        let _ = fs::remove_file(temp);
        return Err(format!("cannot place the archive: {error}"));
    }
    Ok(())
}

/// Whether the application holds its single-instance endpoint right now. Overridable in tests.
fn app_is_running(app_id: &str) -> bool {
    let home = dirs::home_dir().unwrap_or_else(std::env::temp_dir);
    let (_, _, cache) = crate::application::plan::application_base_dirs(&home);
    alef_modules::desktop::app::instance::is_running(app_id, &home, &cache.join(app_id))
}

fn hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn authority_of(identity: &Identity) -> Result<Option<Authority>, String> {
    let Some(signer) = identity.signer.as_deref() else {
        return Ok(None);
    };
    if let Some(fingerprint) = signer.strip_prefix("pkg-signed:") {
        return if hex64(fingerprint) {
            Ok(Some(Authority::SignedPackage {
                fingerprint: fingerprint.to_owned(),
            }))
        } else {
            Err(format!("invalid package signer of {}", identity.app_id))
        };
    }
    if let Some(digest) = signer.strip_prefix("pkg-unsigned:") {
        return if hex64(digest) {
            Ok(Some(Authority::UnsignedPackage {
                archive_digest: digest.to_owned(),
            }))
        } else {
            Err(format!("invalid package digest of {}", identity.app_id))
        };
    }
    Ok(None)
}

fn is_package_identity(identity: &Identity) -> bool {
    identity
        .signer
        .as_deref()
        .is_some_and(|s| s.starts_with("pkg-signed:") || s.starts_with("pkg-unsigned:"))
}

/// The data, config and cache folders of an application identity, exactly where the launch
/// pipeline keeps them: `<base>/alef-packages/<authority token>` for a package, `<base>/<id>`
/// for a directory application.
pub fn identity_dirs(identity: &Identity) -> Result<(PathBuf, PathBuf, PathBuf), String> {
    let home = dirs::home_dir().unwrap_or_else(std::env::temp_dir);
    let bases = crate::application::plan::application_base_dirs(&home);
    identity_dirs_with_bases(identity, bases)
}

/// [`identity_dirs`] with injected bases, so tests never touch the process environment.
fn identity_dirs_with_bases(
    identity: &Identity,
    bases: (PathBuf, PathBuf, PathBuf),
) -> Result<(PathBuf, PathBuf, PathBuf), String> {
    let id = identity.app_id.as_str();
    let Some(authority) = authority_of(identity)? else {
        return Ok((bases.0.join(id), bases.1.join(id), bases.2.join(id)));
    };
    let mut vars =
        crate::application::plan::package_path_vars(id).map_err(|error| error.message)?;
    alef_modules::namespace_paths(&mut vars, &bases.0, &bases.1, &bases.2, id, &authority);
    Ok((vars.app_data, vars.app_config, vars.app_cache))
}

/// The lock file next to the data folder (not inside it: the folder is renamed by an import).
pub fn lock_path(data_dir: &Path) -> PathBuf {
    let name = data_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    data_dir.with_file_name(format!("{name}.running.lock"))
}

fn open_lock(data_dir: &Path) -> io::Result<fs::File> {
    let path = lock_path(data_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::OpenOptions::new().create(true).write(true).open(path)
}

/// Taken by every running application for the life of its process (a shared lock, the operating
/// system drops it with the process): `apps import` takes the exclusive one, so it refuses while
/// any instance lives, whether or not the application asked for a single instance.
pub fn hold_running(data_dir: &Path) -> io::Result<fs::File> {
    let file = open_lock(data_dir)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

/// Takes the exclusive lock of the data folder, held while an import or export runs; `None`
/// means a live application holds the shared one.
fn try_exclusive(data_dir: &Path) -> io::Result<Option<fs::File>> {
    let file = open_lock(data_dir)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

/// How long a starting application waits for an import or export to release the data folder.
const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOCK_RETRY: Duration = Duration::from_millis(50);

/// Takes the shared lock of a starting application, waiting a little while an import or export
/// holds the exclusive one; starting unlocked would let the next import miss the instance.
pub async fn hold_running_wait(data_dir: &Path) -> io::Result<fs::File> {
    hold_running_for(data_dir, LOCK_WAIT, LOCK_RETRY).await
}

async fn hold_running_for(
    data_dir: &Path,
    wait: Duration,
    every: Duration,
) -> io::Result<fs::File> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        match hold_running(data_dir) {
            Ok(file) => return Ok(file),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(every).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Replaces the data directory of an application with the contents of an archive. The archive is
/// fully inspected and checksum-verified first; the extraction goes into a sibling staging
/// directory and the old data are kept at `<data_dir>.before-import`. The exclusive data lock is
/// held from the start to the last rename.
pub fn import_app_data(
    identity: &Identity,
    data_dir: &Path,
    archive: &Path,
) -> Result<DataStats, String> {
    import_with(data_dir, &identity.app_id, archive, || {
        !is_package_identity(identity) && app_is_running(&identity.app_id)
    })
}

fn import_with(
    data_dir: &Path,
    app_id: &str,
    archive: &Path,
    is_running: impl Fn() -> bool,
) -> Result<DataStats, String> {
    let running = || format!("app {app_id} appears to be running; close it before importing data");
    let _lock = match try_exclusive(data_dir) {
        Ok(Some(lock)) => lock,
        Ok(None) => return Err(running()),
        Err(error) => return Err(format!("cannot lock the data of {app_id}: {error}")),
    };
    if is_running() {
        return Err(running());
    }
    let bytes = fs::read(archive).map_err(|error| format!("cannot read the archive: {error}"))?;
    let stats = inspect_bytes(&bytes, app_id)?;
    let staging = data_dir.with_file_name(format!(
        "{}.import-{}-{}",
        data_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|t| t.subsec_nanos() | (t.as_secs() << 32) as u32)
            .unwrap_or_default()
    ));
    let _ = remove_path(&staging);
    fs::create_dir(&staging).map_err(|error| format!("cannot stage the import: {error}"))?;
    let placed = extract(&bytes, &staging);
    if let Err(error) = placed {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    // The staging directory is complete: swap it in, keeping one backup of the old data.
    let backup = data_dir.with_file_name(format!(
        "{}.before-import",
        data_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    if data_dir.exists() {
        remove_path(&backup)?;
        fs::rename(data_dir, &backup)
            .map_err(|error| format!("cannot keep the old data aside: {error}"))?;
        // The web profile of the application is not archived: it stays with the application.
        let carried = backup.join("servo").is_dir()
            && fs::rename(backup.join("servo"), staging.join("servo")).is_ok();
        if let Err(error) = swap_in(&staging, data_dir, &backup) {
            if carried {
                let _ = fs::rename(staging.join("servo"), data_dir.join("servo"));
            }
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
        return Ok(DataStats {
            files: stats.files,
            bytes: stats.bytes,
            backup: Some(backup),
        });
    }
    match fs::rename(&staging, data_dir) {
        Ok(()) => Ok(DataStats {
            files: stats.files,
            bytes: stats.bytes,
            backup: None,
        }),
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            Err(format!("cannot place the data: {error}"))
        }
    }
}

/// Renames the staging directory into place; on failure the backup goes back.
fn swap_in(staging: &Path, data_dir: &Path, backup: &Path) -> Result<(), String> {
    match fs::rename(staging, data_dir) {
        Ok(()) => Ok(()),
        Err(error) => {
            let original = format!("cannot place the data: {error}");
            match fs::rename(backup, data_dir) {
                Ok(()) => Err(format!("{original}; the old data were restored")),
                Err(rollback) => Err(format!(
                    "{original}; and the rollback failed ({rollback}): the old data are at {}",
                    backup.display()
                )),
            }
        }
    }
}

/// Extracts the archive into `staging`; nothing outside it is ever touched.
fn extract(bytes: &[u8], staging: &Path) -> Result<(), String> {
    let parsed = ZipArchive::parse(bytes)?;
    let mut made: HashSet<String> = HashSet::new();
    let manifest: Option<Manifest> = parsed
        .entries()
        .find(|entry| entry.name == MANIFEST_NAME)
        .map(|entry| parsed.read(bytes, entry.name, MAX_FILE))
        .transpose()?
        .map(|bytes| parse_manifest(&bytes))
        .transpose()?;
    let manifest =
        manifest.ok_or_else(|| format!("the archive has no {MANIFEST_NAME} manifest"))?;
    // Directories first, so empty folders survive the trip.
    for dir in dirs_of(&manifest) {
        let target = staging.join(&dir);
        if !target.starts_with(staging) {
            return Err(format!("entry escapes the staging directory: {dir}"));
        }
        fs::create_dir_all(&target).map_err(|error| format!("cannot extract {dir}: {error}"))?;
        made.insert(dir);
    }
    for file in &manifest.files {
        let parent = parent_of(&file.path);
        if !parent.is_empty() && !made.contains(&parent) {
            return Err(format!(
                "entry escapes the staging directory: {}",
                file.path
            ));
        }
        let target = staging.join(&file.path);
        if !target.starts_with(staging) {
            return Err(format!(
                "entry escapes the staging directory: {}",
                file.path
            ));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot extract {}: {error}", file.path))?;
        }
        let contents = parsed
            .read(bytes, &file.path, MAX_FILE)
            .map_err(|error| format!("cannot extract {}: {error}", file.path))?;
        fs::write(&target, &contents)
            .map_err(|error| format!("cannot extract {}: {error}", file.path))?;
    }
    Ok(())
}

/// The directories the archived files live in, deepest-parent order not needed: `create_dir_all`
/// handles nesting.
fn dirs_of(manifest: &Manifest) -> Vec<String> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    for file in &manifest.files {
        let mut parent = parent_of(&file.path);
        while !parent.is_empty() {
            if seen.insert(parent.clone()) {
                dirs.push(parent.clone());
            }
            parent = parent_of(&parent);
        }
    }
    dirs
}

fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        Some(at) => path[..at].to_owned(),
        None => String::new(),
    }
}

fn remove_path(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path)
            .map_err(|error| format!("cannot remove {}: {error}", path.display())),
        Ok(_) => fs::remove_file(path)
            .map_err(|error| format!("cannot remove {}: {error}", path.display())),
        Err(_) => Ok(()),
    }
}

#[cfg(test)]
#[path = "data_tests.rs"]
mod data_tests;
