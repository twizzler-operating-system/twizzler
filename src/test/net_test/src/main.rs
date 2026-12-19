//! Networking tests that need a real peer in a *different compartment*.
//!
//! Everything here exists because a single process cannot test the connect-meets-accept path: one
//! compartment means one `twz-rt` socket engine, one smoltcp interface and one address, so a
//! client and a server in the same binary would never exchange a packet. Each test that needs a
//! peer spawns `net_test_peer` (see that crate) and grades it by exit status.
//!
//! Readiness is checked through `twz_rt_fd_kevent` directly rather than libc `poll`, for the same
//! reason `kqueue_test` does: it is the path mio and therefore tokio actually take, and it keeps
//! this crate free of a libc dependency.
//!
//! Addressing. net-srv hands out addresses in whatever order compartments happen to open a client,
//! which leaves neither side able to name the other ahead of time. Both ends therefore pin their
//! address with `TWZ_NET_ADDR` (honoured by the engine in twz-rt). Tests run in parallel, so each
//! one owns a distinct peer address *and* a distinct port -- net-srv's port assigner is global
//! across compartments, and sshd already holds 5555.
//!
//! These tests are also, collectively, the regression test for multiple networked compartments
//! coexisting at all: every one of them has at least three live net-srv clients (sshd, this
//! binary, the peer). Before per-client MACs, the second client's smoltcp answered every frame it
//! had no socket for with an RST, tearing down the first client's connections.

// Everything but `main` is reachable only from the `#[test]` bodies.
#![cfg_attr(not(test), allow(dead_code, unused_imports))]

use std::{
    io::{Read, Write},
    net::{TcpListener, UdpSocket},
    os::fd::AsRawFd,
    process::{Child, Command},
    sync::Once,
    time::{Duration, Instant},
};

use twizzler_rt_abi::{
    bindings::{
        kevent, option_duration, twz_rt_fd_kevent, EVFILT_READ, EVFILT_WRITE, EV_ADD, EV_CLEAR,
        EV_ERROR, EV_RECEIPT,
    },
    fd::RawFd,
    io::{twz_rt_fd_pread, IoCtx, IoFlags},
};

/// This binary's own address. One engine per process, so one address for every test here.
const SELF_ADDR: &str = "10.0.2.100";

static SETUP: Once = Once::new();

/// Pin our address before anything touches a socket. The engine is initialised lazily on first
/// socket use, so this must happen first -- `Once` is what orders it against tests running in
/// parallel, every one of which calls this before doing anything else.
fn setup() {
    SETUP.call_once(|| {
        std::env::set_var("TWZ_NET_ADDR", SELF_ADDR);
    });
}

// A watchdog thread was tried here and removed: it made things worse, for a reason worth keeping.
// `twz_rt_exit` calls `sys_thread_exit` for the *calling* thread only, so the compartment stays
// alive as long as any other thread does. A detached thread sleeping out a watchdog budget
// therefore holds the whole binary open for that long after `main` returns -- `unittest` waits on
// the compartment, and the run is lost to the very symptom the watchdog was meant to prevent.
// Bounding a hang has to come from not blocking indefinitely in the first place (see
// `accept_within`), not from a timer thread, until `exit` terminates a compartment outright.

/// Directories a spawned peer may live in, mirroring `unittest`'s search order.
fn peer_path() -> String {
    ["/pkg/twizzler/bin", "/initrd"]
        .iter()
        .map(|dir| format!("{}/net_test_peer", dir))
        .find(|path| std::fs::metadata(path).is_ok())
        .unwrap_or_else(|| "/pkg/twizzler/bin/net_test_peer".to_string())
}

/// Spawn the peer at `peer_addr`, talking to `target`.
fn spawn_peer(peer_addr: &str, mode: &str, target: &str, arg: &str) -> Child {
    Command::new(peer_path())
        .args([mode, target, arg])
        // Always explicit: our own TWZ_NET_ADDR would otherwise be inherited, and two stacks
        // sharing an address makes ARP pick a winner at random.
        .env("TWZ_NET_ADDR", peer_addr)
        .spawn()
        .unwrap_or_else(|e| panic!("failed to spawn {}: {}", peer_path(), e))
}

fn peer_status(mut child: Child, what: &str) -> bool {
    child
        .wait()
        .unwrap_or_else(|e| panic!("wait for peer ({}): {}", what, e))
        .success()
}

fn expect_peer_ok(child: Child, what: &str) {
    assert!(peer_status(child, what), "peer ({}) failed", what);
}

fn kevent_call(
    kq: RawFd,
    changelist: &[kevent],
    eventlist: &mut [kevent],
    timeout: Option<Duration>,
) -> usize {
    let timeout: option_duration = timeout.into();
    let res = unsafe {
        twz_rt_fd_kevent(
            kq,
            changelist.as_ptr(),
            changelist.len(),
            eventlist.as_mut_ptr(),
            eventlist.len(),
            timeout,
        )
    };
    let r: twizzler_rt_abi::Result<usize> = res.into();
    r.expect("kevent")
}

fn change(ident: RawFd, filter: i16, flags: u16) -> kevent {
    kevent {
        ident: ident as usize,
        filter,
        flags,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
        ext: [0; 4],
    }
}

/// Register `fd` for `filter` and return the kqueue. `EV_CLEAR` is the edge-triggered mode mio
/// uses; without it the registration is level-triggered.
///
/// `EV_RECEIPT` matters here and is not decoration: without it the registering call goes on to
/// wait, and an already-ready source (a connected socket is writable immediately) would have its
/// readiness reported and consumed by *this* call rather than the wait the test is about. Sizing
/// the eventlist to the changelist is what makes the receipt fill it and force an early return --
/// mio's `Selector::register` has exactly this shape.
fn register(fd: RawFd, filter: i16, clear: bool) -> RawFd {
    let kq = twizzler_rt_abi::fd::twz_rt_fd_open_kqueue(0).expect("kqueue");
    let mut flags = EV_ADD | EV_RECEIPT;
    if clear {
        flags |= EV_CLEAR;
    }
    // ONE slot, deliberately, and do not enlarge it.
    //
    // EV_RECEIPT returns the receipt without waiting, but an fd that is *already* ready yields its
    // readiness event from the same call. With room for both, that event is delivered *here* --
    // and for an EV_CLEAR (edge-triggered) registration it is then gone, so the caller's following
    // wait legitimately reports nothing. Enlarging this buffer to 4 broke
    // `clear_stream_reports_writable_once` exactly that way. A single slot keeps the receipt the
    // only thing this call can consume.
    //
    // The related bug in `net_test_peer` was the mirror image: a 4-slot buffer there *plus* an
    // `n == 1` check, so an already-readable fd was read as a failed registration. Both come from
    // treating the event count as meaningful; the count depends on the socket's state, not on
    // whether the registration succeeded. Identify the receipt, and do not give the call room to
    // swallow readiness.
    let mut out = [change(0, 0, 0); 1];
    let n = kevent_call(
        kq,
        &[change(fd, filter, flags)],
        &mut out,
        Some(Duration::ZERO),
    );
    let receipt = out[..n.min(out.len())]
        .iter()
        .find(|e| e.flags & EV_ERROR == EV_ERROR)
        .expect("expected a receipt for the registration");
    assert_eq!(
        receipt.data, 0,
        "registration failed: errno {}",
        receipt.data
    );
    kq
}

