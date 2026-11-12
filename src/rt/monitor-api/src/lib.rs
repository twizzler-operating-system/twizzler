//! This crate exists to break a circular dependency between twz-rt and monitor. We use extern
//! symbols so that we can just call into the monitor without having to have it as an explicit
//! dependency.

#![feature(linkage)]
#![feature(thread_local)]
#![feature(pointer_is_aligned_to)]
#![feature(tuple_trait)]
#![allow(unexpected_cfgs)]
use std::{
    alloc::Layout,
    cell::UnsafeCell,
    marker::{PhantomData, Tuple},
    ptr::NonNull,
    sync::{
        atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        OnceLock,
    },
};

pub use dynlink::{
    context::NewCompartmentFlags,
    tls::{Tcb, TlsRegion},
};
use secgate::{
    util::{Descriptor, Handle},
    Crossing, DynamicSecGate,
};
use twizzler_abi::{
    object::{ObjID, MAX_SIZE, NULLPAGE_SIZE},
    syscall::{sys_thread_sync, ThreadSync, ThreadSyncReference, ThreadSyncWake},
};
use twizzler_rt_abi::{
    bindings::{binding_info, ctor_set},
    debug::{DlPhdrInfo, LinkMap, LoadedImageId},
    error::{ArgumentError, TwzError},
    thread::ThreadSpawnArgs,
};

#[secgate::gatecall]
pub fn monitor_rt_get_library_info(desc: Descriptor) -> Result<LibraryInfoRaw, TwzError> {}

#[secgate::gatecall]
pub fn monitor_rt_spawn_thread(
    args: ThreadSpawnArgs,
    thread_pointer: usize,
    stack_pointer: usize,
    upcall_self: usize,
) -> Result<SpawnedThread, TwzError> {
}

/// A thread started by [monitor_rt_spawn_thread]: its repr object, and the slot the monitor
/// already mapped that repr at in the caller's compartment (`None` if it could not).
#[derive(Copy, Clone, Debug)]
pub struct SpawnedThread {
    pub id: ObjID,
    pub repr_slot: Option<usize>,
}

#[secgate::gatecall]
pub fn monitor_rt_get_comp_config() -> Result<usize, TwzError> {}
#[secgate::gatecall]
pub fn monitor_rt_get_library_handle(
    compartment: Option<Descriptor>,
    lib_n: usize,
) -> Result<Descriptor, TwzError> {
}

#[secgate::gatecall]
pub fn monitor_rt_get_compartment_handle(compartment: ObjID) -> Result<Descriptor, TwzError> {}

#[secgate::gatecall]
pub fn monitor_rt_get_compartment_info(
    desc: Option<Descriptor>,
) -> Result<CompartmentInfoRaw, TwzError> {
}

#[secgate::gatecall]
pub fn monitor_rt_compartment_dynamic_gate(
    desc: Option<Descriptor>,
    name_len: usize,
) -> Result<usize, TwzError> {
}

#[secgate::gatecall]
pub fn monitor_rt_get_compartment_deps(
    desc: Option<Descriptor>,
    dep_n: usize,
) -> Result<Descriptor, TwzError> {
}

#[secgate::gatecall]
pub fn monitor_rt_get_compartment_thread(
    desc: Option<Descriptor>,
    dep_n: usize,
) -> Result<ThreadInfo, TwzError> {
}

#[secgate::gatecall]
pub fn monitor_rt_lookup_compartment(name_len: usize) -> Result<Descriptor, TwzError> {}

/// Longest name carried in the gate arguments rather than through the per-thread simple buffer.
///
/// Sized for what these two gates actually carry -- a secgate symbol name and a compartment name.
/// Gate arguments are stack-marshalled by `alloca` and need only `Copy`, and `NsNode` already
/// crosses at ~288 bytes, so this is not a new kind of thing (see `naming_core::InlinePath`).
pub const INLINE_NAME_MAX: usize = 96;

/// A short name passed inline in a gate call.
///
/// Measured motivation: `monitor_rt_compartment_dynamic_gate` and `monitor_rt_lookup_compartment`
/// were 49% and 13% of all per-thread-buffer traffic in a test boot -- ~14 gate resolutions and
/// ~4 compartment lookups per compartment loaded, each a write into the simple buffer, a gate
/// call, and a read back out in the monitor. The names are tens of bytes; the buffer round trip
/// was the entire cost.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct InlineName {
    len: u32,
    bytes: [u8; INLINE_NAME_MAX],
}

impl InlineName {
    /// `None` if the name is too long to inline; the caller falls back to the simple buffer.
    pub fn new(name: &str) -> Option<Self> {
        let bytes = name.as_bytes();
        if bytes.len() > INLINE_NAME_MAX {
            return None;
        }
        let mut this = Self {
            len: bytes.len() as u32,
            bytes: [0; INLINE_NAME_MAX],
        };
        this.bytes[..bytes.len()].copy_from_slice(bytes);
        Some(this)
    }

    /// The name, or `InvalidArgument` if the sender's bytes are not UTF-8. `len` is clamped: it
    /// arrives from another compartment and is not trusted.
    pub fn as_str(&self) -> Result<&str, TwzError> {
        let len = (self.len as usize).min(INLINE_NAME_MAX);
        core::str::from_utf8(&self.bytes[..len]).map_err(|_| ArgumentError::InvalidArgument.into())
    }
}

#[secgate::gatecall]
pub fn monitor_rt_lookup_compartment_inline(name: InlineName) -> Result<Descriptor, TwzError> {}

#[secgate::gatecall]
pub fn monitor_rt_compartment_dynamic_gate_inline(
    desc: Option<Descriptor>,
    name: InlineName,
) -> Result<usize, TwzError> {
}

#[secgate::gatecall]
pub fn monitor_rt_load_compartment(
    root_object: ObjID,
    name_len: u64,
    args_len: u64,
    env_len: u64,
    flags: u32,
    config: u64,
) -> Result<Descriptor, TwzError> {
}

#[secgate::gatecall]
pub fn monitor_rt_compartment_wait(
    desc: Option<Descriptor>,
    flags: u64,
) -> Result<(u64, u64), TwzError> {
}

#[secgate::gatecall]
pub fn monitor_rt_drop_compartment_handle(desc: Descriptor) -> Result<(), TwzError> {}

#[secgate::gatecall]
pub fn monitor_rt_load_library(
    compartment: Option<Descriptor>,
    id: Option<ObjID>,
    name_len: usize,
) -> Result<(Descriptor, usize), TwzError> {
}

#[secgate::gatecall]
pub fn monitor_rt_drop_library_handle(desc: Descriptor) -> Result<(), TwzError> {}

#[secgate::gatecall]
pub fn monitor_rt_object_map(
    id: ObjID,
    flags: twizzler_rt_abi::object::MapFlags,
) -> Result<crate::MappedObjectAddrs, TwzError> {
}

#[secgate::gatecall]
pub fn monitor_rt_object_pair_map(
    id: ObjID,
    flags: twizzler_rt_abi::object::MapFlags,
    id2: ObjID,
    flags2: twizzler_rt_abi::object::MapFlags,
) -> Result<(crate::MappedObjectAddrs, crate::MappedObjectAddrs), TwzError> {
}

