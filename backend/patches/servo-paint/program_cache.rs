/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Alef patch: linked shader programs are kept in a file between runs. The first frame needs about
//! ten of them; building one takes the driver some 6 ms (50 ms when its own cache is cold), loading
//! a saved one takes half a millisecond.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};
use std::{fs, io, process, thread};

use gleam::gl::{Gl, RENDERER, VERSION};
use log::warn;
use webrender::{ProgramBinary, ProgramCache, ProgramCacheObserver, ProgramSourceDigest};

/// A larger file is not ours: all shaders of WebRender together take a few megabytes.
const MAX_FILE: u64 = 64 * 1024 * 1024;
const CHECKSUM: usize = size_of::<u64>();
/// Cache files untouched for this long are leftovers of other runs and are removed.
const STALE_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

static FOLDER: OnceLock<PathBuf> = OnceLock::new();
/// Writers go one by one; holds the newest generation written.
static WRITTEN: Mutex<u64> = Mutex::new(0);
/// Newest generation handed out; shared by every cache of the process.
static GENERATION: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// One cache for all painters of a thread, with the driver it belongs to.
    static OPEN: RefCell<Option<(String, Rc<ProgramCache>)>> = const { RefCell::new(None) };
}

/// Keeps linked programs in `folder`; without this call they live as long as their painter. They are
/// handed to the video driver, so the folder must be where no web content can write.
pub fn keep_programs_in(folder: PathBuf) {
    let _ = FOLDER.set(folder);
}

/// The programs saved for the driver of `gl`, to start a renderer with.
pub(crate) fn open(gl: &dyn Gl) -> Option<Rc<ProgramCache>> {
    let folder = FOLDER.get()?;
    // Another driver, or another version of it, does not take these programs: it has its own file.
    let driver = format!(
        "{}|{}|{}",
        env!("CARGO_PKG_VERSION"),
        gl.get_string(RENDERER),
        gl.get_string(VERSION)
    );
    OPEN.with_borrow_mut(|open| {
        if let Some((_, cache)) = open.as_ref().filter(|(known, _)| *known == driver) {
            return Some(cache.clone());
        }
        let name = u64::from_le_bytes(checksum(driver.as_bytes()));
        let file = folder.join(format!("{name:016x}.bin"));
        let programs: Vec<_> = read(&file, &driver)
            .unwrap_or_else(|error| {
                if error.kind() != io::ErrorKind::NotFound {
                    warn!("The saved shaders are not used: {error}");
                }
                Vec::new()
            })
            .into_iter()
            .map(Arc::new)
            .collect();
        let cache = ProgramCache::new(Some(Box::new(Saved {
            file,
            driver: driver.clone(),
            programs: RefCell::new(programs.clone()),
        })));
        for program in programs {
            cache.load_program_binary(program);
        }
        *open = Some((driver, cache.clone()));
        Some(cache)
    })
}

struct Saved {
    file: PathBuf,
    driver: String,
    programs: RefCell<Vec<Arc<ProgramBinary>>>,
}

impl Saved {
    /// Writes the programs in the background; a newer generation wins over an older one.
    fn persist(&self, programs: Vec<Arc<ProgramBinary>>, excluded: Option<Arc<ProgramBinary>>) {
        let generation = GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
        let (file, driver) = (self.file.clone(), self.driver.clone());
        // The frame does not wait for the disk; what is not written is built again next time.
        let _ = thread::Builder::new()
            .name("ShaderCache".into())
            .spawn(move || {
                let mut written = WRITTEN.lock().unwrap_or_else(|error| error.into_inner());
                if generation < *written {
                    return;
                }
                match merge_and_write(&file, &driver, &programs, excluded.as_deref()) {
                    Ok(_) => *written = generation,
                    Err(error) => warn!("The shaders are not saved: {error}"),
                }
            });
    }
}

impl ProgramCacheObserver for Saved {
    /// Called at the end of a frame that built new programs.
    fn save_shaders_to_disk(&self, entries: Vec<Arc<ProgramBinary>>) {
        let mut programs = self.programs.borrow_mut();
        programs.extend(entries);
        let snapshot = programs.clone();
        drop(programs);
        self.persist(snapshot, None);
    }

    fn set_startup_shaders(&self, _: Vec<Arc<ProgramBinary>>) {}

    /// Everything was read at once in `open`.
    fn try_load_shader_from_disk(&self, _: &ProgramSourceDigest, _: &Rc<ProgramCache>) {}