/// Wait for one readiness report, returning false on timeout.
fn wait_ready(kq: RawFd, timeout: Duration) -> bool {
    let mut out = [change(0, 0, 0); 4];
    let n = kevent_call(kq, &[], &mut out, Some(timeout));
    // Identity, not count: an EV_ERROR returned here is not readiness.
    out[..n.min(out.len())]
        .iter()
        .any(|e| e.flags & EV_ERROR == 0)
}

/// `accept()`, but fail rather than hang if nothing arrives.
///
/// A bare `accept()` blocks forever, and neither the Rust harness nor `unittest` imposes a
/// per-test timeout -- so a peer that never connects would wedge the entire suite instead of
/// failing one case. Waiting for readiness first (level-triggered, so an already-pending
/// connection still reports) means the `accept()` that follows cannot block.
fn accept_within(listener: &TcpListener, timeout: Duration, what: &str) -> std::net::TcpStream {
    let kq = register(listener.as_raw_fd(), EVFILT_READ, false);
    let ready = wait_ready(kq, timeout);
    twizzler_rt_abi::fd::twz_rt_fd_close(kq);
    assert!(
        ready,
        "no connection arrived within {:?} ({})",
        timeout, what
    );
    listener.accept().expect("accept").0
}

/// How long any single test will wait for its peer before giving up.
///
/// Generous on purpose. Eight tests run in parallel, each spawning a compartment, and on a
/// single-CPU boot that is nine compartments' worth of loading contending for one core. The
/// budget is "long enough that a pass is never in doubt", not a latency assertion -- the tests
/// that do assert on timing assert that a wait *lasted*, which slowness cannot break.
const PEER_TIMEOUT: Duration = Duration::from_secs(15);

/// Datagrams the UDP peer sends, spread over `UDP_SEND_COUNT * 150ms`.
///
/// Far more than the one the test needs, because UDP has no retransmit and the datagram has two
/// lossy points to survive: smoltcp drops one outright when the destination's link-layer address
/// is still unresolved, and net-srv's on-host delivery drops one when the receiving compartment
/// has no free rx packet -- which a loaded single-CPU boot can produce. Four was not enough:
/// `release-kvm-smp1` lost all four while every other configuration passed.
const UDP_SEND_COUNT: usize = 20;

/// How long the UDP drain must go quiet before the socket counts as drained.
///
/// `expect_peer_ok` is a send-side barrier only: the peer's last `send_to` hands the datagram to
/// its own stack, and the 150ms it sleeps before exiting does not cover the trip through net-srv
/// plus this compartment's next poll pass -- `can_recv`, and so the readiness a drain reads, only
/// goes true once that pass dispatches the frame. Draining until the first gap in that pipeline
/// therefore stops short of its end, and the datagram still to come makes the wait after it
/// legitimately ready. Waiting out a gap this long instead makes "drained" a stable state.
const UDP_SETTLE: Duration = Duration::from_millis(1500);

/// Upper bound on how long a `connect-idle` peer holds its connection open.
///
/// A cap, not a duration: the peer holds until we drop our end and falls back on this only if that
/// never comes (`wait_for_close` in the peer). Every test below therefore drops its stream before
/// waiting on the peer, and pays a poll interval instead of this whole span.
///
/// Being a cap is also what lets it exceed `PEER_TIMEOUT`, which it must: the peer has to outlast
/// the parent's accept, and an accept is allowed to take `PEER_TIMEOUT`. At the old 4s a slow
/// enough boot could have the peer hang up *before* the accept it was waiting for -- costing 4s on
/// every passing run to buy a bound that was too short for the failing one.
const HOLD_MS: u64 = 20_000;

// --- listener readiness -------------------------------------------------------------------

/// A connection waiting for accept() must be reported readable even though the client has sent no
/// data. `SmolTcpListener::can_read` used to answer `can_recv()`, which is false for an
/// established-but-silent connection, so a poller sat blocked with a connection pending.
#[test]
fn listener_reports_pending_connection_without_data() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7701").expect("bind");
    let kq = register(listener.as_raw_fd(), EVFILT_READ, false);

    let peer = spawn_peer(
        "10.0.2.101",
        "connect-idle",
        "10.0.2.100:7701",
        &HOLD_MS.to_string(),
    );

    assert!(
        wait_ready(kq, PEER_TIMEOUT),
        "listener never reported readable for a pending connection"
    );
    let stream = accept_within(&listener, PEER_TIMEOUT, "pending connection");
    drop(stream);
    expect_peer_ok(peer, "connect-idle");
}

/// How many connections `clear_listener_rearms_across_accepts` drives through the listener.
///
/// Two would be enough to catch the original bug -- with it, connection 1 reports and connection 2
/// is silent. A few more cost nothing.
const REARM_CONNECTIONS: usize = 10;