/// Map the `n` (id, flags) entries of [ADJACENT_ENTRY_LEN] bytes the caller wrote to its simple
/// buffer into adjacent slots, returning the first. See [object_adjacent_map].
#[secgate::gatecall]
pub fn monitor_rt_object_adjacent_map(n: usize) -> Result<crate::MappedObjectAddrs, TwzError> {}

/// Unmap a slot from [monitor_rt_object_adjacent_map].
#[secgate::gatecall]
pub fn monitor_rt_object_unmap_slot(slot: usize) -> Result<(), TwzError> {}

#[secgate::gatecall]
pub fn monitor_rt_object_unmap(
    id: ObjID,
    flags: twizzler_rt_abi::object::MapFlags,
) -> Result<(), TwzError> {
}

#[secgate::gatecall]
pub fn monitor_rt_get_thread_simple_buffer() -> Result<ObjID, TwzError> {}
#[secgate::gatecall]
pub fn monitor_rt_comp_ctrl(cmd: MonitorCompControlCmd) -> Result<Option<i32>, TwzError> {}
#[secgate::gatecall]
pub fn monitor_rt_stats() -> Result<MonitorStats, TwzError> {}
#[secgate::gatecall]
pub fn monitor_rt_set_nameroot(root: ObjID) -> Result<(), TwzError> {}
#[secgate::gatecall]
pub fn monitor_rt_post_signal(
    comp: Option<ObjID>,
    signal: u64,
    flags: PostSignalFlags,
) -> Result<(), TwzError> {
}

/// Write the instance ID of every compartment the monitor knows about into the caller's
/// per-thread simple buffer, returning how many were written. See [`compartment_ids`].
#[secgate::gatecall]
pub fn monitor_rt_get_compartment_ids() -> Result<usize, TwzError> {}

#[secgate::gatecall]
pub fn monitor_rt_get_state() -> Result<u64, TwzError> {}

#[secgate::gatecall]
pub fn monitor_rt_or_state(bits: u64) -> Result<u64, TwzError> {}

#[secgate::gatecall]
pub fn monitor_rt_wait_state(cur: u64) -> Result<u64, TwzError> {}

#[secgate::gatecall]
pub fn monitor_rt_libname_map(namelen: usize, id: ObjID) -> Result<(), TwzError> {}

#[secgate::gatecall]
pub fn monitor_rt_libname_unmap(namelen: Option<usize>, id: Option<ObjID>) -> Result<(), TwzError> {
}

#[secgate::gatecall]
pub fn monitor_rt_set_controller(comp: ObjID, controller: ObjID) -> Result<(), TwzError> {}

#[secgate::gatecall]
pub fn monitor_rt_lookup_compartment_id(id: ObjID) -> Result<Descriptor, TwzError> {}

/// Look up a symbol by name, searching within the library identified by `lib_desc`
/// (or across all libraries in the caller's compartment if `lib_desc` is `None`).
/// The symbol name (as UTF-8 bytes) must be written to the per-thread simple buffer before
/// calling, and `name_len` must be the number of bytes written.
/// Returns the relocated symbol address (as a `usize`) on success.
#[secgate::gatecall]
pub fn monitor_rt_lookup_symbol(
    lib_desc: Option<Descriptor>,
    name_len: usize,
) -> Result<usize, TwzError> {
}
/// Shared data between the monitor and a compartment runtime. Written to by the monitor, and
/// read-only from the compartment.
#[repr(C)]
pub struct SharedCompConfig {
    /// The security context that this compartment derives from. Read-only, will not be
    /// overwritten.
    pub sctx: ObjID,
    // Pointer to the current TLS template. Read-only by compartment, writable by monitor.
    tls_template: AtomicPtr<TlsTemplateInfo>,
    /// The root library ID for this compartment. May be None if no libraries have been loaded.
    pub root_library_id: Option<LoadedImageId>,
    pub posted_signals: AtomicU64,
    pub loader_config: CompartmentLoaderConfig,
    /// Released-but-still-mapped handles this compartment has published for reclaim.
    ///
    /// The one field written by the *compartment* rather than the monitor. That is only sound
    /// because every monitor write to this struct is field-granular (see `set_tls_template` and
    /// `set_config_controller`): a whole-struct `write_config` after the compartment starts would
    /// copy and rewrite the table non-atomically and lose concurrent publishes.
    pub handle_table: CachedHandleTable,
    /// Where the runtime takes the faults the monitor hands back to it, published by the runtime;
    /// 0 until then, and the monitor ends the compartment on a fault itself.
    pub fault_entry: AtomicUsize,
}

/// State of one [CachedSlot]. The only transitions are EMPTY -> CACHED (publish, by the runtime),
/// CACHED -> CLAIMED_RT (rewarm, by the runtime), CACHED -> CLAIMED_MON (reclaim, by the monitor),
/// and CLAIMED_* -> EMPTY by whoever claimed it.
pub const SLOT_EMPTY: u32 = 0;
pub const SLOT_CACHED: u32 = 1;
pub const SLOT_CLAIMED_RT: u32 = 2;
pub const SLOT_CLAIMED_MON: u32 = 3;

/// Slots per compartment. Matches the reference runtime's `QUEUE_LEN`, which bounds the
/// released-but-cached population that this table exists to expose.
pub const CACHED_SLOTS: usize = 96;

/// One released-but-still-mapped object handle, published by a compartment's runtime so the
/// monitor can reclaim it under memory pressure.
#[repr(C)]
pub struct CachedSlot {
    /// One of the `SLOT_*` constants.
    pub state: AtomicU32,
    /// `MapFlags` bits of the mapping.
    pub flags: AtomicU32,
    /// Cost hint: pages mapped. Reclaim orders by this, because an item count is a bad proxy when
    /// one entry can pin 16 MB and another 4 KB.
    pub pages: AtomicU32,
    /// Monotonic release stamp in milliseconds, for TTL and LRU.
    pub stamp_ms: AtomicU64,
    /// The mapped object, split because ObjID is 128-bit and there is no AtomicU128.
    pub id_lo: AtomicU64,
    pub id_hi: AtomicU64,
    /// Bumped on every publish, so a stale rewarm cannot claim a slot that has since been reused.
    /// Without it: the monitor reclaims slot 5, the runtime publishes a *different* handle into
    /// slot 5, and the first entry's rewarm then steals the second one's slot -- classic ABA, and
    /// the entry it steals is one whose mapping is still live.
    pub gen: AtomicU32,
}

impl CachedSlot {
    pub const fn new() -> Self {
        Self {
            state: AtomicU32::new(SLOT_EMPTY),
            flags: AtomicU32::new(0),
            pages: AtomicU32::new(0),
            stamp_ms: AtomicU64::new(0),
            id_lo: AtomicU64::new(0),
            id_hi: AtomicU64::new(0),
            gen: AtomicU32::new(0),
        }
    }

    pub fn id(&self) -> ObjID {
        let lo = self.id_lo.load(Ordering::Relaxed) as u128;
        let hi = self.id_hi.load(Ordering::Relaxed) as u128;
        ObjID::from((hi << 64) | lo)
    }

    pub fn set_id(&self, id: ObjID) {
        let raw: u128 = id.raw();
        self.id_lo.store(raw as u64, Ordering::Relaxed);
        self.id_hi.store((raw >> 64) as u64, Ordering::Relaxed);
    }
}

