// SPDX-License-Identifier: MIT OR Apache-2.0
use super::super::meta::dto::Volume;
use alef_core::AlefError;
use std::collections::BTreeMap;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(windows, test))]
use std::sync::{Condvar, Mutex, MutexGuard};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};
#[cfg(windows)]
const FILE_READ_ONLY_VOLUME: u32 = 0x0008_0000;
#[cfg(any(windows, test))]
pub(super) struct DriveCache {
    mask: u32,
    tick: u32,
    volumes: BTreeMap<u32, Volume>,
}
#[cfg(any(windows, test))]
impl DriveCache {
    const REFRESH_EVERY: u32 = 30;
    pub(super) fn new() -> Self {
        Self {
            mask: 0,
            tick: 0,
            volumes: BTreeMap::new(),
        }
    }
    pub(super) fn poll_with(
        &mut self,
        force_details: bool,
        mask_fn: impl FnOnce() -> Result<u32, AlefError>,
        mut detail_fn: impl FnMut(u32) -> Option<Volume>,
    ) -> Result<Option<Vec<Volume>>, AlefError> {
        let mask = mask_fn()?;
        let periodic = self.tick >= Self::REFRESH_EVERY;
        let changed = mask != self.mask;
        if !changed && !periodic && !force_details {
            self.tick += 1;
            return Ok(None);
        }
        self.volumes.retain(|i, _| mask & (1 << i) != 0);
        for i in 0..26 {
            if mask & (1 << i) != 0
                && ((changed && self.mask & (1 << i) == 0) || force_details || periodic)
            {
                if let Some(v) = detail_fn(i) {
                    self.volumes.insert(i, v);
                }
            }
        }
        self.mask = mask;
        self.tick = if periodic { 1 } else { self.tick + 1 };
        Ok(Some(self.volumes.values().cloned().collect()))
    }
}
#[cfg(windows)]
pub(super) fn drive_mask() -> Result<u32, AlefError> {
    let m = unsafe { GetLogicalDrives() };
    if m == 0 {
        Err(super::super::meta::fault::fault(
            std::io::Error::last_os_error(),
        ))
    } else {
        Ok(m)
    }
}
#[cfg(windows)]
fn volume_for_drive(index: u32) -> Option<Volume> {
    let letter = char::from_u32(u32::from(b'A') + index)?;
    let root = format!("{letter}:\\");
    let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
    let drive = unsafe { GetDriveTypeW(wide.as_ptr()) };
    if drive == 1 {
        return None;
    }
    let (mut name, mut fs) = ([0u16; 261], [0u16; 261]);
    let (mut serial, mut max_component, mut flags) = (0, 0, 0);
    let info = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            name.as_mut_ptr(),
            261,
            &mut serial,
            &mut max_component,
            &mut flags,
            fs.as_mut_ptr(),
            261,
        )
    } != 0;
    let (mut available, mut total, mut total_free) = (0u64, 0u64, 0u64);
    let space =
        unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut total_free) }
            != 0;
    let text = |b: &[u16]| {
        String::from_utf16_lossy(&b[..b.iter().position(|x| *x == 0).unwrap_or(b.len())])
    };
    Some(Volume {
        root,
        label: info.then(|| text(&name)).filter(|s| !s.is_empty()),
        kind: super::drive_type(drive),
        file_system: info.then(|| text(&fs)).filter(|s| !s.is_empty()),
        total: space.then_some(total),
        free: space.then_some(available),
        read_only: info && flags & FILE_READ_ONLY_VOLUME != 0,
    })
}
#[cfg(windows)]
fn list_for_mask(mask: u32) -> Vec<Volume> {
    (0..26)
        .filter(|i| mask & (1 << i) != 0)
        .filter_map(volume_for_drive)
        .collect()
}
#[cfg(windows)]
pub(super) fn list_fresh() -> Result<Vec<Volume>, AlefError> {
    Ok(list_for_mask(drive_mask()?))
}

#[cfg(any(windows, test))]
type Snapshot = Result<Vec<Volume>, (alef_core::ErrorCode, String)>;

#[cfg(any(windows, test))]
struct PollerState {
    subscribers: usize,
    /// One thread polls while this is set; only that thread, or the failure to make it, clears it.
    running: bool,
    /// Whether the running poller has published anything yet.
    ready: bool,
    generation: u64,
    latest: Snapshot,
}

