// SPDX-License-Identifier: MIT OR Apache-2.0
//! The walk of a tree on several threads that share the folders still to be read. Links are not
//! followed, so a tree has no cycles.
use std::{
    fs::{self, OpenOptions},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Condvar, Mutex, PoisonError,
    },
    time::Duration,
};

use super::{
    super::{
        super::{
            meta::dto::{FileKind, SearchHit},
            space::Place,
        },
        checked_open, entry_of,
    },
    matcher::Matcher,
    Tally,
};

/// A bigger file is not looked into.
const MAX_READ: u64 = 64 * 1024 * 1024;
/// How long an idle thread waits before it looks whether the search was stopped.
const IDLE: Duration = Duration::from_millis(50);

#[derive(Default)]
struct Folders {
    waiting: Vec<Place>,
    /// Threads that read a folder now and may add to the waiting ones.
    busy: usize,
}

#[derive(Default)]
struct Queue {
    folders: Mutex<Folders>,
    changed: Condvar,
}

impl Queue {
    /// The next folder; nothing when the tree is done or the search is stopped.
    fn take(&self, stop: &AtomicBool) -> Option<Turn<'_>> {
        let mut folders = self.folders.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if stop.load(Ordering::SeqCst) {
                return None;
            }
            if let Some(folder) = folders.waiting.pop() {
                folders.busy += 1;
                return Some(Turn {
                    queue: self,
                    folder,
                    inner: Vec::new(),
                });
            }
            if folders.busy == 0 {
                return None;
            }
            folders = self
                .changed
                .wait_timeout(folders, IDLE)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// One folder in the hands of a thread; giving it back adds the folders found in it.
struct Turn<'a> {
    queue: &'a Queue,
    folder: Place,
    inner: Vec<Place>,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut folders = self
            .queue
            .folders
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        folders.waiting.append(&mut self.inner);
        folders.busy -= 1;
        self.queue.changed.notify_all();
    }
}

/// What every thread of one search works with.
struct Search<'a, G, F> {
    matcher: &'a Matcher,
    gate: &'a G,
    tally: &'a Tally,
    stop: &'a AtomicBool,
    found: &'a F,
    hits: AtomicUsize,
}

impl<G, F> Search<'_, G, F>
where
    G: Fn(&Path) -> Option<Place> + Sync,
    F: Fn(SearchHit) -> bool + Sync,
{
    fn skip(&self) {
        self.tally.skipped.fetch_add(1, Ordering::Relaxed);
    }

    /// Looks at every entry of the folder of the turn.
    fn read(&self, turn: &mut Turn<'_>) {
        let Ok(entries) = fs::read_dir(&turn.folder.real) else {
            return self.skip();
        };
        for item in entries {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            let Ok(item) = item else {
                self.skip();
                continue;
            };
            let (real, shown) = (item.path(), turn.folder.shown.join(item.file_name()));
            let entry = match entry_of(&turn.folder, Ok(item)) {
                Ok(Some(entry)) => entry,
                Ok(None) => continue,
                Err(_) => {
                    self.skip();
                    continue;
                }
            };
            if entry.hidden && !self.matcher.hidden {
                continue;
            }
            self.tally.scanned.fetch_add(1, Ordering::Relaxed);
            if entry.kind == FileKind::Dir {
                match (self.gate)(&shown) {
                    Some(place) => turn.inner.push(place),
                    None => self.skip(),
                }
            }
            if !self.matcher.name(&entry.name) {
                continue;
            }
            let times = || match fs::symlink_metadata(&real) {
                Ok(meta) => (meta.created().ok(), meta.accessed().ok()),
                Err(_) => (None, None),
            };
            if !self.matcher.times(entry.modified, times) {
                continue;
            }
            let mut hit = SearchHit {
                entry,
                line: None,
                text: None,
            };
            if self.matcher.reads() {
                if hit.entry.kind != FileKind::File {
                    continue;
                }
                let Some((line, text)) = self.line(&shown, hit.entry.size) else {
                    continue;
                };
                (hit.line, hit.text) = (Some(line), Some(text));
            }
            self.tell(hit);
        }
    }

    /// The matching line of a file that may be read.
    fn line(&self, shown: &Path, size: u64) -> Option<(u32, String)> {
        let found = (self.gate)(shown)
            .filter(|_| size <= MAX_READ)
            .and_then(|place| {
                let mut options = OpenOptions::new();
                options.read(true);
                checked_open(&place.real, &options, |options, path| options.open(path)).ok()
            })
            .and_then(|file| self.matcher.line(file).ok());
        if found.is_none() {
            self.skip();
        }
        found.flatten()
    }

    /// Passes a hit on; the search stops at its limit, and when nobody listens.
    fn tell(&self, hit: SearchHit) {
        if self.hits.fetch_add(1, Ordering::SeqCst) >= self.matcher.limit {
            self.tally.truncated.store(true, Ordering::SeqCst);
            self.stop.store(true, Ordering::SeqCst);
        } else if !(self.found)(hit) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }
}

/// Walks the tree under `root` and hands every match to `found`, in no particular order.
pub(super) fn walk(
    root: Place,
    matcher: &Matcher,
    gate: &(impl Fn(&Path) -> Option<Place> + Sync),
    tally: &Tally,
    stop: &AtomicBool,
    found: &(impl Fn(SearchHit) -> bool + Sync),
) {
    let queue = Queue::default();
    queue
        .folders
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .waiting
        .push(root);
    let search = Search {
        matcher,
        gate,
        tally,
        stop,
        found,
        hits: AtomicUsize::new(0),
    };
    let threads = std::thread::available_parallelism().map_or(2, usize::from);
    std::thread::scope(|scope| {
        for _ in 0..threads.clamp(2, 8) {
            scope.spawn(|| {
                while let Some(mut turn) = queue.take(search.stop) {
                    search.read(&mut turn);
                }
            });
        }
    });
}