    /// The driver refused a saved program (WebRender builds it instead): it must not be offered again.
    fn notify_program_binary_failed(&self, refused: &Arc<ProgramBinary>) {
        let mut programs = self.programs.borrow_mut();
        let before = programs.len();
        programs.retain(|program| program.source_digest() != refused.source_digest());
        if programs.len() == before {
            return;
        }
        let snapshot = programs.clone();
        drop(programs);
        self.persist(snapshot, Some(refused.clone()));
    }
}

fn checksum(bytes: &[u8]) -> [u8; CHECKSUM] {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish().to_le_bytes()
}

fn encode(driver: &str, programs: &[Arc<ProgramBinary>]) -> io::Result<Vec<u8>> {
    let programs: Vec<&ProgramBinary> = programs.iter().map(Arc::as_ref).collect();
    let body = postcard::to_stdvec(&(driver, programs)).map_err(io::Error::other)?;
    Ok([&checksum(&body)[..], &body].concat())
}

/// The programs of `driver`; none when the file belongs to another one.
fn decode(bytes: &[u8], driver: &str) -> io::Result<Vec<ProgramBinary>> {
    let damaged = || io::Error::new(io::ErrorKind::InvalidData, "the file is damaged");
    let (sum, body) = bytes.split_at_checked(CHECKSUM).ok_or_else(damaged)?;
    if sum != checksum(body) {
        return Err(damaged());
    }
    let (owner, programs): (String, Vec<ProgramBinary>) =
        postcard::from_bytes(body).map_err(io::Error::other)?;
    Ok(if owner == driver {
        programs
    } else {
        Vec::new()
    })
}

fn read(file: &Path, driver: &str) -> io::Result<Vec<ProgramBinary>> {
    if fs::metadata(file)?.len() > MAX_FILE {
        return Err(io::Error::other("the file is too large"));
    }
    decode(&fs::read(file)?, driver)
}

/// Replaces the file at once: another process may be reading it.
fn write(file: &Path, driver: &str, programs: &[Arc<ProgramBinary>]) -> io::Result<()> {
    if let Some(folder) = file.parent() {
        fs::create_dir_all(folder)?;
    }
    let part = file.with_extension(format!("{}.part", process::id()));
    fs::write(&part, encode(driver, programs)?)
        .and_then(|()| fs::rename(&part, file))
        .inspect_err(|_| {
            let _ = fs::remove_file(&part);
        })
}

/// Joins the programs of two writers, keeping one program per source digest.
fn merge_programs(
    existing: Vec<ProgramBinary>,
    incoming: &[Arc<ProgramBinary>],
) -> Vec<Arc<ProgramBinary>> {
    let mut merged: Vec<Arc<ProgramBinary>> = existing.into_iter().map(Arc::new).collect();
    for candidate in incoming {
        let known = merged
            .iter()
            .any(|program| program.source_digest() == candidate.source_digest());
        if !known {
            merged.push(candidate.clone());
        }
    }
    merged
}

/// Adds `programs` to what is already on disk, without any `excluded` program.
fn merge_and_write(
    file: &Path,
    driver: &str,
    programs: &[Arc<ProgramBinary>],
    excluded: Option<&ProgramBinary>,
) -> io::Result<usize> {
    let mut existing = read(file, driver).unwrap_or_default();
    if let Some(excluded) = excluded {
        existing.retain(|program| program.source_digest() != excluded.source_digest());
    }
    let incoming: Vec<Arc<ProgramBinary>> = match excluded {
        Some(excluded) => programs
            .iter()
            .filter(|program| program.source_digest() != excluded.source_digest())
            .cloned()
            .collect(),
        None => programs.to_vec(),
    };
    let merged = merge_programs(existing, &incoming);
    write(file, driver, &merged)?;
    if let Some(folder) = file.parent() {
        cleanup_stale_files(folder, file, SystemTime::now());
    }
    Ok(merged.len())
}