/// LISTENER-REARM. An EV_CLEAR registration on a listener must re-arm after each accept.
///
/// `accept()` swaps a fresh socket into the backlog slot, so a suppression token taken before an
/// accept used to be compared against a different socket's falling-edge counter -- `0 != 0` reads
/// as "no fall since", and the registration stayed silent forever.
///
/// The peer leaves a gap between connections precisely so each accept lands in between: were two
/// pending at once the listener's readiness would never fall, and a correct edge-triggered
/// implementation would rightly stay silent -- the test would be asserting the wrong thing.
#[test]
fn clear_listener_rearms_across_accepts() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7702").expect("bind");
    let kq = register(listener.as_raw_fd(), EVFILT_READ, true);

    let mut peer = spawn_peer(
        "10.0.2.102",
        "connect-n",
        "10.0.2.100:7702",
        &REARM_CONNECTIONS.to_string(),
    );

    // A level-triggered registration kept alongside the edge one, used with a zero timeout purely
    // as a "is another connection pending right now?" probe. An edge-triggered consumer must drain
    // until empty -- accepting exactly one per report would leave a second connection sitting in
    // the backlog with the level still high, no falling edge, and a correctly-suppressed
    // registration that then looks like the bug.
    let probe = register(listener.as_raw_fd(), EVFILT_READ, false);

    let mut accepted = 0;
    while accepted < REARM_CONNECTIONS {
        if !wait_ready(kq, PEER_TIMEOUT) {
            // Two unrelated faults both show up as silence here, and the message has to say which:
            // if the level-triggered probe reports a connection pending *right now*, the EV_CLEAR
            // registration is stuck suppressed and this is LISTENER-REARM proper; if it does not,
            // nothing ever arrived and the fault is below the readiness layer (a lost SYN, a
            // handshake stalled in SYN-RECEIVED, a peer that never got the previous close).
            let pending = wait_ready(probe, Duration::ZERO);
            let peer_exited = peer.try_wait().ok().flatten();
            panic!(
                "EV_CLEAR listener went silent after {} of {} connections (LISTENER-REARM); \
                 level says pending: {}, peer: {:?}",
                accepted, REARM_CONNECTIONS, pending, peer_exited
            );
        }
        while accepted < REARM_CONNECTIONS && wait_ready(probe, Duration::ZERO) {
            let mut stream = accept_within(&listener, PEER_TIMEOUT, "rearm accept");
            let mut buf = [0u8; 64];
            let _ = stream.read(&mut buf);
            // Explicit rather than relying on drop: the peer is blocked reading until we close,
            // and this test is about listener re-arm, not about what drop emits
            // (`dropping_a_stream_delivers_eof` covers that).
            let _ = stream.shutdown(std::net::Shutdown::Both);
            drop(stream);
            accepted += 1;
        }
    }

    expect_peer_ok(peer, "connect-n");
}

/// The basic path in both directions: accept, read what the peer sent, echo it back.
#[test]
fn accept_and_echo() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7703").expect("bind");
    let peer = spawn_peer("10.0.2.103", "connect-echo", "10.0.2.100:7703", "twizzler");

    let mut stream = accept_within(&listener, PEER_TIMEOUT, "accept_and_echo");
    let mut buf = [0u8; 8];
    stream.read_exact(&mut buf).expect("read");
    assert_eq!(&buf, b"twizzler");
    stream.write_all(&buf).expect("write");
    stream.flush().expect("flush");

    expect_peer_ok(peer, "connect-echo");
}

// --- idle sockets must not spin ----------------------------------------------------------

/// A connected socket is essentially always writable, so a level-triggered EVFILT_WRITE returns
/// instantly forever -- that is what made tokio's reactor spin a core with no forward progress.
/// Under EV_CLEAR the readiness is reported once and then must go quiet.
#[test]
fn clear_stream_reports_writable_once() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7704").expect("bind");
    let peer = spawn_peer(
        "10.0.2.104",
        "connect-idle",
        "10.0.2.100:7704",
        &HOLD_MS.to_string(),
    );
    let stream = accept_within(&listener, PEER_TIMEOUT, "writable-once");

    let kq = register(stream.as_raw_fd(), EVFILT_WRITE, true);
    assert!(
        wait_ready(kq, PEER_TIMEOUT),
        "connected socket never reported writable"
    );
    assert!(
        !wait_ready(kq, Duration::from_millis(500)),
        "EV_CLEAR write registration re-reported an unchanged writability"
    );

    drop(stream);
    expect_peer_ok(peer, "connect-idle");
}

/// An idle *readable* registration must block for the whole timeout rather than returning early
/// claiming nothing is ready -- the symptom of `mark_waiter` waking the wrong side.
#[test]
fn idle_stream_read_waits_out_its_timeout() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7705").expect("bind");
    let peer = spawn_peer(
        "10.0.2.105",
        "connect-idle",
        "10.0.2.100:7705",
        &HOLD_MS.to_string(),
    );
    let stream = accept_within(&listener, PEER_TIMEOUT, "idle-read");

    let kq = register(stream.as_raw_fd(), EVFILT_READ, false);
    let start = Instant::now();
    let ready = wait_ready(kq, Duration::from_millis(800));
    let waited = start.elapsed();
    assert!(!ready, "idle socket reported readable with no data sent");
    assert!(
        waited >= Duration::from_millis(700),
        "kevent returned after {:?}, well short of its timeout",
        waited
    );

    drop(stream);
    expect_peer_ok(peer, "connect-idle");
}

// --- close ----------------------------------------------------------------------------------

/// How long the `connect-drop` peer stays alive after dropping its stream.
///
/// What it has to cover is the gap between the drop and the engine's next poll pass putting the FIN
/// on the wire, because nothing drains the engine at compartment exit. That pass is not waiting on
/// a timer: `TcpStreamInner::drop` calls `ENGINE.wake()` right after closing the socket, so the FIN
/// goes out within a poll iteration and this is three orders of magnitude of margin on top.
///
/// It is not required to outlast our read below: the two clocks start at different times (the peer
/// drops before our accept completes), and once the FIN is on the wire the peer's exit cannot
/// retract it. That asymmetry is why this can shrink while `EOF_TIMEOUT` stays generous -- the
/// budget for *detecting* the FIN is separate from the budget for emitting it.
const LINGER_MS: u64 = 500;
const EOF_TIMEOUT: Duration = Duration::from_secs(6);

/// Dropping a `TcpStream` must emit a FIN, so the other end sees EOF.
///
/// `TcpStreamInner::drop` used to only hand its socket to the engine's tracking list, and
/// `State::Closed` is the one state `check_tracking` releases on. A stream dropped without an
/// explicit `shutdown()`, whose peer never reset it, could not get there -- so it stayed half-open
/// for the life of the process: the peer never saw EOF, the socket was never released from the
/// socket set, and its ephemeral port was never returned.
#[test]
fn dropping_a_stream_delivers_eof() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7710").expect("bind");
    let peer = spawn_peer(
        "10.0.2.110",
        "connect-drop",
        "10.0.2.100:7710",
        &LINGER_MS.to_string(),
    );

    let stream = accept_within(&listener, PEER_TIMEOUT, "connect-drop");
    let fd = stream.as_raw_fd();

    // Non-blocking reads against a deadline, rather than a blocking read that returns 0 at EOF.
    // Two reasons, both of which rule out the more obvious spellings: EOF is not visible through
    // the readiness path at all (a stream's read word is `can_recv()`, which is false once the
    // buffer is drained whether or not a FIN arrived), so `wait_ready` cannot bound the wait; and a
    // blocking read that never sees a FIN -- exactly the regression under test -- would hang the
    // whole suite, since there is no per-test timeout and a watchdog thread cannot be used (see
    // the note above).
    let deadline = Instant::now() + EOF_TIMEOUT;
    let mut payload = Vec::new();
    let mut last_err = None;
    let mut eof = false;
    while Instant::now() < deadline {
        let mut buf = [0u8; 64];
        let mut ctx = IoCtx::new(None, IoFlags::NONBLOCKING, None);
        match twz_rt_fd_pread(fd, &mut buf, &mut ctx) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(n) => payload.extend_from_slice(&buf[..n]),
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    assert!(
        eof,
        "no FIN within {:?} after the peer dropped its stream (read {:?}, last error {:?})",
        EOF_TIMEOUT, payload, last_err
    );
    assert_eq!(payload, b"bye", "peer's data did not arrive intact");

    drop(stream);
    expect_peer_ok(peer, "connect-drop");
}