/// A compartment's table of released-but-still-mapped handles.
///
/// Laid out at offset 0 of the object named by [SharedCompConfig::handle_table]. Fixed size: the
/// monitor scans it from a reclaim path, where allocating is exactly what must not happen.
#[repr(C)]
pub struct CachedHandleTable {
    pub slots: [CachedSlot; CACHED_SLOTS],
}

impl CachedHandleTable {
    pub const fn new() -> Self {
        Self {
            slots: [const { CachedSlot::new() }; CACHED_SLOTS],
        }
    }

    /// Publish a released handle. Returns the slot index on success, or None if the table is full
    /// -- in which case the caller keeps today's behaviour and unmaps locally.
    ///
    /// The fields are written before the state store, and that store is `Release`, so a claimant
    /// that reads `CACHED` with `Acquire` sees all of them.
    /// Returns the slot index and the generation stamped into it; both are needed to take it back.
    pub fn publish(
        &self,
        id: ObjID,
        flags: u32,
        pages: u32,
        stamp_ms: u64,
    ) -> Option<(usize, u32)> {
        for (i, slot) in self.slots.iter().enumerate() {
            if slot
                .state
                .compare_exchange(
                    SLOT_EMPTY,
                    SLOT_CLAIMED_RT,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                let gen = slot.gen.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                slot.set_id(id);
                slot.flags.store(flags, Ordering::Relaxed);
                slot.pages.store(pages, Ordering::Relaxed);
                slot.stamp_ms.store(stamp_ms, Ordering::Relaxed);
                slot.state.store(SLOT_CACHED, Ordering::Release);
                return Some((i, gen));
            }
        }
        None
    }

    /// Take a published slot back for reuse. `true` if we won it; `false` means the monitor
    /// reclaimed it first and the caller must treat the handle as gone.
    /// The generation check is what makes a stale index harmless. Winning the state CAS on a
    /// reused slot is possible, so the generation is re-checked afterwards and the slot put back
    /// if it does not match -- a monitor claim racing that window simply loses its own CAS and
    /// retries on its next pass.
    pub fn try_reclaim_rt(&self, index: usize, gen: u32) -> bool {
        let Some(slot) = self.slots.get(index) else {
            return false;
        };
        if slot
            .state
            .compare_exchange(
                SLOT_CACHED,
                SLOT_CLAIMED_RT,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return false;
        }
        if slot.gen.load(Ordering::Relaxed) != gen {
            slot.state.store(SLOT_CACHED, Ordering::Release);
            return false;
        }
        slot.state.store(SLOT_EMPTY, Ordering::Release);
        true
    }
}

struct CompConfigFinder {
    config: *const SharedCompConfig,
}

// Safety: the compartment config address is stable over the life of the compartment and doesn't
// change after init.
unsafe impl Sync for CompConfigFinder {}
unsafe impl Send for CompConfigFinder {}

static COMP_CONFIG: OnceLock<CompConfigFinder> = OnceLock::new();

/// Get a reference to this compartment's [SharedCompConfig].
pub fn get_comp_config() -> &'static SharedCompConfig {
    unsafe {
        COMP_CONFIG
            .get_or_init(|| CompConfigFinder {
                config: monitor_rt_get_comp_config().unwrap() as *const _,
            })
            .config
            .as_ref()
            .unwrap()
    }
}

/// Get this compartment's [SharedCompConfig] *only if it is already known*.
///
/// [get_comp_config] resolves the pointer with a cross-compartment gate call on first use. That is
/// fine from ordinary code and unsafe from inside the runtime's object-manager lock, where the
/// gate call re-enters object mapping -- the same shape as the
/// `get_compartment_handle -> HandleMgr::insert -> gc_handles -> twz_rt_gc` cycle that had to be
/// broken. Callers on such a path use this and treat `None` as "not available yet".
pub fn try_get_comp_config() -> Option<&'static SharedCompConfig> {
    COMP_CONFIG
        .get()
        .map(|c| unsafe { c.config.as_ref().unwrap() })
}

/// Tries to set the comp config pointer. May fail, as this can only be set once.
/// The comp config pointer is automatically determined if [get_comp_config] is called
/// without comp config being set, by cross-compartment call into monitor.
pub fn set_comp_config(cfg: &'static SharedCompConfig) -> Result<(), ()> {
    COMP_CONFIG
        .set(CompConfigFinder { config: cfg })
        .map_err(|_| ())
}

/// Information about a monitor-generated TLS template.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TlsTemplateInfo {
    pub gen: u64,
    pub layout: Layout,
    pub alloc_base: NonNull<u8>,
    pub tp_offset: usize,
    pub dtv_offset: usize,
    pub num_dtv_entries: usize,
    pub module_top_offset: usize,
}

// Safety: this type is designed to pass pointers to thread-local memory across boundaries, so we
// assert this is safe.
unsafe impl Send for TlsTemplateInfo {}
unsafe impl Sync for TlsTemplateInfo {}

impl From<TlsRegion> for TlsTemplateInfo {
    fn from(value: TlsRegion) -> Self {
        let offset = |ptr: NonNull<u8>| -> usize {
            unsafe {
                ptr.as_ptr()
                    .byte_offset_from(value.alloc_base.as_ptr())
                    .try_into()
                    .unwrap()
            }
        };
        Self {
            gen: value.gen,
            layout: value.layout,
            alloc_base: value.alloc_base,
            num_dtv_entries: value.num_dtv_entries,
            tp_offset: offset(value.thread_pointer),
            dtv_offset: offset(value.dtv.cast()),
            module_top_offset: offset(value.module_top),
        }
    }
}

impl TlsTemplateInfo {
    /// Initialize a newly allocated memory region with a TLS template and TCB data.
    ///
    /// # Safety
    /// The new pointer must point to a memory region that meets the requirements in self.layout.
    pub unsafe fn init_new_tls_region<T>(&self, new: *mut u8, tcb_data: T) -> *mut Tcb<T> {
        assert!(new.is_aligned_to(self.layout.align()));
        // Step 1: copy the template to the new memory.
        core::ptr::copy_nonoverlapping(self.alloc_base.as_ptr(), new, self.layout.size());

        let tcb = dynlink::tls::tcb_from_thread_pointer::<T>(new.add(self.tp_offset));
        let dtv_ptr = new.add(self.dtv_offset) as *mut *mut u8;
        let dtv = core::slice::from_raw_parts_mut(dtv_ptr, self.num_dtv_entries);

        // Step 2a: "relocate" the pointers inside the DTV. First entry is the gen count, so skip
        // that.
        for entry in dtv.iter_mut().skip(1) {
            let offset = (*entry).byte_offset_from(self.alloc_base.as_ptr());
            *entry = new.byte_offset(offset);
        }

        // Step 2b: DTV[0] holds the TLS generation ID.
        let dtv_0 = dtv_ptr as *mut u64;
        *dtv_0 = self.gen;

        // Step 3: Update the TCB data, including pointer to DTV and self.
        {
            let tcb = tcb.as_mut().unwrap();
            tcb.dtv = dtv_ptr as *const usize;
            tcb.self_ptr = tcb;
            tcb.runtime_data = tcb_data;
        }

        tcb
    }
}

impl SharedCompConfig {
    pub fn new(
        sctx: ObjID,
        tls_template: *mut TlsTemplateInfo,
        loader_config: CompartmentLoaderConfig,
    ) -> Self {
        Self {
            sctx,
            tls_template: AtomicPtr::new(tls_template),
            root_library_id: None,
            posted_signals: AtomicU64::new(0),
            loader_config,
            handle_table: CachedHandleTable::new(),
            fault_entry: AtomicUsize::new(0),
        }
    }

