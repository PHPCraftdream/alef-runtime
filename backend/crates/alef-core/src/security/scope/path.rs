// SPDX-License-Identifier: MIT OR Apache-2.0
//! Filesystem scopes: canonicalization (`..` applied, symlinks resolved) and glob patterns.
use super::{clean, invalid};
use crate::AlefError;
use std::{
    ffi::OsString,
    io::ErrorKind,
    path::{Component, Path, PathBuf, Prefix},
};

/// Whether path comparison ignores ASCII case (Windows and macOS file systems).
pub(crate) const CASE_INSENSITIVE: bool = cfg!(any(windows, target_os = "macos"));

/// Compares two path components under the platform's case rules.
pub(crate) fn same(a: &str, b: &str) -> bool {
    if CASE_INSENSITIVE {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Names Windows resolves to something other than the plain file they spell (aliases, streams, devices).
pub(crate) fn windows_unsafe(name: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    if name.ends_with(['.', ' ']) || name.contains([':', '<', '>', '"', '|', '?', '*']) {
        return true;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            let mut chars = n.chars();
            matches!(
                (chars.next(), chars.next()),
                (Some(c), None)
                    if c.is_ascii_digit()
                        || matches!(c, '\u{00b9}' | '\u{00b2}' | '\u{00b3}')
            )
        })
    };
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT")
}

/// Resolves an absolute path to its physical form: `.`/`..` are applied and every existing
/// component is canonicalized one at a time, so a symlink reached after a `..` is followed too.
/// A missing suffix is kept lexically. Anything ambiguous (relative, NUL, unreadable component,
/// dangling symlink, Windows alias/device names) yields `None`.
pub(crate) fn canonical(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || !clean(&path.as_os_str().to_string_lossy()) {
        return None;
    }
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                // `canonicalize` answers in the verbatim spelling of a drive or a share; the
                // other verbatim and device prefixes name no volume and are refused.
                if !matches!(
                    prefix.kind(),
                    Prefix::Disk(_)
                        | Prefix::UNC(_, _)
                        | Prefix::VerbatimDisk(_)
                        | Prefix::VerbatimUNC(_, _)
                ) {
                    return None;
                }
                resolved.push(component.as_os_str());
            }
            Component::RootDir => resolved.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                if windows_unsafe(&name.to_string_lossy()) {
                    return None;
                }
                let next = resolved.join(name);
                match std::fs::symlink_metadata(&next) {
                    Ok(_) => resolved = std::fs::canonicalize(&next).ok()?,
                    Err(error) if error.kind() == ErrorKind::NotFound => resolved = next,
                    Err(_) => return None,
                }
            }
        }
    }
    let safe = resolved.components().all(|component| match component {
        Component::Normal(name) => !windows_unsafe(&name.to_string_lossy()),
        _ => true,
    });
    safe.then(|| strip_verbatim(resolved))
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

/// Resolves the entry a path names without following it when it is a link: the directory it lies
/// in is resolved like [`canonical`] does, the name is kept. For what acts on a link itself (remove,
/// rename, `lstat`). A path that ends in `..` or has no parent names no entry.
pub(crate) fn canonical_entry(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?;
    if windows_unsafe(&name.to_string_lossy()) {
        return None;
    }
    let parent = canonical(path.parent()?)?;
    let name = long_name(&parent.join(name)).unwrap_or_else(|| name.to_os_string());
    if windows_unsafe(&name.to_string_lossy()) {
        return None;
    }
    Some(parent.join(name))
}

/// The long name of an existing entry on Windows, read from its folder without following it;
/// `None` elsewhere, for a missing entry or when the name cannot be read.
#[cfg(windows)]
fn long_name(path: &Path) -> Option<OsString> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW},
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut data = std::mem::MaybeUninit::<WIN32_FIND_DATAW>::zeroed();
    // SAFETY: `wide` is NUL-terminated and `data` is writable for one structure.
    let found = unsafe { FindFirstFileW(wide.as_ptr(), data.as_mut_ptr()) };
    if found == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: the handle was opened by FindFirstFileW and is closed once here.
    unsafe { FindClose(found) };
    // SAFETY: FindFirstFileW succeeded and wrote the structure.
    let data = unsafe { data.assume_init() };
    let len = data.cFileName.iter().position(|&c| c == 0)?;
    Some(OsString::from_wide(&data.cFileName[..len]))
}