// --- UDP ----------------------------------------------------------------------------------

/// How long [`diagnose_udp_timeout`] keeps sampling after the readiness wait has already given up.
///
/// Only has to separate "late" from "never": the peer finishes sending 3s in and the wait already
/// ran for `PEER_TIMEOUT`, so anything still in flight after that is not merely slow.
const UDP_DIAG_GRACE: Duration = Duration::from_secs(2);

/// Report *why* the readiness wait timed out, then panic.
///
/// The assert this replaces could not distinguish the two things it might mean, and five
/// occurrences of this flake were adjudicated without that distinction. A nonblocking read is
/// deliberately used rather than another readiness predicate: it is ground truth about whether a
/// datagram is sitting in the socket, and adding a fourth expression that decides "is this
/// readable" is exactly the drift that `stream_socket_ready`/`udp_socket_ready` exist to prevent.
///
///   read succeeds now          -- the datagram was there; readiness was never published (family B)
///   succeeds within the grace  -- delivery was merely late
///   never succeeds             -- nothing reached this socket at all (family A)
///
/// Costs nothing on a passing run: this is only reached once the wait has already failed.
fn diagnose_udp_timeout(sock: &UdpSocket, peer: Child) -> ! {
    let fd = sock.as_raw_fd();
    let mut buf = [0u8; 64];
    let mut last_err = None;

    let mut try_read = || {
        let mut ctx = IoCtx::new(None, IoFlags::NONBLOCKING, None);
        twz_rt_fd_pread(fd, &mut buf, &mut ctx)
    };

    // `Ok(0)` is not an empty datagram -- `read_from` returns it when the socket is no longer
    // open -- so the byte count is reported rather than collapsed into a bool.
    let immediate = match try_read() {
        Ok(n) => Some(n),
        Err(e) => {
            last_err = Some(e);
            None
        }
    };

    let mut late = None;
    if immediate.is_none() {
        let start = Instant::now();
        while start.elapsed() < UDP_DIAG_GRACE {
            std::thread::sleep(Duration::from_millis(50));
            match try_read() {
                Ok(n) => {
                    late = Some((n, start.elapsed()));
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
    }

    // Bounds the sends, not their delivery -- but a non-zero peer means the datagrams were never
    // sent, which is a different bug from any of the three above.
    let peer_ok = peer_status(peer, "udp-send");

    panic!(
        "UDP socket never reported an incoming datagram within {:?}. \
         peer sent {} datagrams and exited {}; \
         nonblocking read at timeout: {:?}; \
         arrived late: {:?} (grace {:?}); \
         last read error: {:?}",
        PEER_TIMEOUT,
        UDP_SEND_COUNT,
        if peer_ok { "0" } else { "NON-ZERO" },
        immediate,
        late,
        UDP_DIAG_GRACE,
        last_err,
    );
}

/// Part 1 bug 1: UDP wait words were only ever set, never cleared, so once a socket had received
/// anything it claimed to be readable forever and async readers spun. After draining the one
/// datagram, a readiness wait must actually block.
#[test]
fn udp_stops_reporting_readable_once_drained() {
    setup();
    // Bound to our specific address, not the wildcard: `UdpSocket::bind` hands smoltcp
    // `(addr, port)`, whose `From` impl yields `addr: Some(0.0.0.0)` rather than `None`, and
    // `udp::Socket::accepts` then rejects every datagram whose destination is not literally
    // 0.0.0.0. Wildcard UDP binds receive nothing -- a real bug, but a separate one, and this
    // test is about readiness rather than binding.
    let sock = UdpSocket::bind("10.0.2.100:7706").expect("bind");
    let kq = register(sock.as_raw_fd(), EVFILT_READ, false);
    let peer = spawn_peer(
        "10.0.2.106",
        "udp-send",
        "10.0.2.100:7706",
        &UDP_SEND_COUNT.to_string(),
    );

    if !wait_ready(kq, PEER_TIMEOUT) {
        diagnose_udp_timeout(&sock, peer);
    }
    // Let the peer finish sending before draining. Its exit only bounds the sends, not their
    // delivery, so the drain below waits out `UDP_SETTLE` rather than the first gap.
    expect_peer_ok(peer, "udp-send");

    let mut received = 0;
    let mut buf = [0u8; 64];
    while wait_ready(kq, UDP_SETTLE) {
        let (n, _from) = sock.recv_from(&mut buf).expect("recv");
        assert!(buf[..n].starts_with(b"ping"), "unexpected datagram");
        received += 1;
    }
    assert!(received > 0, "readiness reported but nothing to receive");

    let start = Instant::now();
    let ready = wait_ready(kq, Duration::from_millis(800));
    // Reporting how late it was is what separates the two explanations if this ever fires again: a
    // straggling datagram (readable, with something to receive) from the regression this test is
    // about (readable, with nothing behind it).
    assert!(
        !ready,
        "drained UDP socket reported readable again after {:?}, following a {:?} quiet window ({} datagrams drained)",
        start.elapsed(),
        UDP_SETTLE,
        received
    );
    assert!(
        start.elapsed() >= Duration::from_millis(700),
        "UDP readiness wait returned early"
    );
}

// --- multiple compartments ----------------------------------------------------------------

/// Connecting to a port nobody is listening on must be refused rather than hang.
///
/// The bound listener is not incidental: it forces this compartment's engine up so that
/// `10.0.2.100` is a live address with a stack behind it. Without it the peer's SYN would go
/// unanswered and the test would measure a timeout instead of a refusal.
#[test]
fn connect_to_closed_port_is_refused() {
    setup();
    let _up = TcpListener::bind("0.0.0.0:7707").expect("bind");
    let peer = spawn_peer("10.0.2.107", "connect-idle", "10.0.2.100:7799", "100");
    assert!(
        !peer_status(peer, "connect to closed port"),
        "connecting to a closed port reported success"
    );
}

/// A connection between two compartments must survive a *third* compartment holding a live net
/// client. This is the shape that used to break outright: before per-client MACs every client saw
/// every frame, and the idle one's smoltcp answered each segment it had no socket for with an RST.
#[test]
fn stream_survives_a_third_networked_compartment() {
    setup();
    let holder_listener = TcpListener::bind("0.0.0.0:7708").expect("bind holder listener");
    let holder = spawn_peer(
        "10.0.2.108",
        "connect-idle",
        "10.0.2.100:7708",
        &HOLD_MS.to_string(),
    );
    let held = accept_within(&holder_listener, PEER_TIMEOUT, "third-compartment holder");

    // With the holder's stack live and idle, run a full exchange with a different peer.
    let listener = TcpListener::bind("0.0.0.0:7709").expect("bind");
    let peer = spawn_peer("10.0.2.109", "connect-echo", "10.0.2.100:7709", "coexist");

    let mut stream = accept_within(&listener, PEER_TIMEOUT, "coexist echo");
    let mut buf = [0u8; 7];
    stream.read_exact(&mut buf).expect("read");
    assert_eq!(&buf, b"coexist");
    stream.write_all(&buf).expect("write");
    stream.flush().expect("flush");

    expect_peer_ok(peer, "connect-echo alongside a third compartment");
    // Explicit, and it has to come before the wait: the holder holds until we close, so leaving
    // this to end-of-scope would leave it waiting out `HOLD_MS` with us waiting on it. The echo
    // above is what this test is about, and it has already happened with the holder live.
    drop(held);
    expect_peer_ok(holder, "connect-idle holder");
}

fn main() {
    println!("net_test: run with --test");
}

// --- coverage the shapes above do not reach --------------------------------------------------

/// The byte a bulk transfer carries at offset `i`. Must match `net_test_peer`'s copy.
fn bulk_byte(i: usize) -> u8 {
    (i % 251) as u8
}

/// Size of the bulk transfer. Chosen to exceed a single segment and a default window by enough to
/// force segmentation, window updates and multiple poll passes -- everything else in this file
/// moves eight bytes, which all fit in one segment and never exercise any of that.
const BULK_LEN: usize = 64 * 1024;

/// Closing a just-accepted connection must deliver a FIN.
///
/// The regression test for the accept-in-SYN-RECEIVED bug. `accept()` used to hand back a socket
/// whose handshake had not finished (`is_active()` is true in SYN-RECEIVED), and closing one in
/// that state left smoltcp reading the handshake's ACK as an ACK of a FIN it had never sent: the
/// socket went to FIN-WAIT-2, nothing reached the wire, and the peer hung until its cap.
///
/// Distinct from `dropping_a_stream_delivers_eof`, which closes the *connecting* side after it has
/// sent data. This one closes the *accepted* side with no I/O at all, which is the only shape that
/// reaches the bug -- the neighbours all hold their stream long enough for the handshake to land.
#[test]
fn closing_a_just_accepted_stream_delivers_eof() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7711").expect("bind");
    let peer = spawn_peer(
        "10.0.2.111",
        "connect-idle",
        "10.0.2.100:7711",
        &HOLD_MS.to_string(),
    );

    let stream = accept_within(&listener, PEER_TIMEOUT, "just-accepted close");
    // No read, no write, no shutdown: straight to close, while the handshake is at its youngest.
    drop(stream);

    // connect-idle exits nonzero if it hit its cap without seeing EOF, so this is the assertion --
    // and it fails outright rather than merely running slowly, which is how the bug used to read.
    expect_peer_ok(peer, "connect-idle after immediate close");
}

/// A transfer larger than one segment must arrive intact and in order.
#[test]
fn bulk_transfer_arrives_intact() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7713").expect("bind");
    let peer = spawn_peer(
        "10.0.2.113",
        "connect-recv",
        "10.0.2.100:7713",
        &BULK_LEN.to_string(),
    );

    let mut stream = accept_within(&listener, PEER_TIMEOUT, "bulk transfer");
    let data: Vec<u8> = (0..BULK_LEN).map(bulk_byte).collect();
    stream.write_all(&data).expect("write bulk");
    stream.flush().expect("flush");
    // The close is part of the test: the peer requires EOF at exactly BULK_LEN, so the queued data
    // has to drain ahead of the FIN rather than being cut off by it.
    drop(stream);

    expect_peer_ok(peer, "connect-recv");
}

/// Shutting down the write half must deliver EOF without closing the other direction.
///
/// The request/response shape: the peer says "that is the whole request" with `shutdown(Write)` and
/// still expects its answer back. A close that tore down both directions would pass every other
/// test here and break this one.
#[test]
fn half_close_still_allows_a_reply() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7714").expect("bind");
    let peer = spawn_peer(
        "10.0.2.114",
        "connect-halfclose",
        "10.0.2.100:7714",
        "request",
    );

    let stream = accept_within(&listener, PEER_TIMEOUT, "half close");
    let fd = stream.as_raw_fd();

    // Read to EOF the bounded way, for the reason `dropping_a_stream_delivers_eof` spells out: EOF
    // is not visible through the readiness path, and a blocking read that never sees the peer's
    // half-close -- the regression this guards -- would hang the suite.
    let deadline = Instant::now() + EOF_TIMEOUT;
    let mut request = Vec::new();
    let mut eof = false;
    while Instant::now() < deadline {
        let mut buf = [0u8; 64];
        let mut ctx = IoCtx::new(None, IoFlags::NONBLOCKING, None);
        match twz_rt_fd_pread(fd, &mut buf, &mut ctx) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(n) => request.extend_from_slice(&buf[..n]),
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    assert!(
        eof,
        "shutdown(Write) on the peer never delivered EOF (read {:?})",
        request
    );
    assert_eq!(request, b"request", "half-closed request arrived wrong");

    // The half we were never told about must still work.
    let mut stream = stream;
    stream
        .write_all(b"request")
        .expect("reply after half close");
    stream.flush().expect("flush");
    drop(stream);

    expect_peer_ok(peer, "connect-halfclose");
}

/// How many pings `udp_round_trip_replies_to_sender` lets its peer try. Same loss reasoning as
/// `UDP_SEND_COUNT`, but now either direction can drop one, so the peer retries until answered.
const UDP_ECHO_ATTEMPTS: usize = 20;

/// A datagram must round-trip, and `recv_from` must name the sender well enough to answer it.
///
/// The existing UDP test only ever receives, and discards the address it receives from; nothing
/// covered sending a datagram or the address being right. Replying to whatever `recv_from` reported
/// tests both at once: a wrong source address means the pong goes nowhere and the peer fails.
#[test]
fn udp_round_trip_replies_to_sender() {
    setup();
    // Our own address, not the wildcard: a 0.0.0.0 UDP bind currently receives nothing. See the
    // note in `udp_stops_reporting_readable_once_drained`.
    let sock = UdpSocket::bind("10.0.2.100:7712").expect("bind");
    let kq = register(sock.as_raw_fd(), EVFILT_READ, false);
    let mut peer = spawn_peer(
        "10.0.2.112",
        "udp-echo",
        "10.0.2.100:7712",
        &UDP_ECHO_ATTEMPTS.to_string(),
    );

    // Keep answering until the peer is satisfied and exits, rather than replying once and waiting:
    // if that one pong is lost the peer pings again, and nobody would be listening.
    let deadline = Instant::now() + PEER_TIMEOUT;
    let mut answered = 0;
    let status = loop {
        if let Some(status) = peer.try_wait().expect("try_wait udp-echo") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "udp-echo peer never finished ({} pings answered)",
            answered
        );
        if !wait_ready(kq, Duration::from_millis(200)) {
            continue;
        }
        let mut buf = [0u8; 64];
        let (n, from) = sock.recv_from(&mut buf).expect("recv");
        assert!(buf[..n].starts_with(b"ping"), "unexpected datagram");
        assert_eq!(
            from.ip(),
            "10.0.2.112".parse::<std::net::IpAddr>().unwrap(),
            "recv_from reported the wrong sender"
        );
        sock.send_to(b"pong", from).expect("reply");
        answered += 1;
    };

    assert!(answered > 0, "peer exited before any ping arrived");
    assert!(status.success(), "udp-echo peer failed");
}

