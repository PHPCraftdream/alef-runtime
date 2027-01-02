// SPDX-License-Identifier: MIT OR Apache-2.0
use super::super::meta::dto::Volume;
use alef_core::AlefError;
use std::collections::BTreeMap;
#[cfg(windows)]
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Condvar, Mutex, OnceLock,
};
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
    pub(super) fn seed(&mut self, mask: u32, vols: &[Volume]) {
        self.mask = mask;
        self.tick = 0;
        for v in vols {
            let i = (v.root.as_bytes()[0].to_ascii_uppercase() - b'A') as u32;
            self.volumes.insert(i, v.clone());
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
#[cfg(windows)]
struct HubState {
    subscribers: usize,
    latest: Result<Vec<Volume>, (alef_core::ErrorCode, String)>,
    generation: u64,
    stop: bool,
}
#[cfg(windows)]
struct SharedHub {
    state: Mutex<HubState>,
    changed: Condvar,
}
#[cfg(windows)]
static HUB: OnceLock<SharedHub> = OnceLock::new();
#[cfg(windows)]
fn hub() -> &'static SharedHub {
    HUB.get_or_init(|| SharedHub {
        state: Mutex::new(HubState {
            subscribers: 0,
            latest: Ok(Vec::new()),
            generation: 0,
            stop: false,
        }),
        changed: Condvar::new(),
    })
}
#[cfg(windows)]
pub(super) struct Subscription {
    hub: &'static SharedHub,
}
#[cfg(windows)]
impl Subscription {
    pub(super) fn open() -> Result<Self, AlefError> {
        let h = hub();
        let mut s = h.state.lock().unwrap();
        if s.subscribers == 0 {
            drop(s);
            let seed = drive_mask()?;
            let initial = list_for_mask(seed);
            let mut s = h.state.lock().unwrap();
            if s.subscribers == 0 {
                s.stop = false;
                s.latest = Ok(initial.clone());
                s.generation = s.generation.wrapping_add(1);
                let mut cache = DriveCache::new();
                cache.seed(seed, &initial);
                std::thread::spawn(move || {
                    let h = hub();
                    let mut cache = cache;
                    loop {
                        let s = h.state.lock().unwrap();
                        if s.stop || s.subscribers == 0 {
                            break;
                        }
                        drop(s);
                        if let Ok(Some(v)) = cache.poll_with(false, drive_mask, volume_for_drive) {
                            let mut s = h.state.lock().unwrap();
                            s.latest = Ok(v);
                            s.generation = s.generation.wrapping_add(1);
                            h.changed.notify_all()
                        }
                        for _ in 0..40 {
                            std::thread::sleep(std::time::Duration::from_millis(25));
                            let s = h.state.lock().unwrap();
                            if s.stop || s.subscribers == 0 {
                                break;
                            }
                        }
                    }
                });
            }
            s.subscribers += 1;
            Ok(Self { hub: h })
        } else {
            s.subscribers += 1;
            Ok(Self { hub: h })
        }
    }
    pub(super) fn snapshot(&self) -> Result<Vec<Volume>, AlefError> {
        let s = self.hub.state.lock().unwrap();
        s.latest.clone().map_err(|(c, m)| AlefError::new(c, m))
    }
    pub(super) fn wait_change(
        &mut self,
        last_gen: u64,
        stop: &AtomicBool,
    ) -> Result<Option<(u64, Vec<Volume>)>, AlefError> {
        let mut s = self.hub.state.lock().unwrap();
        while s.generation == last_gen && !stop.load(Ordering::Acquire) && !s.stop {
            s = self
                .hub
                .changed
                .wait_timeout(s, std::time::Duration::from_millis(25))
                .unwrap()
                .0
        }
        if stop.load(Ordering::Acquire) {
            return Ok(None);
        }
        let g = s.generation;
        let v = s.latest.clone().map_err(|(c, m)| AlefError::new(c, m))?;
        Ok(Some((g, v)))
    }
}
#[cfg(windows)]
impl Drop for Subscription {
    fn drop(&mut self) {
        let mut s = self.hub.state.lock().unwrap();
        s.subscribers -= 1;
        if s.subscribers == 0 {
            s.stop = true;
            self.hub.changed.notify_all()
        }
    }
}
#[cfg(windows)]
pub(super) fn list() -> Result<Vec<Volume>, AlefError> {
    let h = hub();
    let s = h.state.lock().unwrap();
    if s.subscribers > 0 {
        s.latest.clone().map_err(|(c, m)| AlefError::new(c, m))
    } else {
        drop(s);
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