#[cfg(not(windows))]
fn long_name(_path: &Path) -> Option<OsString> {
    None
}

/// The Windows network share a path names (`\\server\share`), or `None` for a local path.
pub(crate) fn network_share(path: &Path) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    let (server, share) = match prefix.kind() {
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => (server, share),
        _ => return None,
    };
    Some(format!(
        r"\\{}\{}",
        server.to_string_lossy(),
        share.to_string_lossy()
    ))
}

/// Path split into comparable string components (prefix and root included).
pub(crate) fn parts(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|component| match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                Some(component.as_os_str().to_string_lossy().into_owned())
            }
            _ => None,
        })
        .collect()
}

/// A filesystem scope: a canonical literal base plus optional glob components (`*`, `**`).
#[derive(Debug, Clone)]
pub(crate) struct PathPattern {
    base: Vec<String>,
    rest: Vec<String>,
    /// The base as written, for a pattern that names no variable: resolving it must not widen it.
    literal: Option<Vec<String>>,
}

/// Whether `base` is the root of a local disk or lies at or above `home`.
fn reaches_root_or_home(base: &[String], home: Option<&[String]>) -> bool {
    if base.is_empty() {
        return false;
    }
    let disk_root = root_at(base).is_some_and(|root| {
        base.len() == root + 1
            && (root == 0
                || (root == 1
                    && base[0].len() == 2
                    && base[0].ends_with(':')
                    && base[0].as_bytes()[0].is_ascii_alphabetic()))
    });
    let above_home = home.is_some_and(|home| {
        base.len() <= home.len() && base.iter().zip(home).all(|(a, b)| same(a, b))
    });
    disk_root || above_home
}

impl PathPattern {
    /// `$DISKS/**`: every absolute canonical path. The only pattern with an empty base.
    pub(crate) fn all_disks() -> Self {
        Self {
            base: Vec::new(),
            rest: vec!["**".to_owned()],
            literal: None,
        }
    }

    /// For `$DISKS`: the Windows drive or share `candidate` lies on, lower case; `None` elsewhere.
    pub(crate) fn volume(&self, candidate: &[String]) -> Option<String> {
        (self.base.is_empty() && root_at(candidate)? > 0).then(|| candidate[0].to_lowercase())
    }

    /// Whether a path on the Windows share `share` (`\\server\share`) can fall in this scope:
    /// `$DISKS/**` reaches every share, any other scope only the share its base lies on.
    pub(crate) fn reaches_network(&self, share: &str) -> bool {
        self.base.is_empty() || self.base.first().is_some_and(|first| same(first, share))
    }

    /// Whether resolving the base led to a disk root or to `home` or above it (canonical
    /// components) although the text, a path with no variable, names no such place.
    pub(crate) fn widened_to_root_or_home(
        &self,
        home: Option<&[String]>,
        written_home: &[String],
    ) -> bool {
        self.literal.as_deref().is_some_and(|literal| {
            reaches_root_or_home(&self.base, home)
                && !reaches_root_or_home(literal, Some(written_home))
        })
    }