// --- receive flags ---------------------------------------------------------------------------

/// A peek returns the queued bytes without consuming them or the socket's readability, and at end
/// of stream it returns 0 like a read.
#[test]
fn peek_leaves_stream_data_queued() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7715").expect("bind");
    let peer = spawn_peer(
        "10.0.2.115",
        "connect-drop",
        "10.0.2.100:7715",
        &LINGER_MS.to_string(),
    );
    let mut stream = accept_within(&listener, PEER_TIMEOUT, "peek");

    let kq = register(stream.as_raw_fd(), EVFILT_READ, false);
    assert!(wait_ready(kq, PEER_TIMEOUT), "no data to peek at");
    let mut peeked = [0u8; 3];
    assert_eq!(stream.peek(&mut peeked).expect("peek"), 3);
    assert_eq!(&peeked, b"bye");
    let mut short = [0u8; 2];
    assert_eq!(stream.peek(&mut short).expect("short peek"), 2);
    assert_eq!(&short, b"by");
    assert!(
        wait_ready(kq, Duration::from_millis(500)),
        "a peek consumed the readiness"
    );

    let mut buf = [0u8; 3];
    stream.read_exact(&mut buf).expect("read");
    assert_eq!(buf, peeked);

    assert_eq!(stream.peek(&mut buf).expect("peek at EOF"), 0);
    assert_eq!(stream.read(&mut buf).expect("read at EOF"), 0);
    twizzler_rt_abi::fd::twz_rt_fd_close(kq);
    expect_peer_ok(peer, "connect-drop");
}

