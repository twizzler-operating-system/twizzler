//! Which exit-time work runs on each way out of a C, C++ and Rust program. Runs standalone (graded
//! by exit code via test-programs); the C and C++ programs are this crate's other binaries, and the
//! Rust cases self-spawn with --child <mode>.

use std::{
    io::Read,
    process::{Child, Command, ExitCode, ExitStatus, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(30);

extern "C" {
    fn atexit(f: extern "C" fn()) -> i32;
    fn write(fd: i32, buf: *const u8, len: usize) -> isize;
}

fn mark(s: &str) {
    let line = format!("{s}\n");
    unsafe { write(1, line.as_ptr(), line.len()) };
}

extern "C" fn on_atexit() {
    mark("atexit");
}

struct TlsMarker;
impl Drop for TlsMarker {
    fn drop(&mut self) {
        mark("tls-dtor");
    }
}

thread_local! {
    static TLS: TlsMarker = const { TlsMarker };
}

fn child_main(mode: &str) -> ExitCode {
    unsafe { atexit(on_atexit) };
    TLS.with(|_| {});
    mark("main");
    match mode {
        "exit" => std::process::exit(3),
        "thread-exit0" => {
            let t = std::thread::spawn(|| std::process::exit(0));
            let _ = t.join();
            ExitCode::from(5)
        }
        "threads" => {
            let ts: Vec<_> = (0..3).map(|_| std::thread::spawn(|| {})).collect();
            ts.into_iter().for_each(|t| t.join().unwrap());
            ExitCode::from(3)
        }
        "panic" => panic!("exit-test: deliberate panic"),
        "thread-ud2" | "thread-null" => {
            std::thread::spawn(if mode == "thread-ud2" { ud2 } else { null });
            std::thread::sleep(Duration::from_secs(5));
            mark("main-woke");
            ExitCode::SUCCESS
        }
        "main-ud2" => {
            for _ in 0..2 {
                std::thread::spawn(|| loop {
                    std::thread::sleep(Duration::from_secs(10));
                });
            }
            std::thread::sleep(Duration::from_millis(100));
            ud2();
            ExitCode::SUCCESS
        }
        _ => ExitCode::from(3),
    }
}

fn ud2() {
    unsafe { core::arch::asm!("ud2") };
}

fn null() {
    unsafe { core::ptr::write_volatile(std::hint::black_box(0usize) as *mut u8, 1) };
}

/// `None`: any failing code.
struct Case {
    prog: &'static str,
    mode: &'static str,
    code: Option<i32>,
    out: &'static [&'static str],
}

const C_EXIT: &[&str] = &["main", "atexit2", "atexit1", "stdio-buffered"];
const CXX_EXIT: &[&str] = &[
    "main",
    "tls-dtor",
    "local-static-dtor",
    "atexit",
    "static-dtor",
    "stdio-buffered",
];

const C_FINISH: &[&str] = &[
    "main",
    "thread-returned",
    "thread-pthread-exit",
    "main-woke",
    "atexit2",
    "atexit1",
    "stdio-buffered",
];

const CASES: &[Case] = &[
    Case {
        prog: "exit-test-c",
        mode: "return",
        code: Some(3),
        out: C_EXIT,
    },
    Case {
        prog: "exit-test-c",
        mode: "exit",
        code: Some(3),
        out: C_EXIT,
    },
    Case {
        prog: "exit-test-c",
        mode: "_exit",
        code: Some(3),
        out: &["main"],
    },
    Case {
        prog: "exit-test-c",
        mode: "quick_exit",
        code: Some(3),
        out: &["main", "at_quick_exit"],
    },
    Case {
        prog: "exit-test-c",
        mode: "abort",
        code: None,
        out: &["main"],
    },
    Case {
        prog: "exit-test-c",
        mode: "pathconf",
        code: Some(0),
        out: &["main"],
    },
    Case {
        prog: "exit-test-cxx",
        mode: "return",
        code: Some(3),
        out: CXX_EXIT,
    },
    Case {
        prog: "exit-test-cxx",
        mode: "exit",
        code: Some(3),
        out: CXX_EXIT,
    },
    Case {
        prog: "exit-test-cxx",
        mode: "abort",
        code: None,
        out: &["main"],
    },
    Case {
        prog: "exit-test-cxx",
        mode: "current_path",
        code: Some(0),
        out: &[],
    },
    Case {
        prog: "exit-test",
        mode: "return",
        code: Some(3),
        out: &["main", "tls-dtor", "atexit"],
    },
    Case {
        prog: "exit-test",
        mode: "panic",
        code: Some(101),
        out: &["main", "tls-dtor", "atexit"],
    },
    Case {
        prog: "exit-test",
        mode: "exit",
        code: Some(3),
        out: &["main"],
    },
    Case {
        prog: "exit-test-c",
        mode: "thread-exit",
        code: Some(3),
        out: C_EXIT,
    },
    Case {
        prog: "exit-test-c",
        mode: "thread-exit0",
        code: Some(0),
        out: C_EXIT,
    },
    Case {
        prog: "exit-test",
        mode: "thread-exit0",
        code: Some(0),
        out: &["main"],
    },
    Case {
        prog: "exit-test-c",
        mode: "thread-finish",
        code: Some(4),
        out: C_FINISH,
    },
    Case {
        prog: "exit-test",
        mode: "threads",
        code: Some(3),
        out: &["main", "tls-dtor", "atexit"],
    },
    Case {
        prog: "exit-test-c",
        mode: "thread-ud2",
        code: Some(SIGILL),
        out: &["main"],
    },
    Case {
        prog: "exit-test-c",
        mode: "thread-null",
        code: Some(SIGSEGV),
        out: &["main"],
    },
    Case {
        prog: "exit-test-c",
        mode: "main-ud2",
        code: Some(SIGILL),
        out: &["main"],
    },
    Case {
        prog: "exit-test-c",
        mode: "thread-ud2-locked",
        code: Some(SIGILL),
        out: &["main"],
    },
    Case {
        prog: "exit-test",
        mode: "thread-ud2",
        code: Some(SIGILL),
        out: &["main"],
    },
    Case {
        prog: "exit-test",
        mode: "thread-null",
        code: Some(SIGSEGV),
        out: &["main"],
    },
    Case {
        prog: "exit-test",
        mode: "main-ud2",
        code: Some(SIGILL),
        out: &["main"],
    },
    Case {
        prog: "exit-test-c",
        mode: "handler-exit",
        code: Some(42),
        out: &["main", "handler"],
    },
    Case {
        prog: "exit-test-c",
        mode: "handler-return",
        code: Some(SIGSEGV),
        out: &["main", "handler"],
    },
    Case {
        prog: "exit-test-c",
        mode: "handler-longjmp",
        code: Some(7),
        out: &["main", "recovered", "recovered", "recovered"],
    },
    // No alternate stack: the handler cannot run on the overflowed one.
    Case {
        prog: "exit-test-c",
        mode: "handler-overflow",
        code: Some(SIGSEGV),
        out: &["main"],
    },
    // The signal mask is per process, so a second thread faulting while the first is in its
    // handler finds SIGSEGV blocked, and that ends the program.
    Case {
        prog: "exit-test-c",
        mode: "handler-concurrent",
        code: Some(SIGSEGV),
        out: &["main", "handler"],
    },
];

/// A program ended by a fault exits with 128 + the signal the fault maps to.
const SIGILL: i32 = 128 + 4;
const SIGSEGV: i32 = 128 + 11;

/// Run with stdout on a pipe: ending the program has to release its end, or the read never ends.
const PIPED: &[Case] = &[
    Case {
        prog: "exit-test-c",
        mode: "thread-exit",
        code: Some(3),
        out: C_EXIT,
    },
    Case {
        prog: "exit-test-c",
        mode: "abort",
        code: Some(128 + 6),
        out: &["main"],
    },
    Case {
        prog: "exit-test-c",
        mode: "thread-ud2",
        code: Some(SIGILL),
        out: &["main"],
    },
    Case {
        prog: "exit-test-c",
        mode: "main-ud2",
        code: Some(SIGILL),
        out: &["main"],
    },
    Case {
        prog: "exit-test",
        mode: "thread-null",
        code: Some(SIGSEGV),
        out: &["main"],
    },
];

/// Where `unittest` finds test programs.
fn path(prog: &str) -> String {
    ["/pkg/twizzler/bin", "/initrd"]
        .iter()
        .map(|dir| format!("{dir}/{prog}"))
        .find(|path| std::fs::metadata(path).is_ok())
        .unwrap_or_else(|| format!("/initrd/{prog}"))
}

fn command(case: &Case) -> Command {
    let mut cmd = Command::new(path(case.prog));
    if case.prog == "exit-test" {
        cmd.arg("--child");
    }
    cmd.arg(case.mode);
    cmd
}

fn wait(child: &mut Child) -> std::io::Result<ExitStatus> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if start.elapsed() > TIMEOUT {
            let _ = child.kill();
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "hung"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn run(case: &Case) -> bool {
    // A file, so only the PIPED cases depend on a dead program releasing its pipe ends.
    let path = "/exit-test-out";
    let status =
        std::fs::File::create(path).and_then(|file| wait(&mut command(case).stdout(file).spawn()?));
    // A worker's fault reported as the exit must also have ended main, which marks after 5 s.
    if case.mode.starts_with("thread-") && (case.mode.contains("ud2") || case.mode.contains("null"))
    {
        std::thread::sleep(Duration::from_secs(6));
    }
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let _ = std::fs::remove_file(path);
    check(case, "", status.map(|s| (s, text)))
}

fn run_piped(case: &Case) -> bool {
    let result = command(case)
        .stdout(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            let mut stdout = child.stdout.take().unwrap();
            let (send, recv) = mpsc::channel();
            std::thread::spawn(move || {
                let mut text = String::new();
                let _ = stdout.read_to_string(&mut text);
                let _ = send.send(text);
            });
            let status = wait(&mut child)?;
            let text = recv.recv_timeout(TIMEOUT).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "no EOF on the pipe")
            })?;
            Ok((status, text))
        });
    check(case, " (pipe)", result)
}

fn check(case: &Case, how: &str, result: std::io::Result<(ExitStatus, String)>) -> bool {
    let (status, text) = match result {
        Ok(r) => r,
        Err(e) => {
            println!("exit-test: FAIL {} {}{how}: {e}", case.prog, case.mode);
            return false;
        }
    };
    let lines: Vec<&str> = text.lines().collect();
    let code = status.code();
    let code_ok = match case.code {
        Some(want) => code == Some(want),
        None => !status.success(),
    };
    let ok = code_ok && lines == case.out;
    println!(
        "exit-test: {} {} {}{how}: code {:?} out {:?}",
        if ok { "ok" } else { "FAIL" },
        case.prog,
        case.mode,
        code,
        lines
    );
    if !ok {
        println!(
            "exit-test:   wanted code {:?} out {:?}",
            case.code, case.out
        );
    }
    ok
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() > 2 && args[1] == "--child" {
        return child_main(&args[2]);
    }
    let failed =
        CASES.iter().filter(|c| !run(c)).count() + PIPED.iter().filter(|c| !run_piped(c)).count();
    println!(
        "exit-test: {} of {} cases failed",
        failed,
        CASES.len() + PIPED.len()
    );
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
