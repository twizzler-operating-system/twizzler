use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicPtr, AtomicU64, Ordering},
};

use twizzler_abi::{arch::SLOTS, simple_mutex::Mutex};
use twizzler_rt_abi::{
    bindings::map_flags,
    object::{MapFlags, ObjectHandle, MAX_SIZE},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(transparent)]
struct Key(u64);

impl Key {
    pub fn new(idx: u32, flags: map_flags) -> Self {
        Key((idx as u64) << 32 | flags as u64)
    }
}

pub(crate) struct FotCache {
    cache: Mutex<BTreeMap<Key, ObjectHandle>>,
}

impl FotCache {
    pub fn new() -> Self {
        FotCache {
            cache: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn insert(&self, idx: u64, flags: MapFlags, handle: ObjectHandle) -> Option<()> {
        tracing::trace!(
            "Inserting FOT cache entry for idx: {}, flags: {:?} as {}",
            idx,
            flags,
            handle.id()
        );
        let key = Key::new(idx.try_into().ok()?, flags.bits());
        let old = self.cache.lock().insert(key, handle);
        old.map(|_| ())
    }

    pub fn with_entry<R>(
        &self,
        idx: u64,
        flags: MapFlags,
        f: impl FnOnce(&ObjectHandle) -> R,
    ) -> Option<R> {
        let key = Key::new(idx.try_into().ok()?, flags.bits());
        let cache = self.cache.lock();
        cache.get(&key).map(|handle| f(handle))
    }

    pub unsafe fn resolve_cached_ptr(&self, idx: u64, flags: MapFlags) -> Option<*mut u8> {
        self.with_entry(idx, flags, |h| {
            tracing::trace!(
                "Resolved cached pointer for idx: {}, flags: {:?}: {}",
                idx,
                flags,
                h.id(),
            );
            h.start()
        })
    }

    /// Empty the cache, handing back its handles. Dropping one can release a target and take the
    /// manager mutex, so callers holding that mutex must drop them after releasing it.
    pub fn take(&self) -> Vec<ObjectHandle> {
        core::mem::take(&mut *self.cache.lock()).into_values().collect()
    }
}

const WAYS: usize = 16;

struct Ways([AtomicU64; WAYS]);

/// Lock-free copy of each source slot's FOT cache: word `idx % WAYS` holds
/// `target_slot << 32 | idx << 16 | flags`. A word is published only while the source's `FotCache`
/// holds the target, and cleared before that cache is emptied, so a hit is always mapped.
static FAST: [AtomicPtr<Ways>; SLOTS] = [const { AtomicPtr::new(core::ptr::null_mut()) }; SLOTS];

fn tag(idx: u64, flags: MapFlags) -> Option<u64> {
    let flags = flags.bits() as u64;
    (idx < 1 << 16 && flags < 1 << 16).then_some(idx << 16 | flags)
}

#[inline]
pub(crate) fn fast_lookup(ptr: *const u8, idx: u64, flags: MapFlags) -> Option<*mut u8> {
    let ways = FAST.get(ptr as usize / MAX_SIZE)?.load(Ordering::Acquire);
    if ways.is_null() {
        return None;
    }
    let tag = tag(idx, flags)?;
    let word = unsafe { &*ways }.0[idx as usize % WAYS].load(Ordering::Acquire);
    (word != 0 && word & 0xffff_ffff == tag).then(|| ((word >> 32) as usize * MAX_SIZE) as *mut u8)
}

pub(crate) fn fast_publish(src_slot: usize, idx: u64, flags: MapFlags, target: *const u8) {
    let (Some(entry), Some(tag)) = (FAST.get(src_slot), tag(idx, flags)) else {
        return;
    };
    let mut ways = entry.load(Ordering::Acquire);
    if ways.is_null() {
        let new = Box::into_raw(Box::new(Ways([const { AtomicU64::new(0) }; WAYS])));
        match entry.compare_exchange(ways, new, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => ways = new,
            Err(cur) => {
                drop(unsafe { Box::from_raw(new) });
                ways = cur;
            }
        }
    }
    let word = ((target as usize / MAX_SIZE) as u64) << 32 | tag;
    unsafe { &*ways }.0[idx as usize % WAYS].store(word, Ordering::Release);
}

pub(crate) fn fast_clear(slot: usize) {
    let Some(entry) = FAST.get(slot) else {
        return;
    };
    let ways = entry.load(Ordering::Acquire);
    if !ways.is_null() {
        for w in &unsafe { &*ways }.0 {
            w.store(0, Ordering::Release);
        }
    }
}