/// What the one polling thread and its subscribers share. Joining and retiring are decided under
/// one lock, so a subscriber is never left without a poller.
#[cfg(any(windows, test))]
struct PollerHub {
    state: Mutex<PollerState>,
    changed: Condvar,
}

#[cfg(any(windows, test))]
impl PollerHub {
    const fn new() -> Self {
        Self {
            state: Mutex::new(PollerState {
                subscribers: 0,
                running: false,
                ready: false,
                generation: 0,
                latest: Ok(Vec::new()),
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, PollerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Counts a subscriber in; `true` when the caller has to start the polling thread.
    fn join(&self) -> bool {
        let mut s = self.lock();
        s.subscribers += 1;
        if s.running {
            return false;
        }
        s.running = true;
        s.ready = false;
        true
    }

    fn leave(&self) {
        let mut s = self.lock();
        s.subscribers = s.subscribers.saturating_sub(1);
        self.changed.notify_all();
    }

    fn publish(&self, snapshot: Snapshot) {
        let mut s = self.lock();
        s.latest = snapshot;
        s.ready = true;
        s.generation = s.generation.wrapping_add(1);
        self.changed.notify_all();
    }

    /// The polling thread could not be made: those who wait are told, the next one tries again.
    fn abandon(&self, error: &AlefError) {
        self.publish(Err((error.code, error.message.clone())));
        self.lock().running = false;
    }

    fn alone(&self) -> bool {
        self.lock().subscribers == 0
    }

    /// `true` when nobody listens and the polling thread is to end.
    fn retire_if_alone(&self) -> bool {
        let mut s = self.lock();
        if s.subscribers > 0 {
            return false;
        }
        s.running = false;
        true
    }

    /// The loop of the polling thread; a failed poll is published and tried again.
    fn run(
        &self,
        mut poll: impl FnMut() -> Result<Option<Vec<Volume>>, AlefError>,
        mut rest: impl FnMut(),
    ) {
        loop {
            match poll() {
                Ok(Some(volumes)) => self.publish(Ok(volumes)),
                Ok(None) => {}
                Err(error) => self.publish(Err((error.code, error.message.clone()))),
            }
            rest();
            if self.retire_if_alone() {
                return;
            }
        }
    }

    fn wait_ready(&self) {
        let mut s = self.lock();
        while !s.ready {
            s = self.changed.wait(s).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn snapshot(&self) -> Result<Vec<Volume>, AlefError> {
        let latest = self.lock().latest.clone();
        latest.map_err(|(code, message)| AlefError::new(code, message))
    }

    /// The next publication after `seen`; `None` once the watch is stopped.
    #[cfg(windows)]
    fn wait_change(
        &self,
        seen: u64,
        stop: &AtomicBool,
    ) -> Result<Option<(u64, Vec<Volume>)>, AlefError> {
        let mut s = self.lock();
        while s.generation == seen && !stop.load(Ordering::Acquire) {
            s = self
                .changed
                .wait_timeout(s, std::time::Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if stop.load(Ordering::Acquire) {
            return Ok(None);
        }
        let generation = s.generation;
        let volumes = s
            .latest
            .clone()
            .map_err(|(code, message)| AlefError::new(code, message))?;
        Ok(Some((generation, volumes)))
    }
}

#[cfg(windows)]
static HUB: PollerHub = PollerHub::new();

/// Waits a second, or less when the last subscriber leaves.
#[cfg(windows)]
fn rest() {
    for _ in 0..40 {
        std::thread::sleep(std::time::Duration::from_millis(25));
        if HUB.alone() {
            break;
        }
    }
}

#[cfg(windows)]
pub(super) struct Subscription {
    hub: &'static PollerHub,
}
#[cfg(windows)]
impl Subscription {
    pub(super) fn open() -> Result<Self, AlefError> {
        let start = HUB.join();
        let subscription = Self { hub: &HUB };
        if start {
            let spawned = std::thread::Builder::new()
                .name("alef-drives".to_owned())
                .spawn(|| {
                    let mut cache = DriveCache::new();
                    HUB.run(
                        || cache.poll_with(false, drive_mask, volume_for_drive),
                        rest,
                    );
                });
            if let Err(error) = spawned {
                let error = super::super::meta::fault::fault(error);
                HUB.abandon(&error);
                return Err(error);
            }
        }
        HUB.wait_ready();
        Ok(subscription)
    }
    pub(super) fn snapshot(&self) -> Result<Vec<Volume>, AlefError> {
        self.hub.snapshot()
    }
    pub(super) fn wait_change(
        &mut self,
        seen: u64,
        stop: &AtomicBool,
    ) -> Result<Option<(u64, Vec<Volume>)>, AlefError> {
        self.hub.wait_change(seen, stop)
    }
}
#[cfg(windows)]
impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub.leave();
    }
}
#[cfg(windows)]
pub(super) fn list() -> Result<Vec<Volume>, AlefError> {
    let polled = {
        let s = HUB.lock();
        s.subscribers > 0 && s.ready
    };
    if polled {
        HUB.snapshot()
    } else {
        list_fresh()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn v(i: u32) -> Volume {
        Volume {
            root: format!("{i}"),
            label: None,
            kind: super::super::super::meta::dto::VolumeKind::Fixed,
            file_system: None,
            total: None,
            free: None,
            read_only: false,
        }
    }
    #[test]
    fn a_subscriber_is_never_left_without_a_poller() {
        let h = PollerHub::new();
        assert!(h.join(), "the first one starts the poller");
        assert!(!h.join(), "one is running");
        h.leave();
        assert!(!h.retire_if_alone());
        h.leave();
        assert!(h.retire_if_alone());
        assert!(h.join(), "a retired poller is replaced");
    }

    #[test]
    fn a_first_failure_is_published_and_the_poller_goes_on() {
        let h = PollerHub::new();
        assert!(h.join());
        let calls = std::cell::Cell::new(0);
        h.run(
            || {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    return Err(AlefError::new(
                        alef_core::ErrorCode::NotAvailable,
                        "no drives",
                    ));
                }
                Ok(Some(vec![v(2)]))
            },
            || {
                if calls.get() == 1 {
                    h.wait_ready();
                    let error = h.snapshot().expect_err("the failure is told");
                    assert_eq!(error.code, alef_core::ErrorCode::NotAvailable);
                } else {
                    h.leave();
                }
            },
        );
        assert_eq!(calls.get(), 2);
        assert_eq!(h.snapshot().expect("recovered")[0].root, "2");
        assert!(h.join(), "the poller left with the last subscriber");
    }

    #[test]
    fn a_new_poller_is_not_ready_with_the_list_of_the_old_one() {
        let h = PollerHub::new();
        assert!(h.join());
        h.publish(Ok(vec![v(1)]));
        h.leave();
        assert!(h.retire_if_alone());
        assert!(h.join());
        assert!(!h.lock().ready);
    }
    #[test]
    fn drive_cache_skips_detail_queries_when_mask_unchanged() {
        let mut c = DriveCache::new();
        let mut n = 0;
        c.poll_with(
            false,
            || Ok(1),
            |i| {
                n += 1;
                Some(v(i))
            },
        )
        .unwrap();
        assert_eq!(
            c.poll_with(
                false,
                || Ok(1),
                |_| {
                    n += 1;
                    None
                }
            )
            .unwrap(),
            None
        );
        assert_eq!(n, 1)
    }
    #[test]
    fn drive_cache_queries_only_new_drive_on_mask_change() {
        let mut c = DriveCache::new();
        c.poll_with(false, || Ok(1), |i| Some(v(i))).unwrap();
        let mut got = Vec::new();
        c.poll_with(
            false,
            || Ok(3),
            |i| {
                got.push(i);
                Some(v(i))
            },
        )
        .unwrap();
        assert_eq!(got, vec![1])
    }
    #[test]
    fn drive_cache_refreshes_details_periodically() {
        let mut c = DriveCache::new();
        c.poll_with(false, || Ok(1), |i| Some(v(i))).unwrap();
        for _ in 0..29 {
            c.poll_with(false, || Ok(1), |_| None).unwrap();
        }
        let mut n = 0;
        c.poll_with(
            false,
            || Ok(1),
            |i| {
                n += 1;
                Some(v(i))
            },
        )
        .unwrap();
        assert_eq!(n, 1)
    }
    #[test]
    fn drive_cache_drops_unmounted_drive() {
        let mut c = DriveCache::new();
        c.poll_with(false, || Ok(3), |i| Some(v(i))).unwrap();
        let out = c.poll_with(false, || Ok(1), |_| panic!()).unwrap().unwrap();
        assert_eq!(out.len(), 1)
    }
}