    /// Set the current TLS template for a compartment. Only the monitor can call this.
    pub fn set_tls_template(&self, ptr: *mut TlsTemplateInfo) {
        self.tls_template.store(ptr, Ordering::SeqCst);
    }

    /// Get the current TLS template for the compartment.
    pub fn get_tls_template(&self) -> *const TlsTemplateInfo {
        self.tls_template.load(Ordering::SeqCst)
    }

    pub fn read_posted_signals(&self) -> u64 {
        self.posted_signals.swap(0, Ordering::SeqCst)
    }

    pub fn peek_posted_signals(&self) -> u64 {
        self.posted_signals.load(Ordering::SeqCst)
    }

    pub fn post_signal(&self, signal: u64) {
        self.posted_signals.fetch_or(1 << signal, Ordering::SeqCst);
        let _ = sys_thread_sync(
            &mut [ThreadSync::new_wake(ThreadSyncWake::new(
                ThreadSyncReference::Virtual(&self.posted_signals),
                usize::MAX,
            ))],
            None,
        );
    }
}

/// Contains information about a library loaded into the address space.
#[derive(Debug)]
pub struct LibraryInfo<'a> {
    /// The library's name
    pub name: String,
    /// The compartment of the library
    pub compartment_id: ObjID,
    /// The object ID that the library was loaded from
    pub objid: ObjID,
    /// The start address of range the library was loaded to
    pub start: *const u8,
    /// Length of range library was loaded to
    pub len: usize,
    /// The DlPhdrInfo for this library
    pub dl_info: DlPhdrInfo,
    /// The link_map structure for this library
    pub link_map: LinkMap,
    /// The slot of the library text.
    pub slot: usize,
    _pd: PhantomData<&'a ()>,
    internal_name: Vec<u8>,
}

impl<'a> LibraryInfo<'a> {
    pub fn from_raw(raw: LibraryInfoRaw) -> Self {
        let name = lazy_sb::read_bytes_from_sb(raw.name_len);
        let mut this = Self {
            name: lazy_sb::read_string_from_sb(raw.name_len),
            compartment_id: raw.compartment_id,
            objid: raw.objid,
            start: raw.start,
            len: raw.len,
            dl_info: raw.dl_info,
            slot: raw.slot,
            _pd: PhantomData,
            internal_name: name,
            link_map: raw.link_map,
        };
        this.dl_info.name = this.internal_name.as_ptr().cast();
        this
    }
}

/// A handle to a loaded library. On drop, the library may unload.
#[derive(Debug)]
pub struct LibraryHandle {
    desc: Descriptor,
}

impl LibraryHandle {
    /// Get the library info, or `None` if the monitor cannot describe this library.
    ///
    /// Use this, not [`Self::info`], on anything reachable from `dl_iterate_phdr`: that runs on
    /// every unwind, so a panic here is a panic *inside* the panic path and aborts with the
    /// original message lost. The monitor answers `Internal` for a library it can no longer find
    /// in the dynlink graph, and for one whose program headers it cannot locate.
    pub fn try_info(&self) -> Option<LibraryInfo<'_>> {
        Some(LibraryInfo::from_raw(
            monitor_rt_get_library_info(self.desc).ok()?,
        ))
    }

    /// Get the library info.
    pub fn info(&self) -> LibraryInfo<'_> {
        LibraryInfo::from_raw(monitor_rt_get_library_info(self.desc).unwrap())
    }

    /// Get the descriptor for this handle.
    pub fn desc(&self) -> Descriptor {
        self.desc
    }

    pub fn into_raw(self) -> Descriptor {
        let desc = self.desc;
        core::mem::forget(self);
        desc
    }
}

/// A builder-type for loading libraries.
pub struct LibraryLoader<'a> {
    id: Option<ObjID>,
    name: String,
    comp: Option<&'a CompartmentHandle>,
}

impl<'a> LibraryLoader<'a> {
    /// Make a new LibraryLoader.
    pub fn new(name: impl ToString, id: Option<ObjID>) -> Self {
        Self {
            name: name.to_string(),
            id,
            comp: None,
        }
    }

    /// Load the library in the given compartment.
    pub fn in_compartment(&'a mut self, comp: &'a CompartmentHandle) -> &'a mut Self {
        self.comp = Some(comp);
        self
    }

    /// Load the library.
    pub fn load(&self) -> Result<LibraryHandle, TwzError> {
        let len = lazy_sb::write_bytes_to_sb(self.name.as_bytes());
        let (desc, ctor_len): (Descriptor, usize) =
            monitor_rt_load_library(self.comp.map(|comp| comp.desc).flatten(), self.id, len)?;

        // Call ctors.
        let ctors = lazy_sb::read_bytes_from_sb(ctor_len);
        let ctor_slice = unsafe {
            core::slice::from_raw_parts(
                ctors.as_ptr().cast::<ctor_set>(),
                ctor_len / core::mem::size_of::<ctor_set>(),
            )
        };
        for ctor in ctor_slice {
            unsafe {
                // A library without `.init_array` reports a null pointer, which
                // `from_raw_parts` rejects even at length zero.
                if !ctor.init_array.is_null() {
                    let init_array =
                        core::slice::from_raw_parts(ctor.init_array, ctor.init_array_len);
                    for func in init_array {
                        if let Some(f) = func {
                            f();
                        }
                    }
                }
                if let Some(f) = ctor.legacy_init {
                    f();
                }
            }
        }

        Ok(LibraryHandle { desc })
    }
}

/// A compartment handle. On drop, the compartment may be unloaded.
pub struct CompartmentHandle {
    desc: Option<Descriptor>,
}

impl CompartmentHandle {
    /// Get the compartment info.
    pub fn info(&self) -> Result<CompartmentInfo<'_>, TwzError> {
        Ok(CompartmentInfo::from_raw(monitor_rt_get_compartment_info(
            self.desc,
        )?))
    }

    /// Get the descriptor for this handle, or None if the handle refers to the current compartment.
    pub fn desc(&self) -> Option<Descriptor> {
        self.desc
    }

    pub unsafe fn dynamic_gate<A: Tuple + Crossing + Copy, R: Crossing + Copy>(
        &self,
        name: &str,
    ) -> Result<DynamicSecGate<'_, A, R>, TwzError> {
        let address = match InlineName::new(name) {
            Some(inline) => monitor_rt_compartment_dynamic_gate_inline(self.desc, inline)?,
            None => {
                let name_len = lazy_sb::write_bytes_to_sb(name.as_bytes());
                monitor_rt_compartment_dynamic_gate(self.desc, name_len)?
            }
        };
        Ok(DynamicSecGate::new(address))
    }

    pub fn signal(&self, sig: u64) -> Result<(), TwzError> {
        let target = self.info()?.id;
        monitor_rt_post_signal(Some(target), sig, PostSignalFlags::empty())
    }
}

/// A builder-type for loading compartments.
pub struct CompartmentLoader {
    name: String,
    root_object: ObjID,
    args: Vec<String>,
    env: Option<Vec<String>>,
    flags: NewCompartmentFlags,
    config: CompartmentLoaderConfig,
    _fd_spec: Vec<binding_info>,
    _initial_cwd: Vec<u8>,
}

