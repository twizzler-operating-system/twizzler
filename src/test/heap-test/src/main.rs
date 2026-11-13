//! The C heap stays bounded under churn: large malloc/free, varied sizes, realloc growth, and
//! threads that allocate and are joined (each used to keep its allocator heap). Runs standalone
//! (graded by exit code via test-programs); the C program is this crate's other binary. Also
//! checks that the runtime's exported `operator delete` frees: a C++ program can bind its deletes
//! to it, and it was once a no-op.

use std::process::{Command, ExitCode};

use twizzler_abi::syscall::sys_memory_stats;

const CASES: &[(&str, &str)] = &[
    ("malloc", "512"),
    ("sizes", "512"),
    ("realloc", "256"),
    ("threads", "512"),
];

extern "C" {
    fn malloc(len: usize) -> *mut u8;
    fn _ZdlPv(ptr: *mut u8);
}

fn free_mib() -> usize {
    sys_memory_stats().free_bytes() >> 20
}

fn delete_frees() -> bool {
    const LEN: usize = 64 << 20;
    let before = free_mib();
    for _ in 0..32 {
        unsafe {
            let p = malloc(LEN);
            if p.is_null() {
                return false;
            }
            for off in (0..LEN).step_by(4096) {
                p.add(off).write_volatile(1);
            }
            _ZdlPv(p);
        }
    }
    let after = free_mib();
    println!("heap-test: delete: {before} MiB free before, {after} MiB after 2 GiB");
    after + 512 >= before
}

fn main() -> ExitCode {
    let mut failed = 0;
    let ok = delete_frees();
    println!("heap-test: delete: {}", if ok { "ok" } else { "FAILED" });
    if !ok {
        failed += 1;
    }
    for (mode, rounds) in CASES {
        let status = Command::new("heap-test-c").args([mode, rounds]).status();
        let ok = matches!(&status, Ok(s) if s.success());
        println!("heap-test: {mode}: {}", if ok { "ok" } else { "FAILED" });
        if !ok {
            println!("heap-test: {mode}: {status:?}");
            failed += 1;
        }
    }
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