    /// Parses `pattern`; with `root` (an expanded `$VAR`) the pattern is relative to it and the
    /// root is taken literally, so glob characters in a variable's value never widen the scope.
    pub(crate) fn parse(root: Option<&Path>, pattern: &str) -> Result<Self, AlefError> {
        if !pattern.is_empty() && !clean(pattern) {
            return Err(invalid("path scope contains control characters"));
        }
        let mut base = root.map(Path::to_path_buf).unwrap_or_default();
        let mut rest: Vec<String> = Vec::new();
        for component in Path::new(pattern).components() {
            match component {
                Component::Prefix(prefix) if root.is_none() && rest.is_empty() => {
                    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::UNC(_, _)) {
                        return Err(invalid(
                            "path scope must not use a verbatim or device prefix",
                        ));
                    }
                    base.push(component.as_os_str());
                }
                Component::RootDir if root.is_none() && rest.is_empty() => {
                    base.push(component.as_os_str());
                }
                Component::Prefix(_) | Component::RootDir => {
                    return Err(invalid("path scope must not embed a root after a variable"));
                }
                Component::CurDir => {}
                // The consent window shows the pattern as written: `$DOCUMENTS/../**` would read
                // as a folder of documents while it is the home folder.
                Component::ParentDir => return Err(invalid("`..` in a scope")),
                Component::Normal(name) => {
                    let name = name.to_string_lossy();
                    if name.contains("**") && name != "**" {
                        return Err(invalid("`**` must be a whole path component"));
                    }
                    if rest.is_empty() && !name.contains('*') {
                        base.push(name.as_ref());
                    } else if !(name == "**" && rest.last().is_some_and(|last| last == "**")) {
                        rest.push(name.into_owned());
                    }
                }
            }
        }
        let literal = root.is_none().then(|| parts(&base));
        let canonical = canonical(&base)
            .ok_or_else(|| invalid("path scope must be an absolute, resolvable path"))?;
        Ok(Self {
            base: parts(&canonical),
            rest,
            literal,
        })
    }

    /// The canonical components of the literal base of the pattern.
    pub(crate) fn base(&self) -> &[String] {
        &self.base
    }

    /// The components of a path this scope matches that come after its literal base: where the
    /// path lies inside the scope. Always relative: for `$DISKS` the drive is left to
    /// [`Self::volume`], as a `C:` joined to a folder would replace the folder.
    pub(crate) fn inside(&self, candidate: &[String]) -> std::path::PathBuf {
        let skip = if self.base.is_empty() {
            root_at(candidate).map_or(0, |root| root + 1)
        } else {
            self.base.len().min(candidate.len())
        };
        candidate[skip..].iter().collect()
    }

    /// Tests already canonical components.
    pub(crate) fn matches_canonical(&self, candidate: &[String]) -> bool {
        candidate.len() >= self.base.len()
            && self.base.iter().zip(candidate).all(|(a, b)| same(a, b))
            && match_rest(&self.rest, &candidate[self.base.len()..])
    }
}

/// Where the root separator of absolute components stands: first on Unix, after the prefix on Windows.
fn root_at(components: &[String]) -> Option<usize> {
    components
        .iter()
        .take(2)
        .position(|part| part == "/" || part == "\\")
}

fn match_rest(pattern: &[String], candidate: &[String]) -> bool {
    match pattern.split_first() {
        None => candidate.is_empty(),
        Some((head, tail)) if head == "**" => {
            match_rest(tail, candidate)
                || candidate
                    .split_first()
                    .is_some_and(|(_, more)| match_rest(pattern, more))
        }
        Some((head, tail)) => candidate
            .split_first()
            .is_some_and(|(name, more)| glob(head, name) && match_rest(tail, more)),
    }
}

