//! Implements the core runtime functions.

use core::mem::MaybeUninit;
use std::{
    cell::Cell,
    collections::BTreeMap,
    ffi::{c_char, c_void, CStr, CString},
    path::Path,
    sync::{atomic::Ordering, Mutex, OnceLock},
};

use dynlink::context::runtime::RuntimeInitInfo;
use monitor_api::{RuntimeThreadControl, SharedCompConfig};
use tracing::Level;
use twizzler_abi::{
    syscall::{sys_get_random, GetRandomFlags},
    upcall::{UpcallFlags, UpcallInfo, UpcallMode, UpcallOptions, UpcallTarget},
};
use twizzler_rt_abi::{
    core::{
        auxv, BasicAux, BasicReturn, CompartmentInitInfo, CtorSet, ExitCode, RuntimeInfo,
        RUNTIME_INIT_COMP, RUNTIME_INIT_MONITOR,
    },
    info::{MemoryInfo, SystemInfo},
    time::Monotonicity,
};

use super::{slot::mark_slot_reserved, thread::TLS_GEN_MGR, ReferenceRuntime};
use crate::{
    preinit::{preinit_abort, preinit_unwrap},
    preinit_println,
    runtime::{thread::libc_init_tcb, RuntimeState},
    OUR_RUNTIME,
};

#[derive(Copy, Clone)]
struct PtrToInfo(*mut c_void);
unsafe impl Send for PtrToInfo {}
unsafe impl Sync for PtrToInfo {}
static MON_RTINFO: OnceLock<Option<PtrToInfo>> = OnceLock::new();

fn search_envs_enabled(envp: *mut *mut c_char, name: &str) -> bool {
    unsafe {
        let mut env = envp;
        while !env.is_null() && !(*env).is_null() {
            let s = std::ffi::CStr::from_ptr(*env);
            if s.to_str().unwrap_or("").starts_with(name) {
                return true;
            }
            env = env.add(1);
        }
        false
    }
}

extern "C" {
    fn __mlibc_handle_thread_exit(pointer: *mut u8, ret_val: i32);
    fn exit(code: i32) -> !;
}

/// DIAG: which heap object backs `ptr`, if any.
///
/// The census names the object a leak lands in; this names it from the *allocation* side, so a
/// per-spawn cost can be matched to the thing that pays it (heap block, stack, TLS region) rather
/// than inferred from a page count. Writes the id as two halves because `u128` across an
/// `extern "C"` boundary is not worth the argument. Not part of the runtime ABI.
#[no_mangle]
pub extern "C-unwind" fn __twz_rt_diag_heap_id(ptr: *const u8, hi: *mut u64, lo: *mut u64) -> u32 {
    match OUR_RUNTIME.get_id_from_heap_ptr(ptr) {
        Some(id) => {
            let raw: u128 = id.raw();
            unsafe {
                *hi = (raw >> 64) as u64;
                *lo = raw as u64;
            }
            1
        }
        None => 0,
    }
}

/// Run mlibc's pthread-key destructors against `tp`'s TCB.
///
/// Nothing on the spawn path reaches mlibc's own `thread_exit`, so without this call a key's
/// destructor never runs for a thread this compartment spawned: `trampoline` -> std's
/// `thread_start` -> `twz_rt_exit` -> `sys_thread_exit`. std's Rust-side TLS destructors are
/// unaffected -- `thread_start` drains those itself, on the thread, which is where they belong.
///
/// The one that matters is ferroc's: it releases a thread's heap by registering
/// `ThreadLocal::put(id)` through `pthread_key_create`, and recycling that id is what lets the next
/// spawn reuse the dead thread's context and slabs. Without it every spawn took a fresh 4 MiB slab
/// and never gave it back -- measured at exactly `SLAB_SIZE` of fresh address space per spawn.
pub(crate) fn run_mlibc_thread_dtors(tp: *mut u8, code: i32) {
    if !tp.is_null() {
        unsafe { __mlibc_handle_thread_exit(tp, code) };
    }
}