/// Read the loading compartment's working directory, to hand to the compartment it is loading.
///
/// The default is "inherit", which is what every caller wants and what the environment variable
/// used to provide; [`CompartmentLoader::with_initial_cwd`] overrides it. An error here means
/// this compartment has no working directory of its own to pass on (the monitor, or anything
/// running before the namer), and the new compartment starts at the root.
fn load_cwd_from_runtime() -> Vec<u8> {
    let mut v = vec![0u8; 256];
    loop {
        match twizzler_rt_abi::fd::twz_rt_get_nameroot(
            twizzler_rt_abi::fd::NameRoot::Current,
            &mut v,
        ) {
            Ok(len) if len < v.len() => {
                v.truncate(len);
                return v;
            }
            // Filled the buffer exactly: the path may have been truncated, so grow and re-ask.
            Ok(_) => {
                let bigger = v.len() * 2;
                if bigger > 4096 {
                    return Vec::new();
                }
                v.resize(bigger, 0);
            }
            Err(_) => return Vec::new(),
        }
    }
}

fn load_fd_specs_from_runtime() -> Vec<binding_info> {
    let mut v = vec![binding_info::default(); 8];
    loop {
        let len =
            unsafe { twizzler_rt_abi::bindings::twz_rt_fd_read_binds(v.as_mut_ptr(), v.len()) };
        if len == v.len() {
            v.extend_from_slice(&[binding_info::default(); 8]);
        } else {
            v.truncate(len);
            break;
        }
    }
    // A close-on-exec descriptor is by definition not inherited. `read_binds` reports every open
    // descriptor and leaves this policy to whoever is building a child.
    v.retain(|b| !twizzler_rt_abi::fd::twz_rt_fd_get_cloexec(b.fd).unwrap_or(false));
    v
}

/// The first PTY client among the fd bindings, if any -- the terminal the child is being put on.
fn pty_client_bind(config: &CompartmentLoaderConfig) -> Option<ObjID> {
    if config.fd_spec.is_null() || config.fd_spec_len == 0 {
        return None;
    }
    config.fd_spec().iter().find_map(|b| {
        if b.kind != twizzler_rt_abi::bindings::open_kind_OpenKind_PtyClient
            || (b.bind_len as usize) < core::mem::size_of::<u128>()
        {
            return None;
        }
        Some(ObjID::new(unsafe {
            (b.bind_data.as_ptr() as *const u128).read_unaligned()
        }))
    })
}

impl CompartmentLoader {
    /// Make a new compartment loader.
    pub fn new(
        compname: impl ToString,
        exename: impl ToString,
        root_object: ObjID,
        flags: NewCompartmentFlags,
    ) -> Self {
        let mut config = CompartmentLoaderConfig::default();
        let fd_spec = load_fd_specs_from_runtime();
        config.with_fd_spec(&fd_spec);
        // Inherit by default, the way fd bindings already do.
        let initial_cwd = load_cwd_from_runtime();
        if !initial_cwd.is_empty() {
            config.with_initial_cwd(&initial_cwd);
        }
        Self {
            name: format!("{}::{}", compname.to_string(), exename.to_string()),
            flags,
            env: None,
            args: vec![],
            config,
            root_object,
            _fd_spec: fd_spec,
            _initial_cwd: initial_cwd,
        }
    }

    /// Start the new compartment somewhere other than where this one is.
    pub fn with_initial_cwd<'a>(&'a mut self, cwd: &'a [u8]) -> &'a mut Self {
        self.config.with_initial_cwd(cwd);
        self
    }

    /// Hand the new compartment a bequest to collect: the naming server is holding a root and
    /// working namespace for it. Takes precedence over any path set with `with_initial_cwd`.
    pub fn with_initial_cwd_token(&mut self, token: u64) -> &mut Self {
        self.config.with_initial_cwd_token(token);
        self
    }

    pub fn with_controller(&mut self, con: ControllerOption) -> &mut Self {
        self.config.controller = con;
        self
    }

    pub fn with_fd_specs<'a>(&'a mut self, spec: &'a [binding_info]) -> &'a mut Self {
        self.config.with_fd_spec(spec);
        self
    }

    /// Append args to this compartment.
    pub fn args<S: ToString>(&mut self, args: impl IntoIterator<Item = S>) -> &mut Self {
        for arg in args.into_iter() {
            self.args.push(arg.to_string())
        }
        self
    }

    /// Set the environment for the compartment
    pub fn env<S: ToString>(&mut self, env: impl IntoIterator<Item = S>) -> &mut Self {
        self.env = Some(env.into_iter().map(|s| s.to_string()).collect());
        self
    }

    /// Load the compartment.
    pub fn load(&self) -> Result<CompartmentHandle, TwzError> {
        fn get_current_env() -> Vec<String> {
            std::env::vars()
                .map(|(var, val)| format!("{}={}", var, val))
                .collect()
        }
        let name_len = self.name.as_bytes().len();
        let args_len = self
            .args
            .iter()
            .fold(0, |acc, arg| acc + arg.as_bytes().len() + 1);
        let env = self.env.clone().unwrap_or_else(|| get_current_env());
        let envs_len = env
            .iter()
            .fold(0, |acc, arg| acc + arg.as_bytes().len() + 1);
        let mut bytes = self.name.as_bytes().to_vec();
        for arg in &self.args {
            bytes.extend_from_slice(arg.as_bytes());
            bytes.push(0);
        }
        for env in env {
            bytes.extend_from_slice(env.as_bytes());
            bytes.push(0);
        }
        let len = lazy_sb::write_bytes_to_sb(&bytes);
        if len < envs_len + args_len + name_len {
            return Err(ArgumentError::InvalidArgument.into());
        }
        // A session leader spawning through interfaces with no controller knob (sshd via
        // std::process::Command) still yields controlled children: the terminal is named by the
        // PTY client it binds into them. Explicit `Object`/`NoController` wins.
        let mut config = self.config;
        if matches!(config.controller, ControllerOption::Inherit) {
            if let Some(id) = pty_client_bind(&config) {
                config.controller = ControllerOption::Object(id);
            }
        }
        let desc = monitor_rt_load_compartment(
            self.root_object,
            name_len as u64,
            args_len as u64,
            envs_len as u64,
            self.flags.bits(),
            (&config as *const _) as usize as u64,
        )?;
        Ok(CompartmentHandle { desc: Some(desc) })
    }
}

impl Handle for CompartmentHandle {
    type OpenError = TwzError;

    type OpenInfo = ObjID;

    fn open(info: Self::OpenInfo) -> Result<Self, Self::OpenError>
    where
        Self: Sized,
    {
        let desc = monitor_rt_get_compartment_handle(info)?;
        Ok(CompartmentHandle { desc: Some(desc) })
    }

    fn release(&mut self) {
        if let Some(desc) = self.desc {
            let _ = monitor_rt_drop_compartment_handle(desc);
        }
    }
}

impl Drop for CompartmentHandle {
    fn drop(&mut self) {
        self.release();
    }
}

impl Handle for LibraryHandle {
    type OpenError = TwzError;

    type OpenInfo = (Option<Descriptor>, usize);

    fn open(info: Self::OpenInfo) -> Result<Self, Self::OpenError>
    where
        Self: Sized,
    {
        let desc = monitor_rt_get_library_handle(info.0, info.1)?;
        Ok(LibraryHandle { desc })
    }