/// Matches one component against a pattern whose only wildcard is `*` (any run, possibly empty).
fn glob(pattern: &str, name: &str) -> bool {
    let eq = |a: char, b: char| {
        if CASE_INSENSITIVE {
            a.eq_ignore_ascii_case(&b)
        } else {
            a == b
        }
    };
    let (p, n): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut pi, mut ni, mut star, mut mark) = (0, 0, None, 0);
    while ni < n.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if pi < p.len() && eq(p[pi], n[ni]) {
            pi += 1;
            ni += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|part| (*part).to_owned()).collect()
    }

    #[test]
    fn all_disks_keeps_drives_apart_and_the_place_inside_relative() {
        let disks = PathPattern::all_disks();
        let stand_in = Path::new("stand-in");
        for (path, volume) in [
            (words(&["C:", "\\", "dir", "a"]), Some("c:")),
            (words(&["d:", "\\", "dir", "a"]), Some("d:")),
            (
                words(&[r"\\Server\Share", "\\", "dir", "a"]),
                Some(r"\\server\share"),
            ),
            (words(&["/", "dir", "a"]), None),
        ] {
            assert!(disks.matches_canonical(&path), "{path:?}");
            assert_eq!(disks.volume(&path).as_deref(), volume, "{path:?}");
            let inside = disks.inside(&path);
            assert_eq!(inside, Path::new("dir").join("a"), "{path:?}");
            assert!(inside.is_relative());
            assert!(stand_in.join(&inside).starts_with(stand_in));
        }
        assert_eq!(disks.inside(&words(&["C:", "\\"])), PathBuf::new());
    }

    #[cfg(windows)]
    #[test]
    fn device_names_include_superscript_digits_and_console_aliases() {
        for name in [
            "CON",
            "prn",
            "Aux.log",
            "nul",
            "NUL.txt",
            "COM1",
            "com9.log",
            "LPT1",
            "COM\u{00b9}",
            "COM\u{00b2}",
            "COM\u{00b3}",
            "lpt\u{00b9}",
            "LPT\u{00b3}.txt",
            "CONIN$",
            "conout$",
            "CONIN$.log",
            "NUL .txt",
            "AUX .log",
        ] {
            assert!(windows_unsafe(name), "{name}");
        }
        for name in ["console", "null", "com", "lpt", "com1x", "notes.txt"] {
            assert!(!windows_unsafe(name), "{name}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_network_share_is_recognised_and_only_its_own_scope_or_every_disk_covers_it() {
        assert_eq!(
            network_share(Path::new(r"\\server\share\x\y")),
            Some(r"\\server\share".to_owned())
        );
        assert_eq!(
            network_share(Path::new(r"\\?\UNC\server\share\x")),
            Some(r"\\server\share".to_owned())
        );
        for local in [r"C:\x", r"\\?\C:\x", r"\\.\pipe\x", r"\x", "relative"] {
            assert_eq!(network_share(Path::new(local)), None, "{local}");
        }
        assert!(PathPattern::all_disks().reaches_network(r"\\server\share"));
        let share_scope = PathPattern {
            base: words(&[r"\\server\share", r"\", "docs"]),
            rest: words(&["**"]),
            literal: None,
        };
        assert!(share_scope.reaches_network(r"\\SERVER\Share"));
        assert!(!share_scope.reaches_network(r"\\server\other"));
        let local_scope = PathPattern {
            base: words(&["C:", r"\", "docs"]),
            rest: words(&["**"]),
            literal: None,
        };
        assert!(!local_scope.reaches_network(r"\\server\share"));
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_prefixes_without_a_volume_and_scopes_using_them_are_refused() {
        for path in [r"\\?\foo\bar.txt", r"\\?\pipe\name", r"\\.\pipe\name"] {
            assert_eq!(canonical(Path::new(path)), None, "{path}");
        }
        // The spelling `canonicalize` answers in names the same drive.
        assert_eq!(
            canonical(Path::new(r"\\?\C:\")),
            canonical(Path::new(r"C:\"))
        );
        assert!(
            canonical(Path::new(r"C:\")).is_some(),
            "a real drive stays usable"
        );
        for scope in [
            r"\\?\C:\**",
            r"\\?\foo\bar\**",
            r"\\?\UNC\server\share\**",
            r"\\.\pipe\**",
        ] {
            assert!(PathPattern::parse(None, scope).is_err(), "{scope}");
        }
        assert!(PathPattern::parse(None, r"C:\**").is_ok());
    }

    #[test]
    fn a_base_at_a_disk_root_or_above_home_is_told_apart() {
        let reaches =
            |base: &[&str], home: &[String]| reaches_root_or_home(&words(base), Some(home));
        let home = words(&["/", "home", "user"]);
        assert!(reaches(&["/"], &home));
        assert!(reaches(&["/", "home"], &home));
        assert!(reaches(&["/", "home", "user"], &home));
        assert!(!reaches(&["/", "home", "user", "notes"], &home));
        assert!(!reaches(&["/", "var", "log"], &home));
        let windows_home = words(&["C:", r"\", "Users", "Example"]);
        assert!(reaches(&["C:", r"\",], &windows_home));
        assert!(reaches(&["C:", r"\", "Users"], &windows_home));
        assert!(!reaches(
            &["C:", r"\", "Users", "Example", "docs"],
            &windows_home
        ));
        assert!(!reaches(&["C:", r"\", "Windows"], &windows_home));
        assert!(!reaches(&[r"\\server\share", r"\",], &home));
        assert!(!reaches(&[], &home));
    }
}