impl ReferenceRuntime {
    #[track_caller]
    pub fn exit(&self, code: i32) -> ! {
        if self.state().contains(RuntimeState::READY) {
            let id = crate::runtime::thread::with_current_thread(|ct| ct.id());
            if id == 1 {
                OUR_RUNTIME.close_fds();
                crate::runtime::file::kinds::socket::engine::drain_before_exit();
            } else if !self.state().contains(RuntimeState::IS_MONITOR) {
                // A non-main thread reaching here is a process-exit request (`exit(3)`,
                // `process::exit`); finished threads retire through `thread_exit`.
                // The fds are closed here because nothing else will: the other threads are killed,
                // and a pipe end left open keeps its reader from ever seeing EOF.
                OUR_RUNTIME.close_fds();
                crate::runtime::file::kinds::socket::engine::drain_before_exit();
                let _ = monitor_api::monitor_rt_comp_ctrl(
                    monitor_api::MonitorCompControlCmd::Exit(code),
                );
            }
            twizzler_abi::syscall::sys_thread_exit(code as u64);
        } else {
            preinit_println!("runtime exit before runtime ready: {}", code);
            preinit_abort();
        }
    }

    /// End the whole program from any thread without running exit handlers: a fatal signal's
    /// default action. Releases the descriptors best-effort, since this can run with any lock
    /// held, and a fault on the way only skips that part.
    pub fn die(&self, code: i32) -> ! {
        #[thread_local]
        static DYING: Cell<bool> = Cell::new(false);
        if self.state().contains(RuntimeState::READY)
            && !self.state().contains(RuntimeState::IS_MONITOR)
        {
            if !DYING.replace(true) {
                self.release_fds();
            }
            let _ =
                monitor_api::monitor_rt_comp_ctrl(monitor_api::MonitorCompControlCmd::Exit(code));
        }
        twizzler_abi::syscall::sys_thread_exit(code as u64);
    }

    /// Exit only the calling thread (`twz_rt_thread_exit`): the trampolines' path for a thread
    /// whose entry function returned. Never ends the process; process exit is [`Self::exit`].
    pub fn thread_exit(&self, code: i32) -> ! {
        twizzler_abi::syscall::sys_thread_exit(code as u64);
    }

    pub fn gc(&self) {
        self.gc_threads();
        self.heap_gc();
        self.gc_object_cache();
    }

    pub fn abort(&self) -> ! {
        if self.state().contains(RuntimeState::READY) {
            self.die(128 + libc::SIGABRT);
        } else {
            preinit_println!("runtime abort before runtime ready");
            preinit_abort();
        }
    }

    pub fn is_monitor(&self) -> Option<*mut c_void> {
        MON_RTINFO
            .get()
            .as_ref()
            .unwrap()
            .map(|x| x.0 as *mut _ as *mut c_void)
    }

    pub fn cgetenv(&self, name: &CStr) -> *const c_char {
        // TODO: this approach is very simple, but it leaks if the environment changes a lot.
        static ENVMAP: Mutex<BTreeMap<String, CString>> = Mutex::new(BTreeMap::new());
        let Ok(name) = name.to_str() else {
            return core::ptr::null();
        };
        let Ok(val) = std::env::var(name) else {
            return core::ptr::null();
        };
        let mut envmap = ENVMAP.lock().unwrap();
        // Look up by reference and only allocate on a miss. `entry(val.to_string())` needed an
        // owned key on every call, so the hit path -- which exists precisely to avoid allocating
        // -- allocated a `String` anyway, and the miss path allocated the same value three times.
        if let Some(c) = envmap.get(&val) {
            return c.as_ptr();
        }
        let Ok(cval) = CString::new(val.as_str()) else {
            return core::ptr::null();
        };
        // Keyed by value, not by name: this is an interning table for the `CString` copy, and the
        // authoritative value still comes from `env::var` on every call.
        envmap.entry(val).or_insert(cval).as_ptr()
    }