    fn release(&mut self) {
        let _ = monitor_rt_drop_library_handle(self.desc);
    }
}

impl Drop for LibraryHandle {
    fn drop(&mut self) {
        self.release()
    }
}

/// Information about a compartment.
#[derive(Clone, Debug)]
pub struct CompartmentInfo<'a> {
    /// The name of the compartment.
    pub name: String,
    /// The instance ID.
    pub id: ObjID,
    /// The security context.
    pub sctx: ObjID,
    /// The compartment flags and status.
    pub flags: CompartmentFlags,
    /// Number of libraries
    pub nr_libs: usize,
    /// Exit code of the main thread (valid when EXITED flag is set).
    pub exit_code: u64,
    _pd: PhantomData<&'a ()>,
}

impl<'a> CompartmentInfo<'a> {
    fn from_raw(raw: CompartmentInfoRaw) -> Self {
        Self {
            name: lazy_sb::read_string_from_sb(raw.name_len),
            id: raw.id,
            sctx: raw.sctx,
            flags: CompartmentFlags::from_bits_truncate(raw.flags),
            nr_libs: raw.nr_libs,
            exit_code: raw.exit_code,
            _pd: PhantomData,
        }
    }
}

impl CompartmentHandle {
    /// Get a handle to the current compartment.
    pub fn current() -> Self {
        Self { desc: None }
    }

    /// Lookup a compartment by name.
    pub fn lookup(name: impl AsRef<str>) -> Result<Self, TwzError> {
        let name = name.as_ref();
        let desc = match InlineName::new(name) {
            Some(inline) => monitor_rt_lookup_compartment_inline(inline)?,
            None => monitor_rt_lookup_compartment(lazy_sb::write_bytes_to_sb(name.as_bytes()))?,
        };
        Ok(Self { desc: Some(desc) })
    }

    /// Lookup a compartment by ID.
    pub fn lookup_id(name: ObjID) -> Result<Self, TwzError> {
        Ok(Self {
            desc: Some(monitor_rt_lookup_compartment_id(name)?),
        })
    }

    /// Get an iterator over this compartment's dependencies.
    pub fn deps(&self) -> CompartmentDepsIter<'_> {
        CompartmentDepsIter::new(self)
    }

    /// Get the root library for this compartment.
    pub fn root(&self) -> LibraryHandle {
        self.libs().next().unwrap()
    }

    /// Get an iterator over the libraries for this compartment.
    pub fn libs(&self) -> LibraryIter<'_> {
        LibraryIter::new(self)
    }

    /// Get an iterator over the libraries for this compartment.
    pub fn threads(&self) -> CompartmentThreadsIter<'_> {
        CompartmentThreadsIter::new(self)
    }

    pub fn wait(&self, flags: CompartmentFlags) -> CompartmentFlags {
        // TODO
        let (flags, _signals) = monitor_rt_compartment_wait(self.desc(), flags.bits()).unwrap();
        CompartmentFlags::from_bits_truncate(flags)
    }
}

/// An iterator over libraries in a compartment.
pub struct LibraryIter<'a> {
    n: usize,
    comp: &'a CompartmentHandle,
}

impl<'a> LibraryIter<'a> {
    fn new(comp: &'a CompartmentHandle) -> Self {
        Self { n: 0, comp }
    }
}

impl<'a> Iterator for LibraryIter<'a> {
    type Item = LibraryHandle;

    fn next(&mut self) -> Option<Self::Item> {
        let handle = LibraryHandle::open((self.comp.desc, self.n)).ok();
        if handle.is_some() {
            self.n += 1;
        }
        handle
    }
}

/// An iterator over a compartment's dependencies.
pub struct CompartmentDepsIter<'a> {
    n: usize,
    comp: &'a CompartmentHandle,
}

impl<'a> CompartmentDepsIter<'a> {
    fn new(comp: &'a CompartmentHandle) -> Self {
        Self { n: 0, comp }
    }
}

impl<'a> Iterator for CompartmentDepsIter<'a> {
    type Item = CompartmentHandle;

    fn next(&mut self) -> Option<Self::Item> {
        let desc = monitor_rt_get_compartment_deps(self.comp.desc, self.n).ok()?;
        self.n += 1;
        Some(CompartmentHandle { desc: Some(desc) })
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        self.n += n;
        self.next()
    }
}

/// An iterator over a compartment's threads.
pub struct CompartmentThreadsIter<'a> {
    n: usize,
    comp: &'a CompartmentHandle,
}

impl<'a> CompartmentThreadsIter<'a> {
    fn new(comp: &'a CompartmentHandle) -> Self {
        Self { n: 0, comp }
    }
}

impl<'a> Iterator for CompartmentThreadsIter<'a> {
    type Item = ThreadInfo;

    fn next(&mut self) -> Option<Self::Item> {
        let info = monitor_rt_get_compartment_thread(self.comp.desc, self.n).ok()?;
        self.n += 1;
        Some(info)
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        self.n += n;
        self.next()
    }
}

bitflags::bitflags! {
    /// Compartment state flags.
    #[derive(Clone, Debug, Copy, PartialEq, PartialOrd, Ord, Eq, Hash)]
    pub struct CompartmentFlags : u64 {
        /// Compartment is ready (loaded, reloacated, runtime started and ctors run).
        const READY = 0x1;
        /// Compartment is a binary, not a library.
        const IS_BINARY = 0x2;
        /// Compartment runtime thread may exit.
        const THREAD_CAN_EXIT = 0x4;
        /// Compartment thread has been started once.
        const STARTED = 0x8;
        /// Compartment destructors have run.
        const DESTRUCTED = 0x10;
        /// Compartment thread has exited.
        const EXITED = 0x20;
    }
}

bitflags::bitflags! {
    /// Global system state, shared by every compartment. Read with [`monitor_state`], set with
    /// [`monitor_state_or`], and watched with [`monitor_state_wait`].
    #[derive(Clone, Debug, Copy, PartialEq, PartialOrd, Ord, Eq, Hash)]
    pub struct MonitorState : u64 {
        /// The system is running a single user session.
        const SINGLE_USER = 0x1;
        /// Init has finished starting the system servers.
        const RUNNING = 0x2;
        /// Something the system needs failed to start, or died.
        const DEGRADED = 0x4;
        /// The system is up: all services started and usable.
        const UP = 0x8;
        /// A shutdown has been requested. Init acts on this.
        const SHUTDOWN = 0x10;
    }
}

/// Snapshot the instance IDs of every compartment the monitor currently knows about.
///
/// A snapshot, not an iterator: the set changes as compartments start and exit, and an
/// index-based `nth` walk over it would skip or repeat entries when it did.
/// Bytes per object in the [monitor_rt_object_adjacent_map] request: id, then map flags.
pub const ADJACENT_ENTRY_LEN: usize = size_of::<u128>() + size_of::<u32>();

/// Map `objs` into adjacent slots, in order, returning the first slot. All or nothing.
pub fn object_adjacent_map(
    objs: &[(ObjID, twizzler_rt_abi::object::MapFlags)],
) -> Result<usize, TwzError> {
    let bytes: Vec<u8> = objs
        .iter()
        .flat_map(|(id, flags)| {
            id.raw()
                .to_ne_bytes()
                .into_iter()
                .chain(flags.bits().to_ne_bytes())
        })
        .collect();
    if lazy_sb::write_bytes_to_sb(&bytes) != bytes.len() {
        return Err(TwzError::INVALID_ARGUMENT);
    }
    monitor_rt_object_adjacent_map(objs.len()).map(|addrs| addrs.slot)
}

