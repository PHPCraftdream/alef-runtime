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
use std::sync::{Arc, Mutex, OnceLock};
use std::{fs, io, process, thread};

use gleam::gl::{Gl, RENDERER, VERSION};
use log::warn;
use webrender::{ProgramBinary, ProgramCache, ProgramCacheObserver, ProgramSourceDigest};

/// A larger file is not ours: all shaders of WebRender together take a few megabytes.
const MAX_FILE: u64 = 64 * 1024 * 1024;
const CHECKSUM: usize = size_of::<u64>();

static FOLDER: OnceLock<PathBuf> = OnceLock::new();
/// Writers go one by one; holds how many programs the last one wrote.
static WRITTEN: Mutex<usize> = Mutex::new(0);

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

impl ProgramCacheObserver for Saved {
    /// Called at the end of a frame that built new programs.
    fn save_shaders_to_disk(&self, entries: Vec<Arc<ProgramBinary>>) {
        self.programs.borrow_mut().extend(entries);
        let (file, driver) = (self.file.clone(), self.driver.clone());
        let programs = self.programs.borrow().clone();
        // The frame does not wait for the disk; what is not written is built again next time.
        let _ = thread::Builder::new()
            .name("ShaderCache".into())
            .spawn(move || {
                let mut written = WRITTEN.lock().unwrap_or_else(|error| error.into_inner());
                if programs.len() < *written {
                    return;
                }
                match write(&file, &driver, &programs) {
                    Ok(()) => *written = programs.len(),
                    Err(error) => warn!("The shaders are not saved: {error}"),
                }
            });
    }

    fn set_startup_shaders(&self, _: Vec<Arc<ProgramBinary>>) {}

    /// Everything was read at once in `open`.
    fn try_load_shader_from_disk(&self, _: &ProgramSourceDigest, _: &Rc<ProgramCache>) {}

    /// The driver refused a saved program (WebRender builds it instead): it must not be offered again.
    fn notify_program_binary_failed(&self, refused: &Arc<ProgramBinary>) {
        self.programs
            .borrow_mut()
            .retain(|program| program.source_digest() != refused.source_digest());
        let _ = fs::remove_file(&self.file);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// `ProgramBinary` has no public constructor; it is read as WebRender writes it.
    fn program(bytes: &[u8], digest: u64) -> Arc<ProgramBinary> {
        let saved = postcard::to_stdvec(&(bytes, 7_u32, digest)).expect("a program is written");
        Arc::new(postcard::from_bytes(&saved).expect("a program is read"))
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
}