    pub fn runtime_entry(
        &self,
        rtinfo: *const RuntimeInfo,
        std_entry: unsafe extern "C-unwind" fn(BasicAux) -> BasicReturn,
        main: usize,
    ) {
        if OUR_RUNTIME.state().contains(RuntimeState::READY) {
            return;
        }
        let rtinfo = unsafe { rtinfo.as_ref().unwrap() };
        match rtinfo.kind {
            RUNTIME_INIT_MONITOR => {
                let init_info = unsafe {
                    rtinfo
                        .init_info
                        .monitor
                        .cast::<RuntimeInitInfo>()
                        .as_ref()
                        .unwrap()
                };
                let _ = MON_RTINFO.set(Some(PtrToInfo(init_info as *const _ as *mut _)));
                self.init_for_monitor(init_info);
            }
            RUNTIME_INIT_COMP => {
                let init_info = unsafe {
                    rtinfo
                        .init_info
                        .comp
                        .cast::<CompartmentInitInfo>()
                        .as_ref()
                        .unwrap()
                };
                let _ = MON_RTINFO.set(None);
                let mut entry_stack = Vec::new();
                entry_stack.push(rtinfo.argc);
                if !rtinfo.args.is_null() {
                    for arg in unsafe { core::slice::from_raw_parts(rtinfo.args, rtinfo.argc) } {
                        entry_stack.push(*arg as usize);
                    }
                }
                entry_stack.push(0);
                if !rtinfo.envp.is_null() {
                    let mut envp = rtinfo.envp;
                    while !envp.is_null() && !unsafe { (*envp).is_null() } {
                        entry_stack.push(unsafe { *envp } as usize);
                        envp = unsafe { envp.add(1) };
                    }
                }
                entry_stack.push(0);
                // The aux vector is not optional: a libc finds it by walking past the envp
                // terminator and reading pairs until AT_NULL, so omitting it means getauxval()
                // walks off the end of this Vec. See twizzler_rt_abi::core::auxv.
                entry_stack.extend_from_slice(&auxv::entries(self.sysinfo().page_size));
                self.init_for_compartment(init_info, entry_stack.as_mut_ptr());
                std::mem::forget(entry_stack);
            }
            x => {
                preinit_println!("unsupported runtime kind: {}", x);
                preinit_abort();
            }
        }

        let mut null_env: [*mut c_char; 4] = [
            b"RUST_BACKTRACE=1\0".as_ptr() as *mut c_char,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ];
        let env_ptr = if rtinfo.envp.is_null() {
            (&mut null_env).as_mut_ptr()
        } else {
            rtinfo.envp
        };

        if !unsafe { __twz_enable_libc_trace.is_null() } {
            let twz_enable_libc_trace =
                unsafe { std::mem::transmute::<_, extern "C" fn()>(__twz_enable_libc_trace) };

            if search_envs_enabled(env_ptr, "TWZ_LIBC_TRACE") {
                twz_enable_libc_trace();
            }
        }

        // Step 3: call into libstd to finish setting up the standard library and call main
        let ba = BasicAux {
            argc: rtinfo.argc,
            args: rtinfo.args,
            env: env_ptr,
            entry: main,
        };

        let ret = unsafe { std_entry(ba) };
        if self.state().contains(RuntimeState::IS_MONITOR) {
            self.exit(ret.code);
        }
        // Returning from main is exit(code): libc runs the atexit handlers and static
        // destructors and flushes stdio, then ends up back in Self::exit.
        unsafe { exit(ret.code) }
    }