pub fn compartment_ids() -> Result<Vec<ObjID>, TwzError> {
    const ID_LEN: usize = size_of::<u128>();
    let count = monitor_rt_get_compartment_ids()?;
    let bytes = lazy_sb::read_bytes_from_sb(count * ID_LEN);
    Ok(bytes
        .chunks_exact(ID_LEN)
        .map(|c| ObjID::new(u128::from_ne_bytes(c.try_into().unwrap())))
        .collect())
}

/// Read the global monitor state.
///
/// Bits this build does not know about are retained, not dropped: the monitor compares the whole
/// word, so a truncated value handed back to [`monitor_state_wait`] would never match and the wait
/// would return immediately, forever.
pub fn monitor_state() -> Result<MonitorState, TwzError> {
    Ok(MonitorState::from_bits_retain(monitor_rt_get_state()?))
}

/// Or `bits` into the global monitor state, returning the new state.
pub fn monitor_state_or(bits: MonitorState) -> Result<MonitorState, TwzError> {
    Ok(MonitorState::from_bits_retain(monitor_rt_or_state(
        bits.bits(),
    )?))
}

/// Block until the global monitor state differs from `cur`, then return it.
pub fn monitor_state_wait(cur: MonitorState) -> Result<MonitorState, TwzError> {
    Ok(MonitorState::from_bits_retain(monitor_rt_wait_state(
        cur.bits(),
    )?))
}

/// Contains raw mapping addresses, for use when translating to object handles for the runtime.
#[derive(Copy, Clone, PartialEq, PartialOrd, Ord, Eq, Debug)]
pub struct MappedObjectAddrs {
    pub slot: usize,
    pub start: usize,
    pub meta: usize,
}

impl MappedObjectAddrs {
    pub fn new(slot: usize) -> Self {
        Self {
            start: slot * MAX_SIZE,
            meta: (slot + 1) * MAX_SIZE - NULLPAGE_SIZE,
            slot,
        }
    }
}

/// Get stats from the monitor
pub fn stats() -> Option<MonitorStats> {
    monitor_rt_stats().ok()
}

mod lazy_sb {
    //! A per-thread per-compartment simple buffer used for transferring strings between
    //! compartments and the monitor. This is necessary because the monitor runs at too low of a
    //! level for us to use nice shared memory techniques. This is simpler and more secure.
    use std::cell::{OnceCell, RefCell};

    use secgate::util::SimpleBuffer;
    use twizzler_rt_abi::object::MapFlags;

    struct LazyThreadSimpleBuffer {
        sb: OnceCell<SimpleBuffer>,
    }

    impl LazyThreadSimpleBuffer {
        const fn new() -> Self {
            Self {
                sb: OnceCell::new(),
            }
        }

        fn init() -> SimpleBuffer {
            let id = super::monitor_rt_get_thread_simple_buffer()
                .expect("failed to get per-thread monitor simple buffer");
            let oh =
                twizzler_rt_abi::object::twz_rt_map_object(id, MapFlags::READ | MapFlags::WRITE)
                    .unwrap();
            SimpleBuffer::new(oh)
        }

        fn read(&mut self, buf: &mut [u8]) -> usize {
            let sb = self.sb.get_or_init(|| Self::init());
            sb.read(buf)
        }

        fn write(&mut self, buf: &[u8]) -> usize {
            if self.sb.get().is_none() {
                // Unwrap-Ok: we know it's empty.
                self.sb.set(Self::init()).unwrap();
            }
            let sb = self.sb.get_mut().unwrap();
            let r = sb.write(buf);
            r
        }
    }

    #[thread_local]
    static LAZY_SB: RefCell<LazyThreadSimpleBuffer> = RefCell::new(LazyThreadSimpleBuffer::new());

    pub(super) fn read_string_from_sb(len: usize) -> String {
        let mut buf = vec![0u8; len];
        let len = LAZY_SB.borrow_mut().read(&mut buf);
        String::from_utf8_lossy(&buf[0..len]).to_string()
    }

    pub(super) fn read_bytes_from_sb(len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        let len = LAZY_SB.borrow_mut().read(&mut buf);
        buf.truncate(len);
        buf
    }

    pub(super) fn write_bytes_to_sb(buf: &[u8]) -> usize {
        LAZY_SB.borrow_mut().write(buf)
    }
}

pub const THREAD_STARTED: u32 = 1;
#[repr(C)]
pub struct RuntimeThreadControl {
    pub id: UnsafeCell<u32>,
    pub did_exit: UnsafeCell<u32>,
    // Need to keep a lock for the ID, though we don't expect to use it much.
    pub internal_lock: AtomicU32,
    pub flags: AtomicU32,
    pub stack_canary: u64,
    /// Reserved for mlibc: `Tcb<RuntimeThreadControl>` deliberately overlays mlibc's `Tcb`
    /// (tcb.hpp), and this is the continuation past `stackCanary` -- `cancelBits` through
    /// `guardSize` live in here (`stackSize`/`stackAddr` are words 9/10). Initialized by
    /// `__mlibc_init_tcb`; the runtime never writes it. NOTE: mlibc's `stackSize`/`stackAddr`
    /// therefore stay ZERO on twz-rt threads, so any mlibc path reading them (e.g.
    /// `pthread_getattr_np`, currently not compiled for twizzler) would report a zero stack
    /// base -- which callers like stacker's unix backend read as "infinite stack". Populate
    /// these at spawn before ever enabling such a path; stack bounds are available honestly via
    /// `twz_rt_get_stack_bounds` instead.
    pub libc_data: [u64; 12],
}

// Exactly mlibc's `Tcb`: on aarch64 the thread pointer is 16 bytes before its end, and the first
// TLS block follows, so nothing may extend past it.
const _: () = assert!(core::mem::size_of::<Tcb<RuntimeThreadControl>>() == 144);

impl Default for RuntimeThreadControl {
    fn default() -> Self {
        Self::new(0)
    }
}

impl RuntimeThreadControl {
    pub const fn new(id: u32) -> Self {
        Self {
            internal_lock: AtomicU32::new(0),
            flags: AtomicU32::new(0),
            id: UnsafeCell::new(id),
            did_exit: UnsafeCell::new(0),
            stack_canary: 0,
            libc_data: [0; 12],
        }
    }

    fn write_lock(&self) {
        loop {
            let old = self.internal_lock.fetch_or(1, Ordering::Acquire);
            if old == 0 {
                break;
            }
        }
    }

    fn write_unlock(&self) {
        self.internal_lock.fetch_and(!1, Ordering::Release);
    }

    fn read_lock(&self) {
        loop {
            let old = self.internal_lock.fetch_add(2, Ordering::Acquire);
            // If this happens, something has gone very wrong.
            if old > i32::MAX as u32 {
                twizzler_rt_abi::core::twz_rt_abort();
            }
            if old & 1 == 0 {
                break;
            }
        }
    }

    fn read_unlock(&self) {
        self.internal_lock.fetch_sub(2, Ordering::Release);
    }

    pub fn set_id(&self, id: u32) {
        self.write_lock();
        unsafe {
            *self.id.get().as_mut().unwrap() = id;
        }
        self.write_unlock();
    }

