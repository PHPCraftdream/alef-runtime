// SPDX-License-Identifier: MIT OR Apache-2.0
//! The trust of a package signer, pinned per exact application id: a fail-closed store of
//! immutable records the launcher alone writes.
use std::{
    fmt,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{consent::ask::AppSummary, consent::runtime_home};
use alef_core::security::permissions::store;

/// A single record file is bounded so a hostile folder cannot balloon the parse step.
pub const RECORD_LIMIT: u64 = 4 * 1024;
/// The only record format the launcher reads or writes today.
pub const RECORD_VERSION: u32 = 1;

/// `FILE_ATTRIBUTE_REPARSE_POINT`: any link-like Windows object is refused.
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
/// `ERROR_ALREADY_EXISTS`: `MoveFileExW` without a replace flag loses to an existing record.
const ERROR_ALREADY_EXISTS: i32 = 183;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The folder holding every pin record under the launcher's runtime home.
pub fn trust_folder() -> PathBuf {
    runtime_home().join("trust")
}

/// The record path for one exact id: the file name is the SHA-256 of the id bytes,
/// so the id itself never becomes a path component.
pub fn pin_path(folder: &Path, app_id: &str) -> PathBuf {
    folder.join(format!("{:x}.ktav", Sha256::digest(app_id.as_bytes())))
}

/// One immutable pin: the key accepted for one exact application id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    pub version: u32,
    pub app_id: String,
    #[serde(rename = "public_key")]
    pub public_key: String,
    pub fingerprint: String,
}

/// Exactly 64 ascii lowercase hex characters.
fn hex64(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The SHA-256 hex digest of the raw key bytes, `None` unless the key is hex64.
fn fingerprint_of(public_key: &str) -> Option<String> {
    if !hex64(public_key) {
        return None;
    }
    let bytes = (0..32)
        .map(|i| u8::from_str_radix(&public_key[i * 2..i * 2 + 2], 16).expect("hex64 checked"))
        .collect::<Vec<u8>>();
    Some(format!("{:x}", Sha256::digest(&bytes)))
}

/// Loads the pin for one exact id, fail-closed: anything but a well-formed, self-consistent
/// plain file is an error, and only a missing record means "unpinned".
pub fn load(folder: &Path, app_id: &str) -> io::Result<Option<Pin>> {
    let path = pin_path(folder, app_id);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the trust record is a link",
        ));
    }
    #[cfg(windows)]
    use std::os::windows::fs::MetadataExt as _;
    #[cfg(windows)]
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the trust record is a link",
        ));
    }
    if metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the trust record is not a file",
        ));
    }
    if metadata.len() > RECORD_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the trust record exceeds {} bytes", RECORD_LIMIT),
        ));
    }
    let bytes = std::fs::read(&path)?;
    let pin: Pin = store::from_bytes(&bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the trust record is damaged: {error}"),
        )
    })?;
    if pin.version != RECORD_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the trust record version is not supported",
        ));
    }
    if pin.app_id != app_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the trust record belongs to another application",
        ));
    }
    if !hex64(&pin.public_key) || !hex64(&pin.fingerprint) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the trust record key or fingerprint is not 64 lowercase hex",
        ));
    }
    if fingerprint_of(&pin.public_key) != Some(pin.fingerprint.clone()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the trust record fingerprint does not match its key",
        ));
    }
    Ok(Some(pin))
}

