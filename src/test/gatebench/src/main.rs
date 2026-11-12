//! Cost of a secure-gate call into another compartment (`gatebench-srv`), and the latency of a
//! thread-sync wake from a thread in that compartment to a sleeper here. Each call or wake is
//! timed alone with a fenced TSC read, so the distribution is printed, not just a mean. Run with
//! `cargo start-qemu --bench gatebench`.
#![feature(test)]

fn main() {
    println!("gatebench: run via `cargo start-qemu --bench gatebench` (or --benches)");
}

#[cfg(test)]
mod benches {
    extern crate test;

    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, Instant},
    };

    use monitor_api::{CompartmentHandle, CompartmentLoader, NewCompartmentFlags};
    use test::Bencher;
    use twizzler::object::{ObjectBuilder, RawObject};
    use twizzler_abi::{
        object::{NULLPAGE_SIZE, ObjID},
        syscall::{
            ThreadSync, ThreadSyncFlags, ThreadSyncOp, ThreadSyncReference, ThreadSyncSleep,
            ThreadSyncWake, sys_thread_self_id, sys_thread_sync,
        },
    };

    const CALLS: usize = 200_000;
    const WAKES: u64 = 20_000;
    const WAKE_DELAY_US: u64 = 200;

    /// Layout and word offsets shared with `gatebench-srv`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Small {
        a: u64,
        b: u64,
        c: u32,
        d: u32,
    }
    const SEQ: usize = 0;
    const READY: usize = 1;
    const T0: usize = 2;
    const COSTS: usize = 8;

    /// libtest captures output inside bench bodies; the kernel console does not.
    fn console(s: &str) {
        twizzler_abi::syscall::sys_kernel_console_write(
            twizzler_abi::syscall::KernelConsoleSource::Console,
            s.as_bytes(),
            twizzler_abi::syscall::KernelConsoleWriteFlags::DONT_BUFFER,
        );
    }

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

    /// Nanoseconds per counter tick, against the runtime's clock over 200 ms.
    fn ns_per_tick() -> f64 {
        let (i0, t0) = (Instant::now(), tsc());
        while i0.elapsed() < Duration::from_millis(200) {}
        let (ns, ticks) = (i0.elapsed().as_nanos() as f64, tsc() - t0);
        ns / ticks as f64
    }

    fn report(name: &str, mut ticks: Vec<u64>, scale: f64) {
        ticks.sort_unstable();
        let n = ticks.len();
        let ns = |t: u64| t as f64 * scale;
        let mean = ticks.iter().sum::<u64>() as f64 / n as f64 * scale;
        console(&format!(
            "GATEBENCH {name}: n={n} min={:.0} median={:.0} p99={:.0} max={:.0} mean={:.0} ns\n",
            ns(ticks[0]),
            ns(ticks[n / 2]),
            ns(ticks[n * 99 / 100]),
            ns(ticks[n - 1]),
            mean,
        ));
    }

    fn time_each(mut f: impl FnMut()) -> Vec<u64> {
        for _ in 0..CALLS / 100 {
            f();
        }
        (0..CALLS)
            .map(|_| {
                let t0 = tsc();
                f();
                tsc() - t0
            })
            .collect()
    }

    fn server() -> CompartmentHandle {
        let id = twizzler_rt_abi::fd::twz_rt_resolve_name(
            Default::default(),
            "/initrd/libgatebench_srv.so",
        )
        .expect("libgatebench_srv.so not found");
        CompartmentLoader::new(
            "gatebench-srv",
            "libgatebench_srv.so",
            id,
            NewCompartmentFlags::empty(),
        )
        .args(["gatebench-srv"])
        .load()
        .expect("failed to load gatebench-srv")
    }

    fn wait(word: &AtomicU64, val: u64) {
        let mut ops = [ThreadSync::new_sleep(ThreadSyncSleep::new(
            ThreadSyncReference::Virtual(word),
            val,
            ThreadSyncOp::Equal,
            ThreadSyncFlags::empty(),
        ))];
        sys_thread_sync(&mut ops, None).unwrap();
    }

    fn wake(word: &AtomicU64) {
        let mut ops = [ThreadSync::new_wake(ThreadSyncWake::new(
            ThreadSyncReference::Virtual(word),
            usize::MAX,
        ))];
        sys_thread_sync(&mut ops, None).unwrap();
    }

    /// Bench bodies also run once under `--test`; only `--bench` measures.
    #[bench]
    fn gatebench(_b: &mut Bencher) {
        if !std::env::args().any(|a| a == "--bench") {
            return;
        }
        let scale = ns_per_tick();
        console(&format!(
            "GATEBENCH clock: lfence+rdtsc, {:.3} MHz against the runtime clock\n",
            1e3 / scale
        ));
        let comp = server();
        let noop = unsafe { comp.dynamic_gate::<(), ()>("gatebench_noop") }.unwrap();
        let echo = unsafe { comp.dynamic_gate::<(Small,), Small>("gatebench_echo") }.unwrap();
        let touch = unsafe { comp.dynamic_gate::<(ObjID,), u64>("gatebench_touch") }.unwrap();
        let waker =
            unsafe { comp.dynamic_gate::<(ObjID, u64, u64), ()>("gatebench_waker") }.unwrap();

        report("timer-only", time_each(|| {}), scale);
        report(
            "null-syscall",
            time_each(|| {
                std::hint::black_box(sys_thread_self_id());
            }),
            scale,
        );
        report("gate-noop", time_each(|| noop().unwrap()), scale);
        let x = Small {
            a: 1,
            b: 2,
            c: 3,
            d: 4,
        };
        report(
            "gate-struct",
            time_each(|| {
                let y = echo(std::hint::black_box(x)).unwrap();
                assert_eq!((y.a, y.d), (2, 3));
            }),
            scale,
        );
        let obj = ObjectBuilder::default().build(()).unwrap();
        let id = obj.id();
        report(
            "gate-objid-touch",
            time_each(|| {
                std::hint::black_box(touch(id).unwrap());
            }),
            scale,
        );

        let shared = ObjectBuilder::default().build(()).unwrap();
        let base: *const AtomicU64 =
            unsafe { shared.handle().start().add(2 * NULLPAGE_SIZE).cast() };
        let w = |i: usize| unsafe { &*base.add(i) };
        waker(shared.id(), WAKES, WAKE_DELAY_US).unwrap();
        let mut latency = Vec::with_capacity(WAKES as usize);
        for round in 1..=WAKES {
            w(READY).store(round, Ordering::SeqCst);
            wake(w(READY));
            loop {
                let seq = w(SEQ).load(Ordering::SeqCst);
                if seq >= round {
                    break;
                }
                wait(w(SEQ), seq);
            }
            latency.push(tsc() - w(T0).load(Ordering::SeqCst));
        }
        while w(COSTS + WAKES as usize - 1).load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        report("wake-to-running", latency, scale);
        let costs = (0..WAKES as usize)
            .map(|i| w(COSTS + i).load(Ordering::SeqCst))
            .collect();
        report("wake-syscall (waker side)", costs, scale);
    }
}