/// How many 100-byte segments the `connect-trickle` peer sends.
const TRICKLE_PIECES: usize = 6;

/// A wait-all read spans segments: it returns only once the buffer is full or the stream ends.
#[test]
fn waitall_read_spans_segments() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7716").expect("bind");
    let peer = spawn_peer(
        "10.0.2.116",
        "connect-trickle",
        "10.0.2.100:7716",
        &TRICKLE_PIECES.to_string(),
    );
    let stream = accept_within(&listener, PEER_TIMEOUT, "wait-all");
    let fd = stream.as_raw_fd();
    let total = TRICKLE_PIECES * 100;

    // All but the last 50 bytes in one call, then a request the stream ends inside of.
    let mut buf = vec![0u8; total + 50];
    let mut ctx = IoCtx::new(None, IoFlags::WAITALL, None);
    let n = twz_rt_fd_pread(fd, &mut buf[..total - 50], &mut ctx).expect("wait-all read");
    assert_eq!(
        n,
        total - 50,
        "wait-all read returned before its buffer was full"
    );
    let mut ctx = IoCtx::new(None, IoFlags::WAITALL, None);
    let n = twz_rt_fd_pread(fd, &mut buf[total - 50..], &mut ctx).expect("wait-all read to EOF");
    assert_eq!(n, 50, "wait-all read did not stop at end of stream");
    assert!(
        (0..total).all(|i| buf[i] == bulk_byte(i)),
        "pattern mismatch"
    );
    expect_peer_ok(peer, "connect-trickle");
}

/// A datagram peeked at is still there, whole, for the receive that follows.
#[test]
fn udp_peek_leaves_the_datagram() {
    setup();
    let sock = UdpSocket::bind("10.0.2.100:7717").expect("bind");
    let kq = register(sock.as_raw_fd(), EVFILT_READ, false);
    let peer = spawn_peer(
        "10.0.2.117",
        "udp-send",
        "10.0.2.100:7717",
        &UDP_SEND_COUNT.to_string(),
    );
    if !wait_ready(kq, PEER_TIMEOUT) {
        diagnose_udp_timeout(&sock, peer);
    }
    let (mut peeked, mut buf) = ([0u8; 64], [0u8; 64]);
    let (pn, pfrom) = sock.peek_from(&mut peeked).expect("peek_from");
    assert!(
        wait_ready(kq, Duration::from_millis(500)),
        "a peek consumed the readiness"
    );
    let (n, from) = sock.recv_from(&mut buf).expect("recv_from");
    assert_eq!((&peeked[..pn], pfrom), (&buf[..n], from));
    expect_peer_ok(peer, "udp-send");
    twizzler_rt_abi::fd::twz_rt_fd_close(kq);
}

// --- timeouts --------------------------------------------------------------------------------

use twizzler_rt_abi::{
    bindings::{IO_REGISTER_ADDR, IO_REGISTER_READTIMEOUT, IO_REGISTER_WRITETIMEOUT},
    io::{twz_rt_fd_get_config, twz_rt_fd_set_config},
};

/// The timeout every test below sets, and so the least a timed-out call may have taken.
const IO_TIMEOUT: Duration = Duration::from_millis(300);

/// std documents either kind for an expired socket timeout.
fn is_timeout(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{TimedOut, WouldBlock};
    matches!(e.kind(), WouldBlock | TimedOut)
}

/// A read with nothing to read gives up after the read timeout, and the stream carries on working
/// in both directions afterwards.
#[test]
fn read_timeout_fires_and_the_stream_survives() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7718").expect("bind");
    let peer = spawn_peer("10.0.2.118", "connect-echo", "10.0.2.100:7718", "timeouts");
    let mut stream = accept_within(&listener, PEER_TIMEOUT, "read timeout");
    let mut buf = [0u8; 8];
    stream.read_exact(&mut buf).expect("read");

    stream.set_read_timeout(Some(IO_TIMEOUT)).expect("set");
    assert_eq!(stream.read_timeout().expect("get"), Some(IO_TIMEOUT));
    let start = Instant::now();
    // The peer is waiting for its echo, so nothing more is coming.
    let err = stream.read(&mut [0u8; 8]).expect_err("read returned");
    assert!(is_timeout(&err), "read failed with {err}");
    assert!(start.elapsed() >= IO_TIMEOUT, "read gave up early");

    stream
        .write_all(&buf)
        .expect("write after a timed-out read");
    expect_peer_ok(peer, "connect-echo");
    stream.set_read_timeout(None).expect("clear");
    assert_eq!(stream.read_timeout().expect("get"), None);
    assert_eq!(
        stream.read(&mut buf).expect("read after a timed-out read"),
        0
    );
}