/// Publishes the pin for one exact id, never overwriting an existing record.
pub fn pin(folder: &Path, app_id: &str, public_key: &str) -> io::Result<Pin> {
    if !hex64(public_key) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the public key is not 64 lowercase hex",
        ));
    }
    let fingerprint = fingerprint_of(public_key).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the public key is not 64 lowercase hex",
        )
    })?;
    let record = Pin {
        version: RECORD_VERSION,
        app_id: app_id.to_owned(),
        public_key: public_key.to_owned(),
        fingerprint,
    };
    let bytes = store::to_bytes(&record).map_err(io::Error::other)?;
    std::fs::create_dir_all(folder)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))?;
    }
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = folder.join(format!(
        ".{}.{}.{}.tmp",
        &record.fingerprint[..8],
        std::process::id(),
        unique
    ));
    {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    let final_path = pin_path(folder, app_id);
    #[cfg(unix)]
    match std::fs::hard_link(&temp, &final_path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&temp);
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&temp);
            return resolve_race(folder, &record);
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            return Err(error);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let temp_wide = wide(&temp);
        let final_wide = wide(&final_path);
        if unsafe {
            windows_sys::Win32::Storage::FileSystem::MoveFileExW(
                temp_wide.as_ptr(),
                final_wide.as_ptr(),
                0,
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            let _ = std::fs::remove_file(&temp);
            if error.raw_os_error() == Some(ERROR_ALREADY_EXISTS) {
                return resolve_race(folder, &record);
            }
            return Err(error);
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = std::fs::remove_file(&temp);
        return Err(io::Error::other(
            "trust publication is not supported on this platform",
        ));
    }
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(folder) {
        let _ = dir.sync_all();
    }
    Ok(record)
}

/// Wide (UTF-16, NUL-terminated) path for the Windows API.
#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Another launcher won the publication race: reload and compare, never overwrite.
fn resolve_race(folder: &Path, written: &Pin) -> io::Result<Pin> {
    match load(folder, &written.app_id)? {
        Some(existing) if existing == *written => Ok(existing),
        Some(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} is already pinned to another key", written.app_id),
        )),
        None => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the trust record disappeared while publishing",
        )),
    }
}

/// What the launcher knows about the package it asks trust for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustQuestion {
    Signed {
        fingerprint: String,
        size_bytes: u64,
    },
    Unsigned {
        archive_digest: String,
        size_bytes: u64,
    },
}

/// The trust inputs the command line will fill (the wiring is the next task).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustInputs {
    /// `--trust-key`: accepted only when it equals the verified signer.
    pub trust_key: Option<String>,
    /// `--allow-unsigned`.
    pub allow_unsigned: bool,
    /// The exact size of the package in bytes, shown once at first launch.
    pub package_size: u64,
}

/// What trust was established: a pinned fingerprint, or an unsigned allowance without a pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustOutcome {
    Pinned(String),
    UnsignedAllowed,
}

/// Why trust was not established.
#[derive(Debug)]
pub enum TrustFailure {
    /// Exit 2: the inputs themselves are unusable.
    BadTrustKey(String),
    /// Exit 3: refused, changed, required, cancelled or nobody to ask.
    Refused(String),
    /// Exit 1: the store failed.
    Store(io::Error),
}

impl TrustFailure {
    pub fn exit(&self) -> u8 {
        match self {
            Self::BadTrustKey(_) => 2,
            Self::Refused(_) => 3,
            Self::Store(_) => 1,
        }
    }
}

impl fmt::Display for TrustFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadTrustKey(message) => write!(f, "INVALID_ARGUMENT: {message}"),
            Self::Refused(message) => f.write_str(message),
            Self::Store(error) => write!(f, "{error}"),
        }
    }
}

