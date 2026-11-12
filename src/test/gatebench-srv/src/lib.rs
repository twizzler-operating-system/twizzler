//! The server half of `gatebench`: gates that do as little as possible, and a thread that wakes a
//! sleeper in the client's compartment.

use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use twizzler_abi::{
    object::{NULLPAGE_SIZE, ObjID},
    syscall::{
        ThreadSync, ThreadSyncFlags, ThreadSyncOp, ThreadSyncReference, ThreadSyncSleep,
        ThreadSyncWake, sys_thread_sync,
    },
};
use twizzler_rt_abi::{
    error::{GenericError, TwzError},
    object::{MapFlags, ObjectHandle, twz_rt_map_object},
};

/// Must match the client's.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Small {
    pub a: u64,
    pub b: u64,
    pub c: u32,
    pub d: u32,
}

/// Word offsets in the shared object's first data page: the waker's sequence, the client's
/// ready count, the TSC just before each wake, then one wake cost per round.
pub const SEQ: usize = 0;
pub const READY: usize = 1;
pub const T0: usize = 2;
pub const COSTS: usize = 8;

fn words(handle: &ObjectHandle) -> *const AtomicU64 {
    unsafe { handle.start().add(2 * NULLPAGE_SIZE).cast() }
}

/// The client's counter must be the same one.
fn tsc() -> u64 {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::x86_64::_mm_lfence();
        core::arch::x86_64::_rdtsc()
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let t: u64;
        core::arch::asm!("isb; mrs {}, cntvct_el0", out(reg) t);
        t
    }
}

#[secgate::entry(lib = "")]
pub fn gatebench_noop() -> Result<(), TwzError> {
    Ok(())
}

#[secgate::entry(lib = "")]
pub fn gatebench_echo(x: Small) -> Result<Small, TwzError> {
    Ok(Small {
        a: x.b,
        b: x.a,
        c: x.d,
        d: x.c,
    })
}

static MAPPED: Mutex<Option<HashMap<ObjID, ObjectHandle>>> = Mutex::new(None);

/// Maps `id` on first sight, then bumps its first word.
#[secgate::entry(lib = "")]
pub fn gatebench_touch(id: ObjID) -> Result<u64, TwzError> {
    let mut mapped = MAPPED.lock().unwrap();
    let map = mapped.get_or_insert_with(HashMap::new);
    let handle = match map.get(&id) {
        Some(handle) => handle,
        None => {
            let handle = twz_rt_map_object(id, MapFlags::READ | MapFlags::WRITE)?;
            map.entry(id).or_insert(handle)
        }
    };
    Ok(unsafe { &*words(handle) }.fetch_add(1, Ordering::SeqCst) + 1)
}

/// Starts a server thread that, for each round, waits for the client to say it is about to sleep,
/// gives it `delay_us` to get there, then bumps `SEQ` and wakes it.
#[secgate::entry(lib = "")]
pub fn gatebench_waker(id: ObjID, rounds: u64, delay_us: u64) -> Result<(), TwzError> {
    let handle = twz_rt_map_object(id, MapFlags::READ | MapFlags::WRITE)?;
    std::thread::Builder::new()
        .name("gatebench-waker".into())
        .spawn(move || waker(handle, rounds, delay_us))
        .map_err(|_| GenericError::Internal)?;
    Ok(())
}

fn waker(handle: ObjectHandle, rounds: u64, delay_us: u64) {
    let w = |i: usize| unsafe { &*words(&handle).add(i) };
    for round in 1..=rounds {
        while w(READY).load(Ordering::SeqCst) < round {
            let mut ops = [ThreadSync::new_sleep(ThreadSyncSleep::new(
                ThreadSyncReference::Virtual(w(READY)),
                round - 1,
                ThreadSyncOp::Equal,
                ThreadSyncFlags::empty(),
            ))];
            let _ = sys_thread_sync(&mut ops, None);
        }
        std::thread::sleep(Duration::from_micros(delay_us));
        let t0 = tsc();
        w(T0).store(t0, Ordering::SeqCst);
        w(SEQ).store(round, Ordering::SeqCst);
        let mut ops = [ThreadSync::new_wake(ThreadSyncWake::new(
            ThreadSyncReference::Virtual(w(SEQ)),
            usize::MAX,
        ))];
        let _ = sys_thread_sync(&mut ops, None);
        w(COSTS + round as usize - 1).store(tsc() - t0, Ordering::SeqCst);
    }
}