    pub fn pre_main_hook(&self) -> Option<ExitCode> {
        // TODO: control this with env vars
        // TWZ_LOG_TRACE promotes this compartment to TRACE *and* installs the `log` -> `tracing`
        // bridge, which is what makes smoltcp's own `net_trace!` calls visible: they are
        // `log::trace!` records, so the default `finish()` path drops them twice over (no bridge,
        // and INFO would filter them anyway). Opt-in per compartment because it is a console write
        // per packet on the delivery path -- enabling it everywhere would perturb the thing it is
        // meant to observe, and 18 compartments at TRACE is unreadable besides.
        if std::env::var("TWZ_LOG_TRACE").is_ok() {
            use tracing_subscriber::util::SubscriberInitExt;
            tracing_subscriber::fmt()
                .with_max_level(Level::TRACE)
                .finish()
                .init();
        } else {
            tracing::subscriber::set_global_default(
                tracing_subscriber::fmt()
                    .with_max_level(Level::INFO)
                    .finish(),
            )
            .unwrap();
        }
        if self.state().contains(RuntimeState::IS_MONITOR) {
            self.init_slots();
            None
        } else {
            unsafe { self.set_runtime_ready() };
            OUR_RUNTIME.init_fds();

            // Where this compartment starts is carried in its compartment config, written by the
            // monitor at load time from what the loading compartment asked for. The
            // compartment-local roots (`Home`/`Temp`/`Exe`) are not written here at all any more
            // -- their defaults live in `NameRoots::get`, so a spawn no longer stores three
            // constants under a lock on its way past.
            let loader_config = monitor_api::get_comp_config().loader_config;
            if loader_config.initial_cwd_token != 0 {
                // Inherited. Recorded, not collected: acquiring a naming handle here would cost
                // every spawn a gate call for a working directory the compartment may never read.
                crate::runtime::file::set_pending_bequest(loader_config.initial_cwd_token);
            } else {
                // Sent somewhere specific, or nowhere -- both of which are names.
                let initial_cwd = loader_config
                    .initial_cwd()
                    .and_then(|bytes| core::str::from_utf8(bytes).ok())
                    .unwrap_or("/");
                // A naming handle this runtime has not opened yet already sits at the root, so
                // setting "/" would cost a gate round-trip (~48% of a spawn) for nothing.
                if initial_cwd == "/" {
                    crate::runtime::file::cwd_memo_seed_root();
                } else {
                    let _ = crate::runtime::file::set_naming_namespace(Path::new(initial_cwd));
                }
            }
            let ret = match monitor_api::monitor_rt_comp_ctrl(
                monitor_api::MonitorCompControlCmd::RuntimeReady,
            ) {
                Ok(ret) => ret,
                _ => self.abort(),
            };
            ret
        }
    }

    pub fn post_main_hook(&self) {
        monitor_api::monitor_rt_comp_ctrl(monitor_api::MonitorCompControlCmd::RuntimePostMain)
            .unwrap();
    }

    pub fn sysinfo(&self) -> SystemInfo {
        let info = twizzler_abi::syscall::sys_info();
        SystemInfo {
            clock_monotonicity: Monotonicity::Weak.into(),
            available_parallelism: info.cpu_count().into(),
            page_size: info.page_size(),
        }
    }

    pub fn memory_info(&self) -> MemoryInfo {
        let stats = twizzler_abi::syscall::sys_memory_stats();
        let page_size = stats.levels[0].page_size;
        MemoryInfo {
            total_pages: stats.total_pages,
            free_pages: stats.free_bytes() / page_size,
            page_size,
        }
    }

    pub fn get_random(&self, buf: &mut [MaybeUninit<u8>], flags: GetRandomFlags) -> usize {
        // TODO: Once the Randomness PR is in, fix this.
        let out = sys_get_random(buf, flags).expect("failed to get randomness from kernel");
        out
    }
}

impl ReferenceRuntime {
    fn init_for_monitor(&self, init_info: &RuntimeInitInfo) {
        let upcall_target = UpcallTarget::new(
            Some(
                twizzler_rt_abi::arch::__twz_rt_upcall_entry
                    as unsafe extern "C-unwind" fn(_, _) -> !,
            ),
            Some(twizzler_rt_abi::arch::__twz_rt_upcall_entry),
            0,
            0,
            0,
            0.into(),
            0.into(),
            [UpcallOptions {
                flags: UpcallFlags::empty(),
                mode: UpcallMode::CallSelf,
            }; UpcallInfo::NR_UPCALLS],
        );
        twizzler_abi::syscall::sys_thread_set_upcall(upcall_target).unwrap();
        self.set_is_monitor();
        self.init_allocator(init_info);
        self.init_tls(init_info);
        self.init_ctors(&init_info.ctors);
    }