/// Removes old cache files left behind by other processes or interrupted writes.
fn cleanup_stale_files(folder: &Path, current: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.as_path() == current {
            continue;
        }
        if !matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("bin" | "part")
        ) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        if now.duration_since(modified).is_ok_and(|age| age >= STALE_AGE) {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ProgramBinary` has no public constructor; it is read as WebRender writes it.
    fn program(bytes: &[u8], digest: u64) -> Arc<ProgramBinary> {
        let saved = postcard::to_stdvec(&(bytes, 7_u32, digest)).expect("a program is written");
        Arc::new(postcard::from_bytes(&saved).expect("a program is read"))
    }

    /// A fresh folder per test; parallel tests never share one.
    fn temp_folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("alef-shaders-{}-{name}", process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).expect("a folder is created");
        folder
    }

    #[test]
    fn programs_come_back_for_their_driver_only() {
        let bytes = encode("driver 1", &[program(b"one", 1), program(b"two", 2)]).expect("encoded");
        let back = decode(&bytes, "driver 1").expect("decoded");
        assert_eq!(back.len(), 2);
        assert!(back[1].source_digest() == program(b"", 2).source_digest());
        assert!(decode(&bytes, "driver 2").expect("decoded").is_empty());
    }

    #[test]
    fn a_damaged_file_is_an_error() {
        let bytes = encode("driver", &[program(b"one", 1)]).expect("encoded");
        let mut flipped = bytes.clone();
        *flipped.last_mut().expect("not empty") ^= 1;
        for damaged in [&flipped[..], &bytes[..bytes.len() - 1], &bytes[..3], b""] {
            assert!(decode(damaged, "driver").is_err());
        }
    }

    #[test]
    fn a_file_is_replaced_and_leaves_no_parts() {
        let folder = std::env::temp_dir().join(format!("alef-shaders-{}", process::id()));
        let file = folder.join("shaders.bin");
        write(&file, "driver", &[program(b"one", 1)]).expect("written");
        write(&file, "driver", &[program(b"one", 1), program(b"two", 2)]).expect("replaced");
        assert_eq!(read(&file, "driver").expect("read").len(), 2);
        assert_eq!(fs::read_dir(&folder).expect("listed").count(), 1);
        fs::remove_dir_all(&folder).expect("removed");
    }

    #[test]
    fn merge_and_write_preserves_programs_from_other_writer() {
        let folder = temp_folder("merge");
        let file = folder.join("shaders.bin");
        write(&file, "driver", &[program(b"base", 1), program(b"other", 2)]).expect("written");
        let count = merge_and_write(
            &file,
            "driver",
            &[program(b"base", 1), program(b"mine", 3)],
            None,
        )
        .expect("merged");
        assert_eq!(count, 3);
        let back = read(&file, "driver").expect("read");
        assert_eq!(back.len(), 3);
        for digest in [1, 2, 3] {
            let expected = program(b"", digest);
            assert!(back
                .iter()
                .any(|saved| saved.source_digest() == expected.source_digest()));
        }
        fs::remove_dir_all(&folder).expect("removed");
    }

    #[test]
    fn merge_and_write_excludes_refused_program_and_keeps_good_ones() {
        let folder = temp_folder("refused");
        let file = folder.join("shaders.bin");
        write(&file, "driver", &[program(b"good", 1), program(b"bad", 2)]).expect("written");
        let refused = program(b"", 2);
        merge_and_write(
            &file,
            "driver",
            &[program(b"good", 1)],
            Some(refused.as_ref()),
        )
        .expect("merged");
        let back = read(&file, "driver").expect("read");
        assert_eq!(back.len(), 1);
        assert!(back[0].source_digest() == program(b"", 1).source_digest());

        // Refusing the last program empties the file instead of deleting it.
        write(&file, "driver", &[program(b"bad", 2)]).expect("written");
        merge_and_write(&file, "driver", &[], Some(refused.as_ref())).expect("rewritten");
        assert!(read(&file, "driver").expect("read").is_empty());
        assert!(file.exists());
        fs::remove_dir_all(&folder).expect("removed");
    }

    #[test]
    fn cleanup_stale_files_removes_old_bin_and_part_only() {
        let folder = temp_folder("cleanup");
        let current = folder.join("current.bin");
        let other_bin = folder.join("other.bin");
        let other_part = folder.join("other.part");
        let unrelated = folder.join("unrelated.txt");
        for path in [&current, &other_bin, &other_part, &unrelated] {
            fs::write(path, b"x").expect("written");
        }
        let later = SystemTime::now() + STALE_AGE + Duration::from_secs(60);
        cleanup_stale_files(&folder, &current, later);
        assert!(current.exists());
        assert!(unrelated.exists());
        assert!(!other_bin.exists());
        assert!(!other_part.exists());
        fs::remove_dir_all(&folder).expect("removed");
    }
}