/// The decision of trust, fail-closed: an already pinned key must match, a key given on the
/// command line must be the verified signer, an unsigned package needs the flag or a conspicuous
/// acceptance, and only a signed acceptance writes a pin.
pub fn decide(
    folder: &Path,
    app_id: &str,
    signer: Option<(&str, &str)>,
    archive_digest: &str,
    inputs: &TrustInputs,
    ask: &mut dyn FnMut(&TrustQuestion) -> Result<bool, String>,
) -> Result<TrustOutcome, TrustFailure> {
    if let Some(key) = &inputs.trust_key {
        if !hex64(key) {
            return Err(TrustFailure::BadTrustKey(
                "--trust-key must be the fingerprint of the signer of this package: \
                 it must be 64 lowercase hex"
                    .to_owned(),
            ));
        }
        match signer {
            Some((_, fingerprint)) if key == fingerprint => {}
            Some(_) => {
                return Err(TrustFailure::BadTrustKey(
                    "--trust-key must be the fingerprint of the signer of this package: \
                     it does not match the signer of this package"
                        .to_owned(),
                ));
            }
            None => {
                return Err(TrustFailure::BadTrustKey(
                    "--trust-key must be the fingerprint of the signer of this package: \
                     this package is not signed"
                        .to_owned(),
                ));
            }
        }
    }
    match signer {
        Some((public_key, fingerprint)) => {
            let existing = load(folder, app_id).map_err(TrustFailure::Store)?;
            let first = existing.is_none();
            let mut asked = false;
            match existing {
                Some(existing) if existing.public_key == public_key => {
                    Ok(TrustOutcome::Pinned(existing.fingerprint))
                }
                Some(existing) => Err(TrustFailure::Refused(format!(
                    "SIGNER_CHANGED: {app_id} is pinned to {old}; this package uses {new}",
                    old = existing.fingerprint,
                    new = fingerprint
                ))),
                None => {
                    let accept = match &inputs.trust_key {
                        Some(_) => true,
                        None => {
                            asked = true;
                            ask(&TrustQuestion::Signed {
                                fingerprint: fingerprint.to_owned(),
                                size_bytes: inputs.package_size,
                            })
                            .map_err(TrustFailure::Refused)?
                        }
                    };
                    if !accept {
                        return Err(TrustFailure::Refused(format!(
                            "TRUST_REFUSED: {app_id} was not accepted for this launch"
                        )));
                    }
                    pin(folder, app_id, public_key).map_err(TrustFailure::Store)?;
                    if let Some(line) = first_launch_line(asked, first, inputs.package_size) {
                        eprintln!("{line}");
                    }
                    Ok(TrustOutcome::Pinned(fingerprint.to_owned()))
                }
            }
        }
        None => {
            let pinned = load(folder, app_id).map_err(TrustFailure::Store)?;
            if pinned.is_some() {
                return Err(TrustFailure::Refused(format!(
                    "SIGNATURE_REQUIRED: {app_id} was previously accepted with a signing key"
                )));
            }
            let mut asked = false;
            let accept = inputs.allow_unsigned || {
                asked = true;
                ask(&TrustQuestion::Unsigned {
                    archive_digest: archive_digest.to_owned(),
                    size_bytes: inputs.package_size,
                })
                .map_err(TrustFailure::Refused)?
            };
            if !accept {
                return Err(TrustFailure::Refused(format!(
                    "TRUST_REFUSED: {app_id} was not accepted for this launch"
                )));
            }
            if let Some(line) = first_launch_line(asked, true, inputs.package_size) {
                eprintln!("{line}");
            }
            Ok(TrustOutcome::UnsignedAllowed)
        }
    }
}

/// The one-time size line for a launch that needs no ask: `None` when nothing is new.
fn first_launch_line(asked: bool, first: bool, size_bytes: u64) -> Option<String> {
    if asked || !first {
        return None;
    }
    Some(format!(
        "alef: Package size: {} ({} bytes)",
        crate::application::source::format_size(size_bytes),
        size_bytes
    ))
}

#[cfg(feature = "e2e")]
pub use crate::application::window::TRUST_VARIABLE;
/// Who answers the trust question lives in [`crate::application::window`]; it is re-exported
/// here so callers keep using `crate::application::trust::TrustAsker`.
pub use crate::application::window::{asker_from_environment, TrustAsker};

/// [`decide`] with the asker of the environment: the scripted answer or the trust window.
pub fn decide_with_asker(
    folder: &Path,
    app_id: &str,
    app: &AppSummary,
    signer: Option<(&str, &str)>,
    archive_digest: &str,
    inputs: &TrustInputs,
    asker: &TrustAsker,
) -> Result<TrustOutcome, TrustFailure> {
    decide(
        folder,
        app_id,
        signer,
        archive_digest,
        inputs,
        &mut |question| asker.ask(app, question),
    )
}

#[cfg(test)]
mod tests;