    fn init_for_compartment(&self, init_info: &CompartmentInitInfo, entry_stack: *mut usize) {
        unsafe {
            preinit_unwrap(
                monitor_api::set_comp_config(
                    (init_info.comp_config_info as *const SharedCompConfig)
                        .as_ref()
                        .unwrap(),
                )
                .ok(),
            );
        }

        let mut tg = TLS_GEN_MGR.lock();
        let tls = tg.get_next_tls_info(None, || RuntimeThreadControl::new(0));
        let (tls, tls_layout, tls_alloc_base) = preinit_unwrap(tls);
        // `init_core_thread` below maps this thread's repr through a monitor gate, and a
        // runtime-global lock held across a gate call is the shape that deadlocked `comp_lookup`
        // against `THREAD_MGR` (see `thread::mgr::impl_spawn`). Only `get_next_tls_info` needs the
        // manager, so it is released here rather than at the end of the function.
        drop(tg);
        twizzler_abi::syscall::sys_thread_settls(dynlink::tls::thread_pointer_from_tcb(tls) as u64);
        twizzler_abi::upcall::set_self_upcall_ptr(crate::arch::twz_rt_upcall_entry_c).unwrap();
        libc_init_tcb(tls);
        self.init_core_thread(tls, tls_alloc_base, tls_layout);
        if !unsafe { __mlibc_entry_from_rust.is_null() } {
            let mlibc_entry_from_rust = unsafe {
                std::mem::transmute::<_, extern "C" fn(*mut usize, *mut u8)>(
                    __mlibc_entry_from_rust,
                )
            };
            mlibc_entry_from_rust(entry_stack, core::ptr::null_mut());
        }

        if !init_info.ctor_set_array.is_null() && init_info.ctor_set_len != 0 {
            let ctor_slice = unsafe {
                core::slice::from_raw_parts(init_info.ctor_set_array, init_info.ctor_set_len)
            };
            self.init_ctors(ctor_slice);
        }
        monitor_api::get_comp_config().fault_entry.store(
            crate::arch::twz_rt_upcall_entry_c as *const () as usize,
            Ordering::SeqCst,
        );
    }

    fn init_ctors(&self, ctor_array: &[CtorSet]) {
        for ctor in ctor_array.iter() {
            unsafe {
                if let Some(legacy_init) = ctor.legacy_init {
                    (core::mem::transmute::<_, extern "C" fn()>(legacy_init))();
                }
                if !ctor.init_array.is_null() && ctor.init_array_len > 0 {
                    let init_slice: &[usize] = core::slice::from_raw_parts(
                        ctor.init_array as *const usize,
                        ctor.init_array_len,
                    );
                    for call in init_slice.iter().cloned() {
                        (core::mem::transmute::<_, extern "C" fn()>(call))();
                    }
                }
            }
        }
    }

    fn init_allocator(&self, info: &RuntimeInitInfo) {
        for slot in &info.used_slots {
            mark_slot_reserved(*slot);
        }
        self.register_bootstrap_alloc(info.bootstrap_alloc_slot);
    }

    fn init_tls(&self, info: &RuntimeInitInfo) {
        let tls = info.tls_region.get_thread_pointer_value();
        twizzler_abi::syscall::sys_thread_settls(tls as u64);
    }
}

extern "C" {
    #[linkage = "extern_weak"]
    static __mlibc_entry_from_rust: *mut u8;
    #[linkage = "extern_weak"]
    static __twz_enable_libc_trace: *mut u8;
}

use twizzler_rt_abi::core::rt0::__rust_entry_from_c;
#[cfg(target_arch = "aarch64")]
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn _start() {
    core::arch::naked_asm!(
        "b {entry}",
        entry = sym __rust_entry_from_c,
    );
}

#[cfg(target_arch = "x86_64")]
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn _start() {
    // Align the stack and jump to rust code. If we come back, trigger an exception.
    core::arch::naked_asm!(
        "and rsp, 0xfffffffffffffff0",
        "call {entry}",
        "ud2",
        entry = sym __rust_entry_from_c,
    );
}

#[used]
// Ensure the compiler doesn't optimize us away!
static ENTRY: unsafe extern "C" fn() = _start;