/// accept() is bounded by the listener's read timeout, set here before the bind, as a C program
/// sets it. The bind is to port 0, which has to come back as a port.
#[test]
fn accept_timeout_fires() {
    use twizzler_rt_abi::fd::{
        twz_rt_fd_open_socket, twz_rt_fd_open_socket_accept, twz_rt_fd_socket_rebind, ProtKind,
        SocketAddress,
    };
    setup();
    let fd = twz_rt_fd_open_socket(0, ProtKind::Stream).expect("socket");
    let millis = IO_TIMEOUT.as_millis() as u64;
    twz_rt_fd_set_config(fd, IO_REGISTER_READTIMEOUT, millis).expect("set");
    let any: std::net::SocketAddr = "0.0.0.0:0".parse().unwrap();
    twz_rt_fd_socket_rebind(fd, any.into(), 0, ProtKind::Stream).expect("bind");
    let bound = twz_rt_fd_get_config::<SocketAddress>(fd, IO_REGISTER_ADDR).expect("address");
    assert_ne!(std::net::SocketAddr::from(bound).port(), 0);

    let start = Instant::now();
    let err = twz_rt_fd_open_socket_accept(fd, 0).expect_err("accepted a connection nobody made");
    assert_eq!(err, twizzler_rt_abi::error::TwzError::WOULD_BLOCK);
    assert!(start.elapsed() >= IO_TIMEOUT, "accept gave up early");
    twizzler_rt_abi::fd::twz_rt_fd_close(fd);
}

/// How long the `connect-stall` peer leaves its socket unread. It has to outlast the accept, the
/// writes that fill both buffers and the timeout itself, on a loaded boot.
const STALL_MS: u64 = 5000;

/// A write the peer's full window is holding back gives up after the write timeout.
#[test]
fn write_timeout_fires_under_backpressure() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7720").expect("bind");
    let peer = spawn_peer(
        "10.0.2.120",
        "connect-stall",
        "10.0.2.100:7720",
        &STALL_MS.to_string(),
    );
    let mut stream = accept_within(&listener, PEER_TIMEOUT, "write timeout");
    let fd = stream.as_raw_fd();
    // Through the register: std's `set_write_timeout` does not name this one.
    let millis = IO_TIMEOUT.as_millis() as u64;
    twz_rt_fd_set_config(fd, IO_REGISTER_WRITETIMEOUT, millis).expect("set");
    assert_eq!(
        twz_rt_fd_get_config::<u64>(fd, IO_REGISTER_WRITETIMEOUT),
        Ok(millis)
    );
    // The C library's shape of the same register.
    let c_shape = twz_rt_fd_get_config::<option_duration>(fd, IO_REGISTER_WRITETIMEOUT).unwrap();
    assert_eq!(
        (
            c_shape.is_some,
            c_shape.dur.seconds,
            c_shape.dur.nanos as u128
        ),
        (1, 0, IO_TIMEOUT.as_nanos())
    );
    assert_eq!(stream.read_timeout().expect("get"), None);

    let chunk = [0u8; 16384];
    let mut written = 0;
    let (err, waited) = loop {
        let start = Instant::now();
        match stream.write(&chunk) {
            Ok(n) => written += n,
            Err(e) => break (e, start.elapsed()),
        }
        assert!(written < 4 << 20, "no backpressure after {written} bytes");
    };
    assert!(
        is_timeout(&err),
        "write failed with {err} after {written} bytes"
    );
    assert!(waited >= IO_TIMEOUT, "write gave up early");
    drop(stream);
    expect_peer_ok(peer, "connect-stall");
}

/// A connect nobody answers gives up after the socket's write timeout, which is the register
/// `connect_timeout` is meant to set.
#[test]
fn connect_to_a_dead_address_times_out() {
    use twizzler_rt_abi::fd::{twz_rt_fd_open_socket, twz_rt_fd_socket_reconnect, ProtKind};
    setup();
    let fd = twz_rt_fd_open_socket(0, ProtKind::Stream).expect("socket");
    let millis = IO_TIMEOUT.as_millis() as u64;
    twz_rt_fd_set_config(fd, IO_REGISTER_WRITETIMEOUT, millis).expect("set");
    // On our subnet, so the stack asks for it by ARP, and nobody has it.
    let dead: std::net::SocketAddr = "10.0.2.240:7799".parse().unwrap();
    let start = Instant::now();
    let err = twz_rt_fd_socket_reconnect(fd, dead.into(), 0, ProtKind::Stream)
        .expect_err("connected to an address nobody has");
    assert_eq!(err, twizzler_rt_abi::error::TwzError::TIMED_OUT);
    assert!(start.elapsed() >= IO_TIMEOUT, "connect gave up early");
    twizzler_rt_abi::fd::twz_rt_fd_close(fd);
}

// --- accept backlog --------------------------------------------------------------------------

/// Accept `count` connections that all arrive at once, slower than they arrive, and require every
/// one to be served: none reset, none lost, none twice. The peer fails if any connect or echo does.
fn serve_burst(port: u16, peer_addr: &str, count: usize) {
    setup();
    let listener = TcpListener::bind(("0.0.0.0", port)).expect("bind");
    let peer = spawn_peer(
        peer_addr,
        "connect-burst",
        &format!("10.0.2.100:{port}"),
        &count.to_string(),
    );
    let mut seen = vec![false; count];
    for _ in 0..count {
        // Long enough for a connection whose first SYN was dropped to come back.
        let mut stream = accept_within(&listener, 2 * PEER_TIMEOUT, "burst");
        stream.set_read_timeout(Some(PEER_TIMEOUT)).expect("set");
        let mut id = [0u8; 4];
        stream.read_exact(&mut id).expect("read");
        let n = u32::from_be_bytes(id) as usize;
        assert!(
            n < count && !seen[n],
            "connection {n} is unknown or came twice"
        );
        seen[n] = true;
        stream.write_all(&id).expect("write");
        std::thread::sleep(Duration::from_millis(5));
    }
    expect_peer_ok(peer, "connect-burst");
}

