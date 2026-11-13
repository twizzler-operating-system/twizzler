//! An exited program's memory comes back promptly, with another compartment loaded or not.
//!
//! `reclaim-test [--srv] [-n RUNS] [--mib MIB] [--margin MIB] [--wait-ms MS] [-- PROG ARGS...]`
//! runs `reclaim-child` (each touching MIB of heap), or PROG, RUNS times in sequence and, after
//! each exit, waits up to MS for free memory to be back within MARGIN of where it started. `--srv`
//! first loads `gatebench-srv` and keeps it loaded throughout. Each run also reports the lowest
//! free memory seen while it ran.

use std::{
    process::ExitCode,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use monitor_api::{
    monitor_rt_compartment_wait, CompartmentFlags, CompartmentHandle, CompartmentLoader,
    NewCompartmentFlags,
};
use twizzler_abi::syscall::{sys_memory_stats, sys_object_stats};
use twizzler_rt_abi::fd::twz_rt_resolve_name;

const MIB: usize = 1 << 20;

fn free_mib() -> usize {
    sys_memory_stats().free_bytes() / MIB
}

fn load(name: &str, file: &str, args: &[String]) -> CompartmentHandle {
    let (path, id) = ["/initrd/", "/pkg/twizzler/bin/", ""]
        .iter()
        .map(|dir| format!("{dir}{file}"))
        .find_map(|p| Some((p.clone(), twz_rt_resolve_name(Default::default(), &p).ok()?)))
        .unwrap_or_else(|| panic!("{file} not found"));
    CompartmentLoader::new(name, file, id, NewCompartmentFlags::empty())
        .args(args)
        .load()
        .unwrap_or_else(|e| panic!("cannot load {path}: {e:?}"))
}

fn wait_exit(comp: &CompartmentHandle) -> u64 {
    let exited = CompartmentFlags::EXITED;
    let mut flags = comp.info().map_or(exited, |i| i.flags);
    while !flags.contains(exited) {
        match monitor_rt_compartment_wait(comp.desc(), flags.bits()) {
            Ok((f, _)) => flags = CompartmentFlags::from_bits_truncate(f),
            Err(_) => break,
        }
    }
    comp.info().map_or(1, |i| i.exit_code)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let opt = |name: &str, default: usize| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1)?.parse().ok())
            .unwrap_or(default)
    };
    let runs = opt("-n", 6);
    let mib = opt("--mib", 2048);
    let margin = opt("--margin", 256);
    let wait = Duration::from_millis(opt("--wait-ms", 1000) as u64);
    let _srv = args.iter().any(|a| a == "--srv").then(|| {
        load(
            "gatebench-srv",
            "libgatebench_srv.so",
            &["gatebench-srv".into()],
        )
    });

    let prog: Vec<String> = match args.iter().position(|a| a == "--") {
        Some(i) => args[i + 1..].to_vec(),
        None => vec!["reclaim-child".into(), "--mib".into(), mib.to_string()],
    };

    let low = std::sync::Arc::new(AtomicUsize::new(usize::MAX));
    let sampler = low.clone();
    std::thread::spawn(move || loop {
        sampler.fetch_min(free_mib(), Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(20));
    });

    let start = free_mib();
    println!("reclaim-test: {runs} runs of {mib} MiB, {start} MiB free");
    let mut failed = 0;
    for run in 1..=runs {
        low.store(usize::MAX, Ordering::Relaxed);
        let child = load(&prog[0], &prog[0], &prog);
        let code = wait_exit(&child);
        let lowest = low.load(Ordering::Relaxed);
        drop(child);
        let exited = Instant::now();
        let at_exit = free_mib();
        while free_mib() + margin < start && exited.elapsed() < wait {
            std::thread::sleep(Duration::from_millis(5));
        }
        let free = free_mib();
        let objs = sys_object_stats();
        let back = free + margin >= start;
        println!(
            "reclaim-test: run {run}: code {code}, lowest {lowest} MiB free, {at_exit} MiB free at exit, {free} MiB after {} ms{}; {} objects, {} pending delete, {} sctx",
            exited.elapsed().as_millis(),
            if back { "" } else { " (NOT BACK)" },
            objs.nr_objects,
            objs.nr_pending_delete,
            twizzler_abi::syscall::sys_sctx_stats().nr_sctx,
        );
        if code != 0 || !back {
            failed += 1;
        }
    }
    if failed == 0 {
        println!("reclaim-test: ok");
        ExitCode::SUCCESS
    } else {
        println!("reclaim-test: FAILED ({failed} of {runs} runs)");
        ExitCode::FAILURE
    }
}