    pub fn id(&self) -> u32 {
        self.read_lock();
        let id = unsafe { *self.id.get().as_ref().unwrap() };
        self.read_unlock();
        id
    }
}

pub fn post_signal(
    target: Option<ObjID>,
    signal: u64,
    flags: PostSignalFlags,
) -> Result<(), TwzError> {
    monitor_rt_post_signal(target, signal, flags)
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct MonitorStats {
    pub space: SpaceStats,
    pub thread_mgr: ThreadMgrStats,
    pub comp_mgr: CompartmentMgrStats,
    pub handles: HandleStats,
    pub dynlink: DynlinkStats,
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct SpaceStats {
    pub mapped: usize,
    pub active: usize,
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct ThreadMgrStats {
    pub nr_threads: usize,
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct CompartmentMgrStats {
    pub nr_compartments: usize,
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct HandleStats {
    pub nr_comp_handles: usize,
    pub nr_lib_handles: usize,
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct DynlinkStats {
    pub nr_libs: usize,
    pub nr_comps: usize,
}

#[derive(Debug, Copy, Clone)]
#[repr(C)]
#[allow(dead_code)]
pub enum MonitorCompControlCmd {
    RuntimeReady,
    RuntimePostMain,
    /// Process-exit the calling compartment with this code: every thread of the compartment is
    /// force-exited, and the code overrides the main thread's own exit code (a force-exited
    /// thread reports 101, not the code the exiting thread asked for).
    Exit(i32),
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct LibraryInfoRaw {
    pub name_len: usize,
    pub compartment_id: ObjID,
    pub objid: ObjID,
    pub slot: usize,
    pub start: *const u8,
    pub len: usize,
    pub dl_info: DlPhdrInfo,
    pub link_map: LinkMap,
    pub desc: Descriptor,
}

unsafe impl Crossing for LibraryInfoRaw {}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CompartmentInfoRaw {
    pub name_len: usize,
    pub id: ObjID,
    pub sctx: ObjID,
    pub flags: u64,
    pub nr_libs: usize,
    /// Exit code of the compartment's main thread (valid when EXITED flag is set).
    pub exit_code: u64,
}

#[derive(Debug, Clone, PartialEq, PartialOrd, Ord, Eq, Hash, Copy)]
#[repr(C)]
pub struct ThreadInfo {
    pub repr_id: ObjID,
}

/// Reserved instance ID for the security monitor.
pub const MONITOR_INSTANCE_ID: ObjID = ObjID::new(0);

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct PostSignalFlags : u32 {
        const GROUP = 1;
        const CONTROLLER = 2;
    }
}

#[repr(C)]
#[derive(Default, Copy, Clone, Debug)]
#[allow(dead_code)]
pub enum ControllerOption {
    #[default]
    Inherit,
    NoController,
    Object(ObjID),
}

#[repr(C)]
#[derive(Default, Copy, Clone, Debug)]
#[allow(dead_code)]
pub struct CompartmentLoaderConfig {
    /// Sent to the monitor as written, except that `load` resolves `Inherit` to the PTY client
    /// among the child's fd bindings, if any. The monitor resolves what remains, and the copy it
    /// publishes to the new compartment always carries `Object`/`NoController`. The controller
    /// object doubles as the controlling terminal: `/dev/tty` opens it.
    pub controller: ControllerOption,
    pub fd_spec: *const binding_info,
    pub fd_spec_len: usize,
    /// The working directory the new compartment starts in, as a path.
    ///
    /// Points into the *loading* compartment's memory when the config is handed to the monitor;
    /// the monitor copies the bytes into the new compartment's own memory and rewrites this to
    /// point there (exactly as it does for `fd_spec`). Null means "start at the root".
    ///
    /// This used to travel as `TWZ_RT_INITIAL_DIR` in the child's environment, which made the
    /// value visible to the program, inherited wholesale by anything it went on to spawn, and
    /// stale for any spawn path that did not overwrite it.
    pub initial_cwd: *const u8,
    pub initial_cwd_len: usize,
    /// A bequest token: the naming server is holding the loading compartment's root and working
    /// namespace for this one to collect. Zero means none.
    ///
    /// This is how *inheriting* a working directory travels, as opposed to being sent to a
    /// particular one. `initial_cwd` above is a name, and a name cannot carry what the child
    /// needs: it loses identity if the directory is renamed between the spawn and the child's
    /// first instruction, and an ObjID instead would lose the parent chain, leaving the child's
    /// `getcwd` reporting `/`. The token names live server state that has both. `initial_cwd` is
    /// left for the case where a caller asks for a *different* directory, which genuinely is a
    /// name.
    pub initial_cwd_token: u64,
}

impl CompartmentLoaderConfig {
    #[allow(dead_code)]
    pub fn with_controller(&mut self, controller: ControllerOption) -> &mut Self {
        self.controller = controller;
        self
    }

    #[allow(dead_code)]
    pub fn with_fd_spec<'a>(&'a mut self, spec: &'a [binding_info]) -> &'a mut Self {
        self.fd_spec = spec.as_ptr();
        self.fd_spec_len = spec.len();
        self
    }

    #[allow(dead_code)]
    pub fn fd_spec(&self) -> &[binding_info] {
        unsafe { core::slice::from_raw_parts(self.fd_spec, self.fd_spec_len) }
    }

    #[allow(dead_code)]
    pub fn with_initial_cwd<'a>(&'a mut self, cwd: &'a [u8]) -> &'a mut Self {
        self.initial_cwd = cwd.as_ptr();
        self.initial_cwd_len = cwd.len();
        self
    }

    #[allow(dead_code)]
    pub fn with_initial_cwd_token(&mut self, token: u64) -> &mut Self {
        self.initial_cwd_token = token;
        self
    }

    /// The working directory the compartment should start in, or `None` for the root.
    pub fn initial_cwd(&self) -> Option<&[u8]> {
        if self.initial_cwd.is_null() || self.initial_cwd_len == 0 {
            return None;
        }
        Some(unsafe { core::slice::from_raw_parts(self.initial_cwd, self.initial_cwd_len) })
    }
}

pub fn libname_map(name: &str, id: ObjID) -> Result<(), TwzError> {
    let namelen = lazy_sb::write_bytes_to_sb(name.as_bytes());
    monitor_rt_libname_map(namelen, id)
}

pub fn libname_unmap(name: Option<&str>, id: Option<ObjID>) -> Result<(), TwzError> {
    let namelen = name.map(|name| lazy_sb::write_bytes_to_sb(name.as_bytes()));
    monitor_rt_libname_unmap(namelen, id)
}

/// Look up a library by name in the caller's compartment. Returns a library handle descriptor.
pub fn lookup_library_by_name(name: &str) -> Result<secgate::util::Descriptor, TwzError> {
    LibraryHandle::open((None, lazy_sb::write_bytes_to_sb(name.as_bytes())))
        .map(|handle| handle.desc())
}

/// Look up a symbol by name. If `lib_desc` is `None`, searches across all libraries in the
/// caller's compartment (RTLD_DEFAULT semantics). Returns the relocated symbol address.
pub fn lookup_symbol_by_name(
    lib_desc: Option<secgate::util::Descriptor>,
    name: &str,
) -> Result<usize, TwzError> {
    let name_len = lazy_sb::write_bytes_to_sb(name.as_bytes());
    monitor_rt_lookup_symbol(lib_desc, name_len)
}