/// A burst that fits in the listener's limit on connections not yet accepted.
#[test]
fn burst_of_64_connections_is_served() {
    serve_burst(7721, "10.0.2.121", 64);
}

/// A burst over the limit: the excess SYNs are dropped, not reset, and come back by retransmission.
#[test]
fn burst_of_200_connections_is_served() {
    serve_burst(7722, "10.0.2.122", 200);
}

// --- non-blocking accept, release of ports and sockets ------------------------------------------

/// accept() on a non-blocking listener with nothing pending returns at once. The read timeout
/// bounds the call if the flag is ignored.
#[test]
fn nonblocking_accept_does_not_wait() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7730").expect("bind");
    twz_rt_fd_set_config(listener.as_raw_fd(), IO_REGISTER_READTIMEOUT, 5000u64).expect("set");
    listener.set_nonblocking(true).expect("set_nonblocking");
    let start = Instant::now();
    listener
        .accept()
        .expect_err("accepted a connection nobody made");
    let waited = start.elapsed();
    assert!(
        waited < Duration::from_millis(2500),
        "accept waited {waited:?}"
    );
}

/// Whether a peer at `peer_addr` can bind `port` (`proto` is `tcp` or `udp`), trying for a while:
/// a datagram socket's port comes back only once the engine has released the socket.
fn peer_can_bind(peer_addr: &str, port: u16, proto: &str, tries: usize) -> bool {
    (0..tries).any(|i| {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(500));
        }
        let peer = spawn_peer(peer_addr, "bind", &format!("{peer_addr}:{port}"), proto);
        peer_status(peer, "bind")
    })
}

/// A listener holds its port against every other process until it is dropped, and not after.
#[test]
fn dropped_listener_gives_its_port_back() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7731").expect("bind");
    assert!(
        !peer_can_bind("10.0.2.131", 7731, "tcp", 1),
        "two processes bound one port"
    );
    drop(listener);
    assert!(
        peer_can_bind("10.0.2.132", 7731, "tcp", 1),
        "the port of a dropped listener stayed taken"
    );
}

/// How long the peer of the test below waits to be reset before it reports failure.
const RESET_HOLD_MS: u64 = 8000;

/// Dropping a listener resets the connections nobody accepted; the peer must see that rather than
/// a connection that stays open.
#[test]
fn dropping_a_listener_resets_what_it_never_accepted() {
    setup();
    let listener = TcpListener::bind("0.0.0.0:7733").expect("bind");
    let peer = spawn_peer(
        "10.0.2.135",
        "connect-reset",
        "10.0.2.100:7733",
        &RESET_HOLD_MS.to_string(),
    );
    let kq = register(listener.as_raw_fd(), EVFILT_READ, false);
    let ready = wait_ready(kq, PEER_TIMEOUT);
    twizzler_rt_abi::fd::twz_rt_fd_close(kq);
    assert!(ready, "the peer never connected");
    drop(listener);
    expect_peer_ok(peer, "connect-reset against a dropped listener");
}

/// The same for a datagram socket.
#[test]
fn dropped_udp_socket_gives_its_port_back() {
    setup();
    let sock = UdpSocket::bind("0.0.0.0:7732").expect("bind");
    assert!(
        !peer_can_bind("10.0.2.133", 7732, "udp", 1),
        "two processes bound one port"
    );
    drop(sock);
    assert!(
        peer_can_bind("10.0.2.134", 7732, "udp", 6),
        "the port of a dropped socket stayed taken"
    );
}

/// A listener cannot be bound to an address this process does not have.
#[test]
fn bind_to_a_foreign_address_fails() {
    setup();
    TcpListener::bind("10.0.2.77:7734").expect_err("bound an address that is not ours");
    TcpListener::bind((SELF_ADDR, 7734)).expect("bind our own address");
    TcpListener::bind("127.0.0.1:7735").expect("bind loopback");
}

// --- loopback --------------------------------------------------------------------------------

/// A connection another process makes to a loopback address arrives here, at the process that
/// holds the port. The listener is bound to loopback as well.
#[test]
fn loopback_connect_from_another_process_arrives() {
    setup();
    let listener = TcpListener::bind("127.0.0.1:7740").expect("bind");
    let peer = spawn_peer("10.0.2.140", "connect-echo", "127.0.0.1:7740", "loopback");
    let mut stream = accept_within(&listener, PEER_TIMEOUT, "loopback");
    let mut buf = [0u8; 8];
    stream.read_exact(&mut buf).expect("read");
    assert_eq!(&buf, b"loopback");
    stream.write_all(&buf).expect("write");
    expect_peer_ok(peer, "connect-echo over loopback");
}

/// A connection to a loopback port is refused while no process holds the port, and reaches the
/// process that does once there is one. The stream's peer address is that process's own.
#[test]
fn loopback_connect_finds_the_process_holding_the_port() {
    use twizzler_rt_abi::{
        error::{ResourceError, TwzError},
        fd::{twz_rt_fd_open_socket_connect, ProtKind},
    };
    setup();
    let target: std::net::SocketAddr = "127.0.0.1:7741".parse().unwrap();
    let err = twz_rt_fd_open_socket_connect(target.into(), 0, ProtKind::Stream)
        .expect_err("connected to a port nobody holds");
    assert_eq!(err, TwzError::from(ResourceError::Refused));

    let peer = spawn_peer("10.0.2.141", "serve-echo", "127.0.0.1:7741", "15000");
    let deadline = Instant::now() + PEER_TIMEOUT;
    let mut stream = loop {
        match std::net::TcpStream::connect(target) {
            Ok(stream) => break stream,
            Err(e) => {
                assert!(Instant::now() < deadline, "the peer never listened: {e}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    assert_eq!(
        stream.peer_addr().expect("peer address").to_string(),
        "10.0.2.141:7741"
    );
    stream.write_all(b"loopback").expect("write");
    let mut buf = [0u8; 8];
    stream.read_exact(&mut buf).expect("read");
    assert_eq!(&buf, b"loopback");
    drop(stream);
    expect_peer_ok(peer, "serve-echo on loopback");
}

/// A stack cannot connect to itself, so a loopback connection to a port this process holds fails
/// at once instead of waiting for an answer that cannot come.
#[test]
fn loopback_connect_to_our_own_port_is_an_error() {
    use twizzler_rt_abi::fd::{twz_rt_fd_open_socket_connect, ProtKind};
    setup();
    let _listener = TcpListener::bind("0.0.0.0:7742").expect("bind");
    let target: std::net::SocketAddr = "127.0.0.1:7742".parse().unwrap();
    let err = twz_rt_fd_open_socket_connect(target.into(), 0, ProtKind::Stream)
        .expect_err("connected to ourselves");
    assert_eq!(err, twizzler_rt_abi::error::TwzError::NOT_SUPPORTED);
}
