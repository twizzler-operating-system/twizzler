use std::{
    collections::{HashMap, HashSet},
    io::ErrorKind,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::JoinHandle,
    usize,
};

use secgate::{
    util::{Descriptor, Handle},
    TwzError,
};
use smoltcp::{
    iface::{Config, Interface, PollIngressSingleResult, PollResult, SocketHandle, SocketSet},
    socket::{
        dns::Socket as DnsSocket,
        // NOTE: this shadows the `Socket` *enum*. A bare `Socket` in this file means
        // `tcp::Socket`, so anything that wants the enum -- `SocketSet::get`/`get_mut`
        // turbofishes, `socket_readiness`'s parameter -- must spell out
        // `smoltcp::socket::Socket`.
        tcp::{Socket, State},
        udp::Socket as SmolUdpSocket,
    },
    time::{Duration, Instant},
    wire::{
        EthernetFrame, EthernetProtocol, IpAddress, IpCidr, IpEndpoint, IpProtocol, Ipv4Address,
        Ipv4Packet, Ipv6Address, Ipv6Packet, TcpPacket,
    },
};
use twizzler_abi::syscall::{
    sys_thread_sync, ThreadSync, ThreadSyncFlags, ThreadSyncReference, ThreadSyncSleep,
    ThreadSyncWake,
};
use twizzler_net::{
    net_alloc_port, net_port_owner, net_release_port, NetClient, NetClientConfig,
};
use twizzler_rt_abi::bindings::{wait_kind, WAIT_READ, WAIT_WRITE};

use super::smoltcp::{SocketBuffer, RX_BUF_SIZE, TX_BUF_SIZE};

pub struct Engine {
    pub(super) core: Arc<Mutex<Core>>,
    notify: Arc<AtomicU64>,
    _polling_thread: JoinHandle<()>,
    nc_handle: Descriptor,
    /// The address net-srv knows this client by.
    nc_addr: std::net::IpAddr,
}

#[derive(Clone, Copy)]
pub(crate) enum SockKind {
    Tcp,
    Udp,
}

/// What a blocked call waits for. `Core::unblocked` must be true whenever the call's closure would
/// return something other than `WouldBlock`, or the call sleeps through its own event.
#[derive(Clone, Copy)]
pub(crate) enum Blocked {
    Read(SocketHandle),
    Write(SocketHandle),
    Connect(SocketHandle),
    Accept(u16),
}

struct Sleeper {
    on: Blocked,
    cv: Condvar,
    /// Set when notified, cleared before each wait: one wake per sleep, not one per poll.
    notified: AtomicBool,
}

/// Wakes owed by a `Core::poll`, made once `core` is released.
#[derive(Default)]
pub(crate) struct Deferred {
    words: Vec<Arc<AtomicU64>>,
    sleepers: Vec<Arc<Sleeper>>,
    rings: Vec<twizzler_net::Ring>,
}

impl Deferred {
    fn run(self) {
        for s in &self.sleepers {
            s.cv.notify_one();
        }
        for r in self.rings {
            r.ring();
        }
        if !self.words.is_empty() {
            let mut ops: Vec<ThreadSync> = self
                .words
                .iter()
                .map(|w| {
                    ThreadSync::new_wake(ThreadSyncWake::new(
                        ThreadSyncReference::Virtual(&**w),
                        usize::MAX,
                    ))
                })
                .collect();
            let _ = sys_thread_sync(&mut ops, None);
        }
    }
}

/// Identity of a readiness source. Usually one socket -- but a listener's is the OR over the
/// connections waiting to be accepted, which come and go, so no individual `SocketHandle` can name
/// the thing a poller registered against.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum WaitKey {
    Sock(SocketHandle),
    Group(u64),
}

/// A listening socket is readable exactly when `accept()` will return a connection for it: an
/// established one. Not `is_active()`, which smoltcp makes true from SynReceived onward -- see the
/// handshake note at the bottom.
///
/// Deliberately a state predicate rather than an event, so the readiness cannot be lost between the
/// poll pass that observes it and the `accept()` that consumes it. `SmolTcpListener::can_read` must
/// agree with this: a live check that disagrees with the published word is what makes an
/// edge-triggered consumer wait for an edge that already happened.
///
/// It must *not* also cover "this socket has broken and needs rebinding" (`!is_open()`,
/// `!is_listening()`), which is what the old retire-on-first-connection branch in `poll` tested
/// for. Those are maintenance, not readiness: advertising them makes a poller report readable while
/// `accept()` finds nothing active, takes its repair branch, and blocks -- an outright hang, which
/// is how this was found. The repair still happens, in `reap_pending` on every `Core::poll`.
///
/// Excluding SYN-RECEIVED is the handshake note. `is_active()` is already true there, which offers
/// up a connection whose handshake has not finished; closing such a socket is unrecoverable, and
/// still is as of smoltcp 0.13.1 (re-checked on upgrade, line numbers from its `socket/tcp.rs`):
/// `close()` moves SYN-RECEIVED straight to FIN-WAIT-1 (1077), and `(sent_syn, sent_fin)` is
/// derived from the *current state* rather than from history (1566), so FIN-WAIT-1 reports "sent a
/// FIN, no outstanding SYN". The still-unacknowledged SYN is now invisible, `tx_buffer_start_seq`
/// is one too low (1780), and when the handshake's ACK finally arrives it satisfies
/// `tx_buffer.len() + 1 == ack_len` and is read as an ACK *of a FIN that was never transmitted*
/// (1787). The socket settles in FIN-WAIT-2 (1941), no FIN ever reaches the wire, and the peer
/// waits for an EOF that cannot come.
///
/// Waiting for the handshake closes that window and is what accept() is supposed to mean anyway.
/// The connection stays pending meanwhile, and the transition to ESTABLISHED happens inside a poll
/// pass, which republishes readiness -- so a waiter still gets its edge. A handshake that never
/// completes is reaped by `HALF_OPEN_TIMEOUT`.
fn listener_socket_ready(socket: &Socket<'_>) -> bool {
    socket.is_active() && socket.state() != State::SynReceived
}

/// Read-readiness of a connected stream: bytes buffered, or a close that makes the next read
/// return `Ok(0)` rather than block. Dropping the second term -- as bare `can_recv()` does --
/// leaves a poller asleep on a half-closed connection, waiting for data that by definition will
/// never arrive.
///
/// Call this from `read`'s branch condition, from `can_read`, and from `socket_readiness`, exactly
/// as `listener_socket_ready` is called from the listener's three. A readiness check that disagrees
/// with the read it predicts is the bug; one function is what stops the two drifting apart again.
/// In `read`'s EOF arm `can_recv()` is already false, so the call reduces to the close term.
///
/// `rx_shutdown` is per-fd state rather than socket state, so it cannot be read from a `&Socket`
/// and has to be passed. `socket_readiness` has no fd to read it from and passes `false`; see the
/// note there.
///
/// The pre-connection states are excluded because `may_recv()` is false there too, and a socket
/// still completing its handshake is not at EOF. No current path exposes an fd in `SynSent` --
/// nonblocking `connect` returns `InProgress` before constructing one -- so this is presently
/// belt-and-braces, and worth keeping for the nonblocking-connect implementation that would.
pub(super) fn stream_socket_ready(socket: &Socket<'_>, rx_shutdown: bool) -> bool {
    socket.can_recv()
        || ((!socket.may_recv() || rx_shutdown)
            && socket.state() != State::SynReceived
            && socket.state() != State::SynSent)
}

/// Read-readiness of a datagram socket, on the same contract as `stream_socket_ready`.
pub(super) fn udp_socket_ready(socket: &SmolUdpSocket<'_>, rx_shutdown: bool) -> bool {
    socket.can_recv() || !socket.is_open() || rx_shutdown
}

/// Number of entries in `Core::tracking`, readable without taking the core lock.
///
/// The poll thread ran `while check_tracking() {}` at the top of every cycle: it took the core
/// mutex and walked the list even when nothing had closed, and because it returned after a single
/// removal it re-took the lock and restarted the walk once per closed socket.
///
/// Rate-limiting the call would have been the wrong fix. This is the path that releases closed
/// sockets and returns their ports, so delaying it holds both for longer under connection churn --
/// the opposite of the direction this file has been moving all week. Making it free when there is
/// nothing to do costs one relaxed load, and makes the busy case one pass instead of N.
static TRACKING_LEN: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct Core {
    socketset: SocketSet<'static>,
    ifaceset: Vec<IfaceSet>,
    /// Dropped sockets waiting to close: handle, port to return, kind, and `polls` when queued.
    tracking: Vec<(SocketHandle, u16, SockKind, u64)>,
    /// Poll passes so far. A tracked socket is released only after a later one, so that what its
    /// close queued (a FIN, a RST) has had an egress pass.
    polls: u64,
    /// Reused readiness-aggregation scratch for `poll` — it ran on every productive pass with a
    /// fresh alloc. Taken/returned around the borrow of `socketset`.
    agg_scratch: HashMap<WaitKey, (bool, bool)>,
    /// Blocked calls, each on a condvar of its own.
    sleepers: Vec<Arc<Sleeper>>,
    // Sockets waiting to be accepted -> their listener's group. Membership is also what selects
    // listener_socket_ready over can_recv/can_send.
    groups: HashMap<SocketHandle, u64>,
    /// Bound TCP ports.
    listeners: HashMap<u16, Listener>,
    /// Last TCP state seen per listener-group member, for the `--diag=net` GROUPSTATE trace.
    group_last_state: std::cell::RefCell<HashMap<SocketHandle, State>>,
    /// Handles currently present in `socketset`.
    ///
    /// `SocketSet::get` panics on a handle whose slot has been removed, and `refresh_waiter` is
    /// reachable from `waitpoint`/`down_waitpoint` without the caller having established that the
    /// socket is still live -- a poll on a just-closed fd does exactly that. The scan this
    /// replaces was safe by accident: it walked the set and simply found nothing. This keeps that
    /// "not present -> not ready" answer while making the common case a hash lookup instead of a
    /// walk of every socket.
    live: HashSet<SocketHandle>,
    grave: Grave,
    deferred: Deferred,
}

struct Listener {
    group: u64,
    /// Bound on `pending`.
    limit: usize,
    /// Connections not yet accepted, oldest first, each a socket made for one SYN.
    pending: Vec<SocketHandle>,
}

/// Reaps a handshake that starts and never finishes: nothing else would, since a socket in
/// SYN-RECEIVED is neither ready nor closed. smoltcp counts it from the last packet received, so
/// it is cleared once the handshake completes (`reap_pending`) or an idle established connection
/// would be aborted.
const HALF_OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// A TCP segment's (local, remote) endpoints, and whether it is a connection request.
fn tcp_ends(frame: &[u8]) -> Option<(IpEndpoint, IpEndpoint, bool)> {
    let eth = EthernetFrame::new_checked(frame).ok()?;
    let (src, dst, payload): (IpAddress, IpAddress, &[u8]) = match eth.ethertype() {
        EthernetProtocol::Ipv4 => {
            let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
            if ip.next_header() != IpProtocol::Tcp || ip.more_frags() || ip.frag_offset() != 0 {
                return None;
            }
            (ip.src_addr().into(), ip.dst_addr().into(), ip.payload())
        }
        EthernetProtocol::Ipv6 => {
            let ip = Ipv6Packet::new_checked(eth.payload()).ok()?;
            if ip.next_header() != IpProtocol::Tcp {
                return None;
            }
            (ip.src_addr().into(), ip.dst_addr().into(), ip.payload())
        }
        _ => return None,
    };
    let tcp = TcpPacket::new_checked(payload).ok()?;
    Some((
        IpEndpoint::new(dst, tcp.dst_port()),
        IpEndpoint::new(src, tcp.src_port()),
        tcp.syn() && !tcp.ack(),
    ))
}

/// The remote endpoint and local port of a TCP connection request, if `frame` is one.
fn tcp_syn(frame: &[u8]) -> Option<(IpEndpoint, u16)> {
    let (local, remote, syn) = tcp_ends(frame)?;
    syn.then_some((remote, local.port))
}

/// Closed streams in TIME-WAIT, kept out of `socketset`: smoltcp scans the whole set for every
/// inbound segment and every egress pass, and TIME-WAIT lasts 10 s. Only segments addressed to
/// one of these, and its own timers, reach this set.
struct Grave {
    set: SocketSet<'static>,
    by_ends: HashMap<(IpEndpoint, IpEndpoint), SocketHandle>,
    /// Grave handle, port to return once closed, and its key in `by_ends`.
    members: Vec<(SocketHandle, u16, (IpEndpoint, IpEndpoint))>,
    /// When to next run the members' timers. Coarse on purpose: asking smoltcp for the exact
    /// deadline would scan the grave on every pass.
    next: Option<Instant>,
    /// Ports of members dropped early (a SYN reused their 4-tuple), to return.
    evicted: Vec<u16>,
}

const GRAVE_TICK: Duration = Duration::from_millis(500);

impl Grave {
    fn new() -> Self {
        Self {
            set: SocketSet::new(Vec::new()),
            by_ends: HashMap::new(),
            members: Vec::new(),
            next: None,
            evicted: Vec::new(),
        }
    }

    /// A SYN reusing a member's 4-tuple starts a new connection, as TIME-WAIT allows: the member
    /// goes without a reset, which the peer would apply to the new connection.
    fn evict(&mut self, ends: &(IpEndpoint, IpEndpoint)) {
        let Some(h) = self.by_ends.remove(ends) else {
            return;
        };
        self.set.remove(h);
        if let Some(i) = self.members.iter().position(|m| m.0 == h) {
            self.evicted.push(self.members.swap_remove(i).1);
        }
        GRAVE_DUE.store(true, Ordering::Relaxed);
    }
}

/// Set when the grave's timers have run or a member was evicted: `check_tracking` then reaps it.
/// Reaping walks every member, so it is not done on every pass.
static GRAVE_DUE: AtomicBool = AtomicBool::new(false);

/// Called with each inbound frame before smoltcp processes it. smoltcp has no accept queue -- a
/// listening socket becomes the connection -- so a SYN for a bound port gets a listening socket
/// made for it here. Returns false if the frame is to be dropped instead: the listener is full,
/// and the peer will retransmit its SYN.
fn admit_syn(
    frame: &[u8],
    socketset: &mut SocketSet<'static>,
    listeners: &mut HashMap<u16, Listener>,
    groups: &mut HashMap<SocketHandle, u64>,
    live: &mut HashSet<SocketHandle>,
) -> bool {
    let Some((remote, port)) = tcp_syn(frame) else {
        return true;
    };
    let Some(listener) = listeners.get_mut(&port) else {
        return true;
    };
    // A retransmitted SYN belongs to the socket its first copy made, and a socket left listening
    // (see `reap_pending`) takes the next new one.
    let taken = socketset.iter().any(|(handle, sock)| match sock {
        smoltcp::socket::Socket::Tcp(sock) => {
            (sock.remote_endpoint() == Some(remote)
                && sock.local_endpoint().is_some_and(|l| l.port == port))
                || (sock.state() == State::Listen && groups.get(&handle) == Some(&listener.group))
        }
        _ => false,
    });
    if taken {
        return true;
    }
    if listener.pending.len() >= listener.limit {
        return false;
    }
    let mut sock = Socket::new(
        SocketBuffer::new(vec![0; RX_BUF_SIZE]),
        SocketBuffer::new(vec![0; TX_BUF_SIZE]),
    );
    if sock.listen(port).is_err() {
        return true;
    }
    sock.set_timeout(Some(HALF_OPEN_TIMEOUT));
    let handle = socketset.add(sock);
    live.insert(handle);
    groups.insert(handle, listener.group);
    listener.pending.push(handle);
    true
}

struct IfaceSet {
    ifaces: Vec<Interface>,
    device: NetClient,
}

impl IfaceSet {
    fn new(device: NetClient) -> Self {
        let ifaces = Vec::new();
        Self { ifaces, device }
    }

    fn insert_iface(&mut self, iface: Interface) {
        self.ifaces.push(iface);
    }

    /// `admit` sees each inbound frame first, and has it dropped by returning false.
    fn poll(
        &mut self,
        socketset: &mut SocketSet<'static>,
        grave: &mut Grave,
        admit: &mut dyn FnMut(&[u8], &mut SocketSet<'static>) -> bool,
    ) -> bool {
        let mut ready = false;
        for iface in &mut self.ifaces {
            POLL_SUB.store(11, Ordering::Relaxed);
            // `Interface::poll`, taken apart to get at the frames one at a time.
            let now = Instant::now();
            iface.poll_maintenance(now);
            loop {
                // No frame: stop, or `receive` could take one that arrives now, unadmitted.
                let Some(frame) = self.device.peek_rx() else {
                    break;
                };
                if !admit(frame, socketset) {
                    self.device.drop_rx();
                    continue;
                }
                let buried = match (!grave.members.is_empty()).then(|| tcp_ends(frame)).flatten() {
                    Some((l, r, false)) => grave.by_ends.contains_key(&(l, r)),
                    Some((l, r, true)) => {
                        grave.evict(&(l, r));
                        false
                    }
                    None => false,
                };
                let set = if buried { &mut grave.set } else { &mut *socketset };
                match iface.poll_ingress_single(now, &mut self.device, set) {
                    PollIngressSingleResult::None => break,
                    PollIngressSingleResult::PacketProcessed => {}
                    PollIngressSingleResult::SocketStateChanged => ready = true,
                }
            }
            while iface.poll_egress(now, &mut self.device, socketset)
                == PollResult::SocketStateChanged
            {
                ready = true;
            }
            if grave.next.is_some_and(|t| t <= now) {
                iface.poll_egress(now, &mut self.device, &mut grave.set);
                grave.next = (!grave.members.is_empty()).then(|| now + GRAVE_TICK);
                GRAVE_DUE.store(true, Ordering::Relaxed);
            }
            POLL_SUB.store(12, Ordering::Relaxed);
        }
        // `iface.poll` is the only caller of `NetClient::transmit`, so this is the one place a
        // poll's egress can be flushed. Anything queued and not flushed here waits for the next
        // poll.
        POLL_SUB.store(13, Ordering::Relaxed);
        self.device.flush_tx();
        POLL_SUB.store(14, Ordering::Relaxed);
        // Reclaiming a tx packet unblocks a sender that had none, and smoltcp does not count it as
        // a socket state change -- so report it as readiness here rather than notifying on every
        // poll regardless. See `Pair::progress`.
        ready |= self.device.took_progress();
        ready
    }

    fn poll_time(&mut self, socketset: &mut SocketSet<'static>, grave: &Grave) -> Option<Duration> {
        let mut min_delay = None;
        for iface in &mut self.ifaces {
            let grave_delay = grave.next.map(|t| t - Instant::now().min(t));
            for delay in [iface.poll_delay(Instant::now(), socketset), grave_delay].into_iter().flatten() {
                min_delay = Some(min_delay.map_or(delay, |min: Duration| min.min(delay)));
            }
        }
        min_delay
    }

    fn find_iface_for(&mut self, _addr: SocketAddr) -> Option<&mut Interface> {
        // TODO
        self.ifaces.get_mut(0)
    }
    fn find_iface_for_dns(&mut self) -> Option<&mut Interface> {
        // TODO
        self.ifaces.get_mut(0)
    }
}

/// Diagnostic counters for the "a successful send never wakes the poll thread" hypothesis.
///
/// `blocking`'s fast path returns before `core.poll()` and before `wake()`, and smoltcp's
/// `poll_delay` is `None` for a compartment whose only socket has an empty tx buffer
/// (`udp::Socket::poll_at` -> `PollAt::Ingress` -> `None`). So a datagram queued by a successful
/// `send_slice` waits for an unrelated wakeup. If that is what happens, POLLS stays flat while
/// FAST_OK climbs.
///
/// Relaxed adds only: no wake, no lock, no branch on socket state. A wake here is the candidate
/// *fix*, and adding one would destroy the measurement meant to justify it.
static ENGINE_POLLS: AtomicU64 = AtomicU64::new(0);
/// Times the poll loop hit its immediate-repoll bound, i.e. smoltcp asked to be re-polled in
/// <100us at least `MAX_IMMEDIATE_REPOLLS` times in a row without the loop ever sleeping.
///
/// **This is the falsifier for the spin hypothesis.** If it stays 0 across boots then the loop
/// never spins, the bound never engages, and the wedge is something else -- the fix would be
/// inert and must not be credited. Non-zero means the loop really was capable of spinning
/// unboundedly while holding and re-taking `core` on every pass.
static POLL_SPIN_BREAKS: AtomicU64 = AtomicU64::new(0);
/// Non-blocking calls that fell through to the slow path -- the retry loop that livelocked.
///
/// Healthy rounds show ~10; every wedged round showed 80-90 million. Printed as `nbslow=` so the
/// amplifier is visible directly rather than inferred from `calls - fastok`.
static ENGINE_NB_SLOW: AtomicU64 = AtomicU64::new(0);
static ENGINE_FAST_OK: AtomicU64 = AtomicU64::new(0);
/// Entries to `blocking`, counted before the fast/slow branch, and wakeups returned from
/// `waiter.wait`. Both exist so that a zero in POLLS is a value someone measured rather than an
/// absence of output: the first trigger fires for any compartment that touches a socket at all,
/// the second separates "blocked and never woken" from "woken repeatedly, still not ready".
static ENGINE_CALLS: AtomicU64 = AtomicU64::new(0);
static ENGINE_WAKES: AtomicU64 = AtomicU64::new(0);
/// `None`: the wait set is the whole set, so there is no periodic wake.
///
/// This was `Some(50)` as a backstop against a missed wake wedging a compartment forever, from
/// when `poll_delay()` returning `None` meant an unbounded sleep on a waiter the poll thread does
/// not control. It cost every compartment 20 wakeups a second whether or not anything was
/// happening -- work in exactly the case where there is none.
///
/// It can be dropped now because the two things it insured against are covered. The wait set
/// reads both queue sides it can be woken by (rx submissions via `recv_msg`, tx completions via
/// `check_completions`) plus `notify` for same-compartment changes, and a half-open connection --
/// previously the one state that could sit forever with no deadline -- now carries a socket
/// timeout that gives `poll_delay` a real deadline for exactly as long as the half-open exists
/// (see `HALF_OPEN_TIMEOUT`). Anything still missing is a hang the stall watchdog names,
/// which is the point: a missed wake should be a fault someone can see, not latency absorbed by a
/// timer that hides it.
const POLL_FALLBACK_MS: Option<u64> = None;

// Poll-thread wake accounting (diagnostic). A compartment that only *waits* -- any server --
// depends entirely on the rx waiter firing, because it has no socket calls of its own to wake
// its poll thread. These say whether that waiter ever does.
static POLL_ITERS: AtomicU64 = AtomicU64::new(0);
static POLL_SLEEPS: AtomicU64 = AtomicU64::new(0);
/// Sleeps that ran past their own bound, and the worst one in milliseconds.
///
/// The loop's sleep is `min(poll_delay, 50ms)`, so a poll thread cannot legitimately be away for
/// longer than that -- yet three of twelve rounds in `nbfix-0828b` show a peer's engine at
/// `polls <= 15` over a twenty-second window in which net-srv delivered it frames, and it then
/// woke on an explicit `wake()` at teardown. Either the sleep returned and the thread did not
/// loop, or the sleep did not return; nothing recorded which. These two say it directly, and a
/// healthy compartment is the instrument's own positive control: it idles on the 50ms fallback,
/// so `maxsleepms` near 50 with `overslept=0` proves the timing path is live and calibrated
/// rather than merely silent.
static POLL_OVERSLEPT: AtomicU64 = AtomicU64::new(0);
static POLL_MAX_SLEEP_MS: AtomicU64 = AtomicU64::new(0);
/// Where the poll thread is. Written only; the watchdog that read it was a diagnostic and is
/// stripped for timing arms (see prereg-mss-0827.md). A relaxed store is free enough to keep so
/// the next investigation does not have to re-thread it.
static POLL_PHASE: AtomicU64 = AtomicU64::new(0);
/// Wakes issued because a fast-path send queued egress. Separate from every other counter so that
/// "the fix engaged" is a measurement and not an inference from `polls` having moved -- `polls`
/// can rise for reasons that have nothing to do with this change.
static ENGINE_TXWAKE: AtomicU64 = AtomicU64::new(0);
/// Wakes issued after a `close()`/`abort()` on the paths that had none.
static ENGINE_CLOSEWAKE: AtomicU64 = AtomicU64::new(0);

/// Sleeps entered vs sleeps returned, and when the current one started.
///
/// `POLL_MAX_SLEEP_MS` is a `fetch_max` *after* the sleep returns, so it can only ever describe
/// sleeps that ended: the one sleep that matters -- the one still running -- is invisible to it.
/// `enter > exit` says a sleep is in flight right now, and `T0_MS` says for how long, so
/// "woke and did not progress" stops reading identically to "never woke".
static POLL_SLEEP_ENTER: AtomicU64 = AtomicU64::new(0);
static POLL_SLEEP_EXIT: AtomicU64 = AtomicU64::new(0);
/// Monotonic ms at the last sleep entry, published *before* the syscall.
static POLL_SLEEP_T0_MS: AtomicU64 = AtomicU64::new(0);
/// Timeout requested for the in-flight sleep, ms. `u64::MAX` = none requested.
static POLL_SLEEP_REQ_MS: AtomicU64 = AtomicU64::new(u64::MAX);
/// Raw rx-ring state sampled where `any_ready` is computed, i.e. on the pass that decides whether
/// to sleep.
///
/// `has_rx_pending()` is `nonempty && turn`, and a false from it has two causes a bool cannot
/// separate: nothing was submitted, or entries are present with a turn bit the consumer does not
/// accept -- which also hides them from `receive`, so no wake would help. Published as the two
/// conjuncts plus the words behind them.
static MARK_READ_CALLS: AtomicU64 = AtomicU64::new(0);
static MARK_READ_RISE: AtomicU64 = AtomicU64::new(0);
/// When the most recent read-readiness rising edge was published (kernel-epoch ns). A reader
/// that measures its own wake against this splits "publication was late" from "the woken
/// thread was scheduled late" — see UDPRISE in smoltcp.rs.
pub(crate) static READ_RISE_LAST_NS: AtomicU64 = AtomicU64::new(0);
pub(crate) static RISE_CLOCK: twizzler_abi::syscall::FastClock =
    twizzler_abi::syscall::FastClock::new(
        twizzler_abi::syscall::ClockSource::BestMonotonic,
        twizzler_abi::syscall::ReadClockFlags::empty(),
    );
static MARK_READ_LEVEL: AtomicU64 = AtomicU64::new(0);
static MARK_NO_ENTRY: AtomicU64 = AtomicU64::new(0);
static RX_BELL: AtomicU64 = AtomicU64::new(0);
static RX_TAIL: AtomicU64 = AtomicU64::new(0);
static RX_NONEMPTY: AtomicU64 = AtomicU64::new(2);
static RX_TURN: AtomicU64 = AtomicU64::new(2);
// The tx submission ring's words, sampled alongside the rx set: the producer side of the
// .120->.122 stall split. `txbell > txtail` frozen = net-srv never consumed what this
// compartment submitted; `txbell == txtail` under an egress stall = this side never submitted.
static TX_BELL: AtomicU64 = AtomicU64::new(0);
static TX_TAIL: AtomicU64 = AtomicU64::new(0);
/// Entries to `TcpStreamInner::drop`, and the socket state seen there before `close()`.
///
/// The lost-FIN population's decisive question. net-srv's per-destination frame counters show a
/// failing round delivering exactly one frame to the peer and a passing round two, while the
/// parent's engine polls 149-224 times either way -- so a *queued* FIN would have gone out on some
/// pass, and the FIN is therefore never queued. That points at `close()` never running, i.e. this
/// `drop` never firing. `TCPDROPS` reading 0 for the parent in a failing round confirms it and
/// kills both rival explanations at once; any other value refutes it.
///
/// `TCPDROP_STATE` separates "drop never ran" from "drop ran on a socket in a state where close()
/// emits no FIN" -- different bugs with identical symptoms.
static TCPDROPS: AtomicU64 = AtomicU64::new(0);
static TCPDROP_STATE: AtomicU64 = AtomicU64::new(999);

/// Called from `TcpStreamInner::drop`, before `close()`.
/// One line per TCP close, keyed by endpoint, with state either side of `close()`.
///
/// Replaces the scalar `TCPDROP_STATE`, which was overwritten by every drop and therefore only
/// ever described the last of ~20 per boot. Single `sys_kernel_console_write` for the whole line:
/// `klog_println!` issues a syscall per fragment and klog interleaving splices the pieces, which
/// cost 75% of one earlier probe's records.
pub(super) fn note_tcp_close(
    lport: u16,
    raddr: core::net::IpAddr,
    rport: u16,
    before: State,
    after: State,
) {
    // Count before the gate: TCPDROPS feeds the POLLPROBE line and must not stop when the
    // per-close print is off.
    let n = TCPDROPS.fetch_add(1, Ordering::Relaxed) + 1;
    if !twizzler_net::diag_enabled("net") {
        return;
    }
    use core::fmt::Write;
    struct Line {
        b: [u8; 256],
        n: usize,
    }
    impl Write for Line {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let end = (self.n + s.len()).min(self.b.len());
            self.b[self.n..end].copy_from_slice(&s.as_bytes()[..end - self.n]);
            self.n = end;
            Ok(())
        }
    }
    let mut line = Line { b: [0; 256], n: 0 };
    let _ = writeln!(
        line,
        "TCPCLOSE octet={} lport={} raddr={} rport={} before={:?} after={:?} n={}",
        ENGINE_OCTET.load(Ordering::Relaxed),
        lport,
        raddr,
        rport,
        before,
        after,
        n,
    );
    twizzler_abi::syscall::sys_kernel_console_write(
        twizzler_abi::syscall::KernelConsoleSource::Console,
        &line.b[..line.n],
        twizzler_abi::syscall::KernelConsoleWriteFlags::empty(),
    );
}

/// Wake the poll thread after a socket state change that queued egress.
///
/// `close()` queues a FIN and `abort()` a RST; neither transmits. The poll thread does, and it is
/// asleep under a deadline `poll_delay` returned *before* that segment existed -- `None` for an
/// otherwise-idle established socket, so the sleep has no timeout at all. Same stale-deadline
/// defect as the send fast path (see `blocking_egress`), at the sites that bypass `blocking`
/// entirely by taking `core` directly.
///
/// `TcpStreamInner::drop` is deliberately not a caller: it already wakes.
///
/// Unconditional, unlike `blocking`: close/shutdown/drop are not the hot send path. Callers must
/// drop the `core` guard first -- `wake()` is a syscall, and holding the mutex across it
/// serialises every socket operation in the compartment behind the poll thread waking up.
pub(super) fn wake_after_close() {
    ENGINE_CLOSEWAKE.fetch_add(1, Ordering::Relaxed);
    ENGINE.wake();
}

pub(super) fn note_tcp_drop(state: State) {
    TCPDROP_STATE.store(
        match state {
            State::Closed => 0,
            State::Listen => 1,
            State::SynSent => 2,
            State::SynReceived => 3,
            State::Established => 4,
            State::FinWait1 => 5,
            State::FinWait2 => 6,
            State::CloseWait => 7,
            State::Closing => 8,
            State::LastAck => 9,
            State::TimeWait => 10,
        },
        Ordering::Relaxed,
    );
    let n = TCPDROPS.fetch_add(1, Ordering::Relaxed) + 1;
    if n.is_power_of_two() {
        pollprobe("tcpdrop");
    }
}
/// Last octet of this compartment's own address, so the console line names who it belongs to --
/// every compartment shares one console, and `.106` is the address the net-srv counter already
/// keys on.
static ENGINE_OCTET: AtomicU64 = AtomicU64::new(999);

/// Set once `Engine::new` has run. Probes consult this before touching `ENGINE`: dereferencing
/// the lazy-static builds the engine, which opens a net client, so a diagnostic that reads it
/// from a compartment that never used the network would create the very thing it reports on.
static ENGINE_BUILT: AtomicBool = AtomicBool::new(false);

/// One line shape for every emit site.
///
/// The first version of this probe gated its report on `ENGINE_FAST_OK`, i.e. on a sibling of the
/// quantity under test. A compartment that never reached the fast path printed nothing, so
/// "never polled" and "polled normally, never fast-pathed" -- opposite answers -- produced the
/// same silence, and the probe went quiet in exactly the population it was built to describe.
/// Each counter now triggers on its own value and every line carries all four, so any one site
/// firing turns the other three zeros into measurements.
static GROUP_NOTREADY: AtomicU64 = AtomicU64::new(0);

/// One line naming the backlog's per-state census when a listener group is not ready.
fn groupcensus(site: &str, n: u64, c: &[u16; 11]) {
    if !twizzler_net::diag_enabled("net") {
        return;
    }
    use core::fmt::Write;
    struct Line {
        b: [u8; 256],
        n: usize,
    }
    impl Write for Line {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let end = (self.n + s.len()).min(self.b.len());
            self.b[self.n..end].copy_from_slice(&s.as_bytes()[..end - self.n]);
            self.n = end;
            Ok(())
        }
    }
    let mut line = Line { b: [0; 256], n: 0 };
    let _ = writeln!(
        line,
        "GROUPCENSUS octet={} src={} iters={} n={} closed={} listen={} synsent={} synrecv={} estab={} finw1={} finw2={} closewait={} closing={} lastack={} timewait={}",
        ENGINE_OCTET.load(Ordering::Relaxed),
        site,
        POLL_ITERS.load(Ordering::Relaxed),
        n,
        c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7], c[8], c[9], c[10]
    );
    twizzler_abi::syscall::sys_kernel_console_write(
        twizzler_abi::syscall::KernelConsoleSource::Console,
        &line.b[..line.n],
        twizzler_abi::syscall::KernelConsoleWriteFlags::empty(),
    );
}

/// State of the engine core as last sampled from outside the poll thread. -1 = not sampled,
/// 0 = free and nothing queued, 1 = free with rx queued, 2 = locked, 3 = poisoned.
static EXT_CORE: AtomicU64 = AtomicU64::new(u64::MAX);

/// Where inside `Core::poll` the poll thread last was.
///
/// `POLL_PHASE` resolves only to "somewhere inside `inner.poll`", and the frozen signature is
/// `polls=8 iters=7 sleeps=6 phase=3` -- *identical* across every instance in both arms of the
/// nonblock A/B. A timing race scatters those counts; the same three numbers every time is a state
/// machine stopping at one statement. This splits that statement apart so the count names a line.
static POLL_SUB: AtomicU64 = AtomicU64::new(0);

/// Emit the engine's liveness counters from whatever thread calls this, plus the one thing the
/// poll thread cannot report about itself: whether it is wedged, and whether frames are waiting.
///
/// Called from `SmolTcpListener::waitpoint`, i.e. from a thread that is provably still running --
/// the only vantage point from which a stopped engine can be described at all. A counter the poll
/// thread increments cannot distinguish "stopped" from "never started"; this can.
///
/// `try_lock`, never `lock`: blocking here would turn one wedged thread into two and destroy the
/// reporter along with the subject. Failing to take it is not an error, it *is* a reading -- it
/// means the poll thread is holding the core mutex. The three outcomes are three different bugs:
///
///   core=locked        -- poll thread wedged inside `Core::poll` holding the mutex
///   core=free rxpend=1 -- frames delivered and sitting unconsumed; an engine wait/wake defect
///   core=free rxpend=0 -- nothing queued; the frames never reached this client at all
pub(super) fn report_engine_liveness() {
    let state = match ENGINE.core.try_lock() {
        Ok(core) => {
            if core.ifaceset.iter().any(|i| i.device.has_rx_pending()) {
                1
            } else {
                0
            }
        }
        Err(std::sync::TryLockError::WouldBlock) => 2,
        Err(_) => 3,
    };
    EXT_CORE.store(state, Ordering::Relaxed);
    // Fire on the condition, not on a power-of-two schedule. The gated schedule gave each failing
    // peer four lines across its entire 20s life, which is why the freeze had to be inferred from
    // counters rather than observed. A sleep in flight for more than twice its own requested
    // timeout (floor 1s) is the anomaly itself, so report it every time it is true.
    let stuck = sleep_inflight_ms().is_some_and(|age| {
        let req = POLL_SLEEP_REQ_MS.load(Ordering::Relaxed);
        age > req.saturating_mul(2).max(1000)
    });
    if stuck {
        pollprobe("SLEEPSTUCK");
        return;
    }
    pollprobe("extern");
}

/// Time each poll-loop pass spends acquiring-plus-holding `core` (section 0 = the smoltcp poll,
/// section 1 = the census/waiter-assembly pass). The kevent bookkeeping path re-checks levels
/// through this same lock; if these run long, a woken waiter's readiness report convoys here.
fn core_held_note(section: usize, d: std::time::Duration) {
    static SUM: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
    static CNT: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
    static MAX: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
    let ns = d.as_nanos() as u64;
    SUM[section].fetch_add(ns, Ordering::Relaxed);
    MAX[section].fetch_max(ns, Ordering::Relaxed);
    let n = CNT[section].fetch_add(1, Ordering::Relaxed) + 1;
    if n.is_power_of_two() && twizzler_net::diag_enabled("net") {
        println!(
            "POLLHELD s{} n={} avg_us={} max_us={}",
            section,
            n,
            SUM[section].load(Ordering::Relaxed) / n / 1000,
            MAX[section].load(Ordering::Relaxed) / 1000
        );
    }
}

/// Refresh the ring-word statics the probe line reports, straight from the shared queue headers.
///
/// The poll loop samples them once per census pass, which is exactly the thread that stops moving
/// in a stall -- so a probe fired from anywhere else would print words as old as the stall itself.
/// `try_lock`, never `lock`: this is called from kevent's timeout path, which must not join a
/// convoy on `core` (and must not deadlock if a future call site already holds it). A failed try
/// leaves the last sample in place, which is the pre-existing behaviour.
pub(crate) fn sample_rings() {
    if !ENGINE_BUILT.load(Ordering::Relaxed) || !twizzler_net::diag_enabled("net") {
        return;
    }
    let Ok(core) = ENGINE.core.try_lock() else {
        return;
    };
    if let Some(iface) = core.ifaceset.iter().next() {
        let (bell, tail, nonempty, turn) = iface.device.rx_pending_parts();
        RX_BELL.store(bell, Ordering::Relaxed);
        RX_TAIL.store(tail, Ordering::Relaxed);
        RX_NONEMPTY.store(nonempty as u64, Ordering::Relaxed);
        RX_TURN.store(turn as u64, Ordering::Relaxed);
        let (tbell, ttail, _, _) = iface.device.tx_pending_parts();
        TX_BELL.store(tbell, Ordering::Relaxed);
        TX_TAIL.store(ttail, Ordering::Relaxed);
    }
}

/// Longest an exiting process waits for its closed TCP streams to drain.
const EXIT_DRAIN: std::time::Duration = std::time::Duration::from_secs(10);

/// Gives closed TCP streams a bounded chance to deliver what they still hold before the process
/// exits. The stack lives in this process, so unlike a kernel stack nothing sends queued data, the
/// FIN, or retransmissions once it is gone, and a peer still owed bytes waits forever.
pub(crate) fn drain_before_exit() {
    if !ENGINE_BUILT.load(Ordering::Relaxed) {
        return;
    }
    let deadline = std::time::Instant::now() + EXIT_DRAIN;
    loop {
        // `try_lock`: a thread wedged holding `core` must not turn exit into a hang.
        let pending = match ENGINE.core.try_lock() {
            Ok(mut core) => {
                let tracked: Vec<SocketHandle> = core
                    .tracking
                    .iter()
                    .filter(|t| matches!(t.2, SockKind::Tcp) && core.live.contains(&t.0))
                    .map(|t| t.0)
                    .collect();
                tracked.into_iter().any(|h| {
                    let s = core.get_mutable_socket(h);
                    s.send_queue() > 0
                        || matches!(s.state(), State::FinWait1 | State::Closing | State::LastAck)
                })
            }
            Err(_) => true,
        };
        if !pending || std::time::Instant::now() >= deadline {
            return;
        }
        ENGINE.wake();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

pub(crate) fn pollprobe(site: &str) {
    // Off unless the boot line asked for it (`--diag=net` -> TWZ_DIAG): every site funnels
    // through here, including per-waitpoint "extern" probes that fire on ordinary interactive
    // socket use. The counters it reports keep accumulating regardless.
    if !twizzler_net::diag_enabled("net") {
        return;
    }
    // One console write for the whole line, rather than `klog_println!`.
    //
    // `klog_println!` drives `core::fmt` straight at `sys_kernel_console_write`, which issues a
    // separate syscall per literal fragment and per argument -- thirteen for the line below. The
    // serial lock is only held for the duration of one call, so with a dozen compartments logging
    // at once the console spliced them character by character: `POLLPROBE octet=2215 fastok=` is
    // two lines interleaved, and ~70% of probe lines in the first smoke sweep arrived
    // unparseable. The parser demands all six fields, so those were discarded rather than
    // misread -- but the loss is heaviest exactly when many compartments start at once, which is
    // when a compartment most needs to prove it exists. That turns splicing into another source
    // of the false silence this probe exists to eliminate.
    //
    // Buffer overflow truncates, and a truncated line fails the parser's full-field match, so the
    // failure direction stays "discarded", never "plausible wrong number".
    use core::fmt::Write;
    struct Line {
        b: [u8; 512],
        n: usize,
    }
    impl Write for Line {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let end = (self.n + s.len()).min(self.b.len());
            self.b[self.n..end].copy_from_slice(&s.as_bytes()[..end - self.n]);
            self.n = end;
            Ok(())
        }
    }
    let mut line = Line { b: [0; 512], n: 0 };
    let _ = writeln!(
        line,
        // `sctx` joins this line to the kernel's `[hang]` records, which carry the same id. Without
        // it the two instruments describe the same frozen compartment in vocabularies that cannot
        // be matched up -- octet on one side, thread ids on the other.
        "POLLPROBE octet={} sctx={:x} site={} extcore={} sub={} calls={} fastok={} polls={} wakes={} txwake={} closewake={} tcpdrops={} dropstate={} spinbreaks={} nbslow={} iters={} sleeps={} phase={} overslept={} maxsleepms={} slpin={} slpout={} slpage={} slpreq={} engms={} rxbell={} rxtail={} rxne={} rxturn={} udpacc={} devtx={} mkcalls={} mkrise={} mklevel={} mknoent={} txbell={} txtail={} ringw={} ringnw={}",
        ENGINE_OCTET.load(Ordering::Relaxed),
        secgate::get_sctx_id().raw(),
        site,
        EXT_CORE.load(Ordering::Relaxed) as i64,
        POLL_SUB.load(Ordering::Relaxed),
        ENGINE_CALLS.load(Ordering::Relaxed),
        ENGINE_FAST_OK.load(Ordering::Relaxed),
        ENGINE_POLLS.load(Ordering::Relaxed),
        ENGINE_WAKES.load(Ordering::Relaxed),
        ENGINE_TXWAKE.load(Ordering::Relaxed),
        ENGINE_CLOSEWAKE.load(Ordering::Relaxed),
        TCPDROPS.load(Ordering::Relaxed),
        TCPDROP_STATE.load(Ordering::Relaxed),
        POLL_SPIN_BREAKS.load(Ordering::Relaxed),
        ENGINE_NB_SLOW.load(Ordering::Relaxed),
        POLL_ITERS.load(Ordering::Relaxed),
        POLL_SLEEPS.load(Ordering::Relaxed),
        POLL_PHASE.load(Ordering::Relaxed),
        POLL_OVERSLEPT.load(Ordering::Relaxed),
        POLL_MAX_SLEEP_MS.load(Ordering::Relaxed),
        POLL_SLEEP_ENTER.load(Ordering::Relaxed),
        POLL_SLEEP_EXIT.load(Ordering::Relaxed),
        // -1 rather than 0 for "no sleep in flight": 0 is a legitimate age, and a field that
        // renders both as the same number is the defect this whole probe exists to avoid.
        sleep_inflight_ms().map(|v| v as i64).unwrap_or(-1),
        POLL_SLEEP_REQ_MS.load(Ordering::Relaxed) as i64,
        // Engine age. Separates the two live hypotheses: ~20000 means the engine was built at
        // bind and its poll thread then did almost nothing (starvation); ~400 means the engine
        // itself was only constructed moments ago (late start). Zeroed at `pollprobe("init")`.
        mono_ms(),
        RX_BELL.load(Ordering::Relaxed),
        RX_TAIL.load(Ordering::Relaxed),
        RX_NONEMPTY.load(Ordering::Relaxed),
        RX_TURN.load(Ordering::Relaxed),
        twizzler_net::UDP_SEND_ACCEPTED.load(Ordering::Relaxed),
        twizzler_net::DEV_TX_FRAMES.load(Ordering::Relaxed),
        MARK_READ_CALLS.load(Ordering::Relaxed),
        MARK_READ_RISE.load(Ordering::Relaxed),
        MARK_READ_LEVEL.load(Ordering::Relaxed),
        MARK_NO_ENTRY.load(Ordering::Relaxed),
        TX_BELL.load(Ordering::Relaxed),
        TX_TAIL.load(Ordering::Relaxed),
        twizzler_net::RING_WOKE.load(Ordering::Relaxed),
        twizzler_net::RING_NO_WAITER.load(Ordering::Relaxed),
    );
    twizzler_abi::syscall::sys_kernel_console_write(
        twizzler_abi::syscall::KernelConsoleSource::Console,
        &line.b[..line.n],
        twizzler_abi::syscall::KernelConsoleWriteFlags::empty(),
    );
}

lazy_static::lazy_static! {
    static ref ENGINE_T0: std::time::Instant = std::time::Instant::now();
}

fn mono_ms() -> u64 {
    ENGINE_T0.elapsed().as_millis() as u64
}

/// Age of the in-flight sleep in ms, or `None` if no sleep is currently in flight.
fn sleep_inflight_ms() -> Option<u64> {
    // ENTER must be read before EXIT, and swapping these two operands is the one edit that breaks
    // this function. Read ENTER first: a sleep that completes between the two loads then yields
    // enter == exit -- stale by one sample, reported as "not in flight", harmless. Read EXIT first
    // and the same interleaving yields an old EXIT against a new ENTER, i.e. a *false in-flight*
    // for a sleep that already returned -- which is precisely the "stuck sleep" this exists to
    // detect, manufactured by the detector. Only one order fails safe.
    if POLL_SLEEP_ENTER.load(Ordering::Relaxed) == POLL_SLEEP_EXIT.load(Ordering::Relaxed) {
        return None;
    }
    Some(mono_ms().saturating_sub(POLL_SLEEP_T0_MS.load(Ordering::Relaxed)))
}

lazy_static::lazy_static! {
    pub(crate) static ref ENGINE: Arc<Engine> = {
        let engine = Arc::new(Engine::new());
        ENGINE_BUILT.store(true, Ordering::Relaxed);
        engine
    };
    pub(crate) static ref WAITERS: Arc<Waiters> = Arc::new(Waiters::default());
}

/// A readiness source's words. Whenever `core` is free, each level word equals its key's
/// readiness: everything that can change a socket's readiness republishes it under the same hold.
/// So the words can be read without `core`.
#[derive(Clone)]
pub(crate) struct Wait {
    read: Arc<AtomicU64>,
    write: Arc<AtomicU64>,
    // Monotonic count of falling edges (ready -> not ready) on each side, never reset. An
    // edge-triggered consumer samples this when it suppresses a readiness it has already
    // reported, and re-arms once it moves. That is the piece the level words cannot express:
    // they only say what is true *now*, so a drain followed by a refill while nobody was
    // looking is indistinguishable from the readiness never having gone away -- which would
    // leave an edge-triggered waiter suppressed forever with data pending.
    read_down: Arc<AtomicU64>,
    write_down: Arc<AtomicU64>,
}

impl Wait {
    // Both level words start "not ready" (0); the socket's first publication sets them.
    pub fn new() -> Self {
        Self {
            read: Arc::new(AtomicU64::new(0)),
            write: Arc::new(AtomicU64::new(0)),
            read_down: Arc::new(AtomicU64::new(0)),
            write_down: Arc::new(AtomicU64::new(0)),
        }
    }

    /// The level word for `kind`, to sleep on while it reads 0.
    pub fn point(&self, kind: wait_kind) -> Result<(Arc<AtomicU64>, u64), TwzError> {
        match kind {
            x if x == WAIT_READ => Ok((self.read.clone(), 0)),
            x if x == WAIT_WRITE => Ok((self.write.clone(), 0)),
            _ => Err(TwzError::INVALID_ARGUMENT),
        }
    }

    /// The falling-edge counter for `kind`, plus its current value. Sleeping on it with that
    /// value blocks until the next ready -> not-ready transition; retaining the value and
    /// comparing later tells you whether one has happened since.
    pub fn down_point(&self, kind: wait_kind) -> Result<(Arc<AtomicU64>, u64), TwzError> {
        let arc = match kind {
            x if x == WAIT_READ => self.read_down.clone(),
            x if x == WAIT_WRITE => self.write_down.clone(),
            _ => return Err(TwzError::INVALID_ARGUMENT),
        };
        let val = arc.load(Ordering::SeqCst);
        Ok((arc, val))
    }

    pub fn level(&self, kind: wait_kind) -> bool {
        match kind {
            x if x == WAIT_READ => self.read.load(Ordering::SeqCst) != 0,
            x if x == WAIT_WRITE => self.write.load(Ordering::SeqCst) != 0,
            _ => false,
        }
    }
}

#[derive(Default)]
pub(crate) struct Waiters {
    map: Mutex<HashMap<WaitKey, Wait>>,
    groups: Mutex<GroupIds>,
}

#[derive(Default)]
struct GroupIds {
    next: u64,
    free: Vec<u64>,
}

impl Waiters {
    /// Mint an identity for a new listener group. Ids are recycled, so the map stays bounded by the
    /// peak number of concurrently live groups and a `Wait`, once created, is never freed -- the
    /// same contract init_waiter documents, for the same reason.
    pub fn alloc_group(&self) -> u64 {
        let id = {
            let mut ids = self.groups.lock().unwrap();
            match ids.free.pop() {
                Some(id) => id,
                None => {
                    let id = ids.next;
                    ids.next += 1;
                    id
                }
            }
        };
        self.init_waiter(WaitKey::Group(id));
        id
    }

    pub fn free_group(&self, id: u64) {
        self.groups.lock().unwrap().free.push(id);
    }

    /// The words for `key`, for a socket to keep for its lifetime. They are never freed (see
    /// init_waiter), and a key is not reused while its socket lives.
    pub fn words(&self, key: WaitKey) -> Wait {
        self.map
            .lock()
            .unwrap()
            .entry(key)
            .or_insert_with(Wait::new)
            .clone()
    }

    fn mark_waiter(&self, key: WaitKey, read: bool, write: bool) {
        self.mark_waiter_into(key, read, write, None)
    }

    /// `mark_waiter`, with the wakes pushed to `defer` instead of made, if given.
    fn mark_waiter_into(
        &self,
        key: WaitKey,
        read: bool,
        write: bool,
        defer: Option<&mut Vec<Arc<AtomicU64>>>,
    ) {
        // Accounting for the one path that can silently publish nothing: a key absent from the map
        // updates no word and sends no wake, and every downstream counter would look identical to
        // "the socket was simply not ready". MARK_READ_LEVEL is the rising-edge design's blind
        // spot -- readiness re-asserted while already 1 sends no wake, which is only safe because
        // a later arm re-reads the level.
        if read {
            MARK_READ_CALLS.fetch_add(1, Ordering::Relaxed);
        }
        let map = self.map.lock().unwrap();
        if read && map.get(&key).is_none() {
            MARK_NO_ENTRY.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(wait) = map.get(&key) {
            let mut rfell = false;
            let mut wfell = false;
            let rwake = if read {
                let rose = wait.read.swap(1, Ordering::SeqCst) == 0;
                if rose {
                    MARK_READ_RISE.fetch_add(1, Ordering::Relaxed);
                    READ_RISE_LAST_NS.store(RISE_CLOCK.get().as_nanos() as u64, Ordering::Relaxed);
                } else {
                    MARK_READ_LEVEL.fetch_add(1, Ordering::Relaxed);
                }
                rose
            } else {
                rfell = wait.read.swap(0, Ordering::SeqCst) == 1;
                if rfell {
                    wait.read_down.fetch_add(1, Ordering::SeqCst);
                }
                false
            };
            let wwake = if write {
                wait.write.swap(1, Ordering::SeqCst) == 0
            } else {
                wfell = wait.write.swap(0, Ordering::SeqCst) == 1;
                if wfell {
                    wait.write_down.fetch_add(1, Ordering::SeqCst);
                }
                false
            };

            // Only wake a side that actually transitioned not-ready -> ready. Waking
            // unconditionally turns the rare spurious wakeup that sys_thread_sync callers must
            // tolerate into a per-poll-cycle event, which breaks the single-shot
            // poll/select/kevent waits (they would return early with nothing ready).
            //
            // A falling edge is a wakeup too: an edge-triggered consumer suppressed on this side
            // is blocked on the down counter waiting for exactly this.
            //
            // Stack-allocated: this runs once per waiter per poll cycle, and the common case
            // pushes nothing at all, so a Vec here was a heap allocation per socket per poll for
            // a list that can never exceed four entries.
            let edges = [
                (rwake, &wait.read),
                (wwake, &wait.write),
                (rfell, &wait.read_down),
                (wfell, &wait.write_down),
            ];
            if let Some(out) = defer {
                out.extend(edges.iter().filter(|e| e.0).map(|e| e.1.clone()));
                return;
            }
            let mut wakes = [ThreadSync::new_wake(ThreadSyncWake::new(
                ThreadSyncReference::Virtual(&*wait.read),
                usize::MAX,
            )); 4];
            let mut n = 0;
            for (fired, word) in edges {
                if fired {
                    wakes[n] = ThreadSync::new_wake(ThreadSyncWake::new(
                        ThreadSyncReference::Virtual(&**word),
                        usize::MAX,
                    ));
                    n += 1;
                }
            }
            if n > 0 {
                let _ = sys_thread_sync(&mut wakes[..n], None);
            }
        }
    }

    // Resets (rather than replaces) any existing entry for `key`, so the underlying AtomicU64
    // allocation for a given key value, once created, is never freed for the life of the
    // process -- it is only ever reset back to Wait::new()'s initial state. This keeps a raw
    // `*const AtomicU64` handed out for this key (e.g. across the extern "C"
    // twz_rt_fd_waitpoint ABI, which cannot carry an owning Arc back to its caller -- see
    // ReferenceRuntime::fd_waitpoint) permanently valid even after the socket or group behind
    // it is released and its identity reused. The map can only grow to the peak number of
    // concurrently live keys: smoltcp's SocketSet reuses freed handles rather than handing out
    // ever-increasing values, and alloc_group recycles group ids for the same reason.
    //
    // The falling-edge counters are deliberately not reset: they are monotonic for the life of
    // the process, so a suppression token held over an identity reuse can only ever read as
    // "it moved" (a spurious re-arm, harmless) and never as "it did not" (a silent hang).
    fn init_waiter(&self, key: WaitKey) {
        let mut map = self.map.lock().unwrap();
        let wait = map.entry(key).or_insert_with(Wait::new);
        wait.read.store(0, Ordering::SeqCst);
        wait.write.store(0, Ordering::SeqCst);
    }
}

impl Engine {
    fn new() -> Self {
        let (iface, device) = get_twznet_device_and_interface();

        let nc_handle = device.info.handle;
        let nc_addr = device.info.addr;
        let mut nic = IfaceSet::new(device);
        nic.insert_iface(iface);

        let core = Arc::new(Mutex::new(Core::new(vec![nic])));
        let notify = Arc::new(AtomicU64::new(0));
        let _inner = core.clone();
        let _notify = notify.clone();

        // Okay, here is our background polling thread. It polls the network interface with the
        // SocketSet whenever it needs to, which is:
        // 1. when smoltcp says to based on poll_time() (calls poll_delay internally)
        // 2. when the state changes (eg a new socket is added)
        // 3. when blocking threads need to poll (we get a message on the channel)
        let thread = std::thread::Builder::new()
            .name("net-engine".into())
            .spawn(move || {
                let inner = _inner;
                let notify = _notify;

                fn check_tracking() {
                    if TRACKING_LEN.load(Ordering::Relaxed) == 0
                        && !GRAVE_DUE.load(Ordering::Relaxed)
                    {
                        return;
                    }
                    // Collected under the lock, returned after it: return_port takes the port
                    // allocator's lock, and taking that while holding `core` would invert the order
                    // the original established by dropping `core` first.
                    let mut ports: Vec<u16> = Vec::new();
                    {
                        let mut core = ENGINE.core.lock().unwrap();
                        let mut idx = 0;
                        while idx < core.tracking.len() {
                            let item = core.tracking[idx];
                            // A handle already gone from the set has nothing left to release, and
                            // get_mutable_socket would panic on it.
                            let gone = !core.live.contains(&item.0);
                            let is_closed = gone
                                || core.polls != item.3
                                    && match item.2 {
                                    SockKind::Tcp => {
                                        core.get_mutable_socket(item.0).state() == State::Closed
                                    }
                                    // Nothing closes it; it is done once its datagrams are out.
                                    SockKind::Udp => {
                                        core.get_mutable_udp_socket(item.0).send_queue() == 0
                                    }
                                };
                            if !is_closed
                                && matches!(item.2, SockKind::Tcp)
                                && core.get_mutable_socket(item.0).state() == State::TimeWait
                                && core.bury(item.0, item.1)
                            {
                                core.tracking.remove(idx);
                                TRACKING_LEN.fetch_sub(1, Ordering::Relaxed);
                                continue;
                            }
                            if is_closed {
                                if !gone {
                                    core.release_socket(item.0);
                                }
                                core.tracking.remove(idx);
                                TRACKING_LEN.fetch_sub(1, Ordering::Relaxed);
                                // `track` stores 0 for a socket whose port it does not own (see
                                // Engine::track); returning it would decrement a refcount net-srv
                                // never incremented.
                                if item.1 != 0 {
                                    ports.push(item.1);
                                }
                            } else {
                                idx += 1;
                            }
                        }
                        ports.extend(core.reap_grave());
                    }
                    // Bracket the secgate rather than inferring its state from elsewhere:
                    // `return_port` calls into net-srv, so a poll thread
                    // stopped here is stopped in another compartment, and no
                    // counter in this one can say so.
                    //
                    // (An earlier version of this comment claimed phase 3 was stored inside the
                    // core block above. It is not -- phase 3 is set later,
                    // around `inner.poll`. The wrong claim was load-bearing for
                    // a hypothesis that cost a sweep, so it is corrected
                    // here rather than deleted.)
                    //
                    //   8 = core released, nothing left to return
                    //   6 = inside `return_port`, i.e. blocked in the secgate into net-srv
                    //   7 = a return completed, going round again
                    POLL_PHASE.store(8, Ordering::Relaxed);
                    for port in ports {
                        POLL_PHASE.store(6, Ordering::Relaxed);
                        ENGINE.return_port(port);
                        POLL_PHASE.store(7, Ordering::Relaxed);
                    }
                }

                // Refilled, not rebuilt: the set changes only when an interface comes or goes, but
                // the loop below runs on every poll cycle.
                let mut waiters: Vec<ThreadSync> = Vec::new();
                /// How many consecutive immediate re-polls before the loop is made to sleep once.
                /// High enough that genuine back-to-back work is unaffected; low enough that a
                /// livelock yields in well under a millisecond.
                const MAX_IMMEDIATE_REPOLLS: u32 = 1000;
                let mut immediate_repolls: u32 = 0;
                loop {
                    POLL_PHASE.store(1, Ordering::Relaxed);
                    // Reset each iteration. Without this a `sub` left over from the previous poll
                    // reads exactly like a thread stopped at that point -- which is how `sub=15`
                    // ("ifaceset loop finished, nothing ready") got mistaken for a position when it
                    // was simply the last thing the previous poll wrote. A stale reading that looks
                    // current is the defect this whole probe exists to avoid.
                    POLL_SUB.store(1, Ordering::Relaxed);
                    POLL_PHASE.store(2, Ordering::Relaxed);
                    let __t_held = std::time::Instant::now();
                    let mut core = inner.lock().unwrap();
                    POLL_PHASE.store(3, Ordering::Relaxed);
                    core.poll();
                    POLL_SUB.store(20, Ordering::Relaxed);
                    let time = core.poll_time();
                    POLL_SUB.store(21, Ordering::Relaxed);

                    // We may need to poll immediately!
                    //
                    // **Bounded -- as hardening for a latent hazard, NOT as a fix for any
                    // observed wedge.** This `continue` was unconditional, which makes the loop
                    // a hard spin if smoltcp ever keeps naming a
                    // sub-100us deadline: no sleep, no yield, `core`
                    // re-taken every pass, starving every other socket operation in
                    // the compartment. It also skips `POLL_ITERS`, so such a spin would be
                    // invisible to the loop's own counters.
                    //
                    // I hypothesised that this caused the net-throughput wedge and added
                    // `POLL_SPIN_BREAKS` to test it. **It read 0 across 3459 samples in a
                    // 12-round sweep: the bound has never once engaged,
                    // so the loop does not spin in practice and this is
                    // not the cause of anything.** Do not credit it for a
                    // wedge-rate change; the measured improvement belongs to the bounded reap
                    // in sysbench's `EchoPeer::shutdown` and the
                    // peer-liveness check in the bench body. If the
                    // counter is ever seen non-zero, that is new information.
                    //
                    // Falling through costs one bounded sleep -- `timeout` below is
                    // `time.min(50ms)`, i.e. <100us here -- so the fast path keeps its speed
                    // (one syscall per MAX_IMMEDIATE_REPOLLS polls) and a livelock becomes a
                    // yield instead of a hang.
                    if time.is_some_and(|time| time.total_micros() < 100) {
                        POLL_SUB.store(22, Ordering::Relaxed);
                        core.poll();
                        POLL_SUB.store(23, Ordering::Relaxed);
                        immediate_repolls += 1;
                        if immediate_repolls < MAX_IMMEDIATE_REPOLLS {
                            let deferred = core.take_deferred();
                            drop(core);
                            core_held_note(0, __t_held.elapsed());
                            deferred.run();
                            continue;
                        }
                        immediate_repolls = 0;
                        POLL_SPIN_BREAKS.fetch_add(1, Ordering::Relaxed);
                    } else {
                        POLL_SUB.store(24, Ordering::Relaxed);
                        immediate_repolls = 0;
                    }
                    POLL_SUB.store(25, Ordering::Relaxed);

                    POLL_PHASE.store(4, Ordering::Relaxed);
                    let __t_held2 = std::time::Instant::now();
                    // Time-spaced, not event-spaced: a stalled listener produces no events, which
                    // is exactly when its state matters.
                    if POLL_ITERS.load(Ordering::Relaxed) % 64 == 0 {
                        core.census_groups();
                    }
                    waiters.clear();
                    // Both directions, not just rx. A wait set that misses one of its wake reasons
                    // is what makes a fallback timeout load-bearing instead of
                    // merely a safety net.
                    for iface in core.ifaceset.iter() {
                        waiters.push(ThreadSync::new_sleep(iface.device.rx_waiter()));
                        waiters.push(ThreadSync::new_sleep(iface.device.tx_completions_waiter()));
                        // Self-gating: `None` unless a completion is actually owed, which cannot
                        // happen in the blocking control arm.
                        if let Some(w) = iface.device.rx_completion_space_waiter() {
                            waiters.push(ThreadSync::new_sleep(w));
                        }
                    }
                    waiters.push(ThreadSync::new_sleep(ThreadSyncSleep::new(
                        ThreadSyncReference::Virtual(&*notify),
                        0,
                        twizzler_abi::syscall::ThreadSyncOp::Equal,
                        ThreadSyncFlags::empty(),
                    )));

                    let any_ready = core
                        .ifaceset
                        .iter()
                        .any(|iface| iface.device.has_rx_pending());
                    // Sampled here, not in `pollprobe`: this is the pass that decides to sleep, and
                    // the question is what the ring looked like at that
                    // decision rather than whenever a probe next fires.
                    if let Some(iface) = core.ifaceset.iter().next() {
                        let (bell, tail, nonempty, turn) = iface.device.rx_pending_parts();
                        RX_BELL.store(bell, Ordering::Relaxed);
                        RX_TAIL.store(tail, Ordering::Relaxed);
                        RX_NONEMPTY.store(nonempty as u64, Ordering::Relaxed);
                        RX_TURN.store(turn as u64, Ordering::Relaxed);
                        let (tbell, ttail, _, _) = iface.device.tx_pending_parts();
                        TX_BELL.store(tbell, Ordering::Relaxed);
                        TX_TAIL.store(ttail, Ordering::Relaxed);
                    }
                    core_held_note(1, __t_held2.elapsed());
                    let deferred = core.take_deferred();
                    drop(core);
                    core_held_note(0, __t_held.elapsed());
                    deferred.run();
                    check_tracking();
                    let n = notify.swap(0, Ordering::SeqCst);
                    POLL_ITERS.fetch_add(1, Ordering::Relaxed);
                    if !any_ready && n == 0 {
                        POLL_SLEEPS.fetch_add(1, Ordering::Relaxed);
                        POLL_PHASE.store(5, Ordering::Relaxed);
                        // A bounded fallback when smoltcp has no deadline of its own. `poll_delay`
                        // returns None for an idle compartment, which made this an *unbounded*
                        // sleep on the rx waiter -- so a single missed wake
                        // wedged the compartment permanently rather than
                        // delaying it. Measured (udpdiag2): the UDP peer's
                        // poll thread ran five iterations and its last sleep never returned while
                        // 128 frames sat queued for it. A poll thread that
                        // can only be woken by a waiter it does not control
                        // should not stake liveness on that waiter being perfect.
                        // Capped, not just defaulted. Two separate ways this sleep could run long:
                        // `poll_delay()` returns None for an idle compartment (unbounded sleep),
                        // and it can also return a *large* deadline when no
                        // socket has near-term work. Either way the
                        // thread's liveness rests entirely on a waiter it does not
                        // control, which is why a UDP echo server parked in kevent never woke while
                        // 128 frames sat queued for it. Capping makes a missed wake cost <=50ms
                        // instead of costing the compartment.
                        //
                        // The `missed` counter that used to sit after this sleep is gone with the
                        // rest of the SLEEPPROBE diagnostics (stripped for
                        // timing arms, prereg-mss-0827.md) and should not
                        // be restored as it was: `rx pending && !notified` is equally
                        // the signature of the rx waiter firing *correctly*, so it could not tell a
                        // dropped wake from a working one. Time the sleep and compare against
                        // FALLBACK if that question is asked again.
                        // smoltcp's own deadline, or nothing. There is no fallback floor any more.
                        //
                        // A poll thread that wakes periodically "in case it missed something"
                        // cannot tell a complete wait set from a broken
                        // one: every missed wake becomes latency rather
                        // than a fault, permanently invisible, and it was the only
                        // reason `Pair::progress` had to exist. The wait set above is now the whole
                        // set the client can be woken by -- it reads exactly two queue sides, rx
                        // submissions via `recv_msg` and tx completions via `check_completions`,
                        // and both are in it, plus `notify` for
                        // same-compartment state changes. Anything
                        // still missing is now a hang the stall watchdog names, which is the point.
                        let timeout: Option<std::time::Duration> = match POLL_FALLBACK_MS {
                            Some(ms) => {
                                let cap = std::time::Duration::from_millis(ms);
                                Some(time.map(|t| t.into()).unwrap_or(cap).min(cap))
                            }
                            None => time.map(|t| t.into()),
                        };
                        let t0 = std::time::Instant::now();
                        // Published before the syscall, so a sleep that never returns is still
                        // describable. Order matters: timestamp and request first, then the entry
                        // count, so a reader that sees enter>exit always has a valid T0 to
                        // subtract.
                        POLL_SLEEP_REQ_MS.store(
                            timeout.map(|t| t.as_millis() as u64).unwrap_or(u64::MAX),
                            Ordering::Relaxed,
                        );
                        POLL_SLEEP_T0_MS.store(mono_ms(), Ordering::Relaxed);
                        POLL_SLEEP_ENTER.fetch_add(1, Ordering::Relaxed);
                        let _ = sys_thread_sync(&mut waiters, timeout);
                        POLL_SLEEP_EXIT.fetch_add(1, Ordering::Relaxed);
                        let slept = t0.elapsed();
                        POLL_MAX_SLEEP_MS.fetch_max(slept.as_millis() as u64, Ordering::Relaxed);
                        // Only when smoltcp named a deadline. An unbounded sleep ending on a word
                        // is now the design, so it is not an overshoot and
                        // must not be counted as one.
                        if let Some(timeout) = timeout {
                            if slept > timeout * 4 + std::time::Duration::from_millis(10) {
                                POLL_OVERSLEPT.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            });

        Self {
            core,
            notify,
            _polling_thread: thread.unwrap(),
            nc_handle,
            nc_addr,
        }
    }

    pub fn allocate_port(&self, port: Option<u16>) -> Option<u16> {
        let r = net_alloc_port(self.nc_handle, port);
        r.ok()
    }

    pub fn return_port(&self, port: u16) {
        let _ = net_release_port(self.nc_handle, port);
    }

    /// The address of the local process holding `port`, and whether it is this one.
    pub fn port_owner(&self, port: u16) -> Option<(std::net::Ipv4Addr, bool)> {
        let owner = net_port_owner(self.nc_handle, port).ok()?;
        Some((owner, self.nc_addr == owner))
    }

    pub fn get_ephemeral_port(&self) -> Option<u16> {
        self.allocate_port(None)
    }

    pub(super) fn wake(&self) {
        self.notify.store(1, Ordering::SeqCst);
        sys_thread_sync(
            &mut [ThreadSync::new_wake(ThreadSyncWake::new(
                ThreadSyncReference::Virtual(&*self.notify),
                usize::MAX,
            ))],
            None,
        )
        .unwrap();
    }

    pub fn add_socket(&self, socket: Socket<'static>) -> SocketHandle {
        self.core.lock().unwrap().add_socket(socket)
    }

    pub fn add_udp_socket(&self, socket: SmolUdpSocket<'static>) -> SocketHandle {
        self.core.lock().unwrap().add_udp_socket(socket)
    }

    // Block until f returns Ok(R), and then return R. Note that f may be called multiple times,
    // and it may be called spuriously. If f returns Err(e) with e.kind() anything other than
    // NonBlock, return the error.
    //
    // With a `timeout`, a blocking call gives up with the closure's WouldBlock once that long has
    // passed without f succeeding.
    //
    // A blocked call sleeps until `on` could have changed; see `Blocked`.
    pub fn blocking<R>(
        &self,
        on: Blocked,
        non_block: bool,
        timeout: Option<std::time::Duration>,
        f: impl FnMut(&mut Core) -> std::io::Result<R>,
    ) -> std::io::Result<R> {
        self.blocking_inner(on, non_block, false, timeout, f)
    }

    /// `blocking`, for operations that queue egress.
    ///
    /// The fast path returns before `core.poll()` and before `self.wake()`, so a `send_slice`
    /// that succeeds immediately queues a datagram and tells nobody. The poll thread is asleep on
    /// `notify` with no timeout -- `Interface::poll_delay` yields `None`, and it computed that
    /// deadline before the send existed -- so the datagram waits for an unrelated wakeup. Whether
    /// it leaves at all then depends on incidental traffic landing inside the peer's timeout,
    /// which is what made the flake intermittent rather than total.
    ///
    /// Measured before this change: the UDP peer's engine ran `calls == fastok == 16`,
    /// `wakes == 0` in every round, pass and fail alike -- it never once took the slow path, so
    /// it never polled and never woke anything. Only `polls` differed (1 when it failed, 3-4 when
    /// it passed), i.e. delivery was decided entirely by how often the background poll thread
    /// happened to run for reasons of its own.
    ///
    /// Kept separate from `blocking` rather than made unconditional: `blocking` is generic over
    /// its closure and cannot tell a send from a read, and an unconditional wake would put a
    /// syscall on every socket operation. Here the closure returns Ok only when `send_slice`
    /// succeeded, so the wake is conditioned on egress actually having been queued.
    pub fn blocking_egress<R>(
        &self,
        on: Blocked,
        non_block: bool,
        timeout: Option<std::time::Duration>,
        f: impl FnMut(&mut Core) -> std::io::Result<R>,
    ) -> std::io::Result<R> {
        self.blocking_inner(on, non_block, true, timeout, f)
    }

    fn blocking_inner<R>(
        &self,
        on: Blocked,
        non_block: bool,
        egress: bool,
        timeout: Option<std::time::Duration>,
        mut f: impl FnMut(&mut Core) -> std::io::Result<R>,
    ) -> std::io::Result<R> {
        // Before the lock, not after: a compartment wedged on `core` or asleep in `wait` still
        // proves itself armed and alive, which is what makes its later zeros readable.
        if (ENGINE_CALLS.fetch_add(1, Ordering::Relaxed) + 1).is_power_of_two() {
            pollprobe("call");
        }
        let mut core = self.core.lock().unwrap();
        if let Ok(r) = f(&mut *core) {
            ENGINE_FAST_OK.fetch_add(1, Ordering::Relaxed);
            if egress {
                // Guard first: wake() is a syscall, and holding the core mutex across it would
                // serialise every other socket operation behind the poll thread waking up.
                drop(core);
                ENGINE_TXWAKE.fetch_add(1, Ordering::Relaxed);
                self.wake();
            }
            return Ok(r);
        }
        let deadline = timeout.map(|t| std::time::Instant::now() + t);
        // Immediately poll, since we wait to have as up-to-date state as possible.
        core.poll();
        let mut deferred = core.take_deferred();
        // **Not for non-blocking callers, and not while holding `core`.**
        //
        // The fast path above drops the guard before `wake()` and explains why: it is a syscall,
        // and holding the core mutex across it serialises every other socket operation --
        // including the poll thread this is trying to wake -- behind it. That rule was not
        // applied here, and this is the hot path for non-blocking I/O.
        //
        // Measured: in a healthy round this path is entered ~10 times. In every wedged round it
        // is entered **80-90 million** times, because `net_read_within`/`net_write_within` retry
        // in a tight `yield_now` loop and each retry cost a full interface poll plus a wake
        // syscall taken under the lock. The poll thread cannot get `core` often enough to
        // transmit, so no data arrives, so the caller retries harder -- self-reinforcing, and it
        // turns a transient stall into a permanent one.
        //
        // For a non-blocking caller the wake is also simply redundant: we just polled inline, so
        // asking the poll thread to wake and poll again immediately buys nothing.
        //
        // This is the amplifier, not necessarily the initiator: something stops data flowing
        // first. Removing it makes a stall recoverable rather than terminal.
        if !non_block {
            drop(core);
            std::mem::take(&mut deferred).run();
            self.wake();
            core = self.core.lock().unwrap();
        }
        let mut sleeper: Option<Arc<Sleeper>> = None;
        let res = loop {
            match f(&mut *core) {
                Ok(r) => break Ok(r),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if non_block {
                        ENGINE_NB_SLOW.fetch_add(1, Ordering::Relaxed);
                        break Err(e);
                    }
                    // Registered under the same guard as the failed check, and `wait` releases it
                    // atomically, so any `Core::poll` that makes `on` ready finds this sleeper.
                    let s = sleeper.get_or_insert_with(|| {
                        let s = Arc::new(Sleeper {
                            on,
                            cv: Condvar::new(),
                            notified: AtomicBool::new(false),
                        });
                        core.sleepers.push(s.clone());
                        s
                    });
                    s.notified.store(false, Ordering::Relaxed);
                    core = match deadline {
                        None => s.cv.wait(core).unwrap(),
                        Some(deadline) => {
                            let left =
                                deadline.saturating_duration_since(std::time::Instant::now());
                            if left.is_zero() {
                                break Err(e);
                            }
                            s.cv.wait_timeout(core, left).unwrap().0
                        }
                    };
                    ENGINE_WAKES.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => break Err(e),
            }
        };
        if let Some(s) = sleeper {
            let i = core.sleepers.iter().position(|c| Arc::ptr_eq(c, &s));
            core.sleepers.swap_remove(i.unwrap());
        }
        drop(core);
        deferred.run();
        if res.is_ok() {
            // `wake()` is a syscall: not under `core`.
            self.wake();
        }
        res
    }

    /// Queue a dropped socket for release. `owns_port` says whether `port` goes back to net-srv
    /// with it, which it does not for a stream that came from a listener.
    pub fn track(&self, handle: SocketHandle, port: u16, owns_port: bool, kind: SockKind) {
        let port = if owns_port { port } else { 0 };
        let mut core = self.core.lock().unwrap();
        let polls = core.polls;
        core.tracking.push((handle, port, kind, polls));
        TRACKING_LEN.fetch_add(1, Ordering::Relaxed);
    }

    pub fn with_iface_for<R>(
        &self,
        addr: SocketAddr,
        f: impl FnOnce(&mut Interface) -> R,
    ) -> Option<R> {
        self.core.lock().unwrap().find_iface_for(addr).map(|i| f(i))
    }
}

impl Core {
    fn new(ifaceset: Vec<IfaceSet>) -> Self {
        let socketset = SocketSet::new(Vec::new());
        Self {
            socketset,
            ifaceset,
            tracking: Vec::new(),
            polls: 0,
            agg_scratch: HashMap::new(),
            sleepers: Vec::new(),
            groups: HashMap::new(),
            listeners: HashMap::new(),
            group_last_state: std::cell::RefCell::new(HashMap::new()),
            live: HashSet::new(),
            grave: Grave::new(),
            deferred: Deferred::default(),
        }
    }

    fn take_deferred(&mut self) -> Deferred {
        std::mem::take(&mut self.deferred)
    }

    pub fn add_dns_socket(&mut self, sock: DnsSocket<'static>) -> SocketHandle {
        let handle = self.socketset.add(sock);
        self.live.insert(handle);
        handle
    }

    pub fn add_udp_socket(&mut self, sock: SmolUdpSocket<'static>) -> SocketHandle {
        let handle = self.socketset.add(sock);
        self.live.insert(handle);
        WAITERS.init_waiter(WaitKey::Sock(handle));
        self.refresh_waiter(handle);
        handle
    }

    pub fn add_socket(&mut self, sock: Socket<'static>) -> SocketHandle {
        let handle = self.socketset.add(sock);
        self.live.insert(handle);
        WAITERS.init_waiter(WaitKey::Sock(handle));
        self.refresh_waiter(handle);
        handle
    }

    /// Start taking connections on `port`, with readiness published as `group`. False if the port
    /// already has a listener.
    pub fn listen(&mut self, port: u16, group: u64, limit: usize) -> bool {
        if self.listeners.contains_key(&port) {
            return false;
        }
        let pending = Vec::new();
        self.listeners.insert(
            port,
            Listener {
                group,
                limit,
                pending,
            },
        );
        true
    }

    pub fn set_backlog(&mut self, port: u16, limit: usize) {
        if let Some(listener) = self.listeners.get_mut(&port) {
            listener.limit = limit;
        }
    }

    /// Stop listening on `port`, resetting the connections nobody accepted, and free its group.
    pub fn unlisten(&mut self, port: u16) {
        let Some(listener) = self.listeners.remove(&port) else {
            return;
        };
        for handle in listener.pending {
            self.get_mutable_socket(handle).abort();
            self.retire_socket(handle);
        }
        WAITERS.free_group(listener.group);
    }

    pub fn accept_ready(&self, port: u16) -> bool {
        self.listeners.get(&port).is_some_and(|listener| {
            listener
                .pending
                .iter()
                .any(|h| listener_socket_ready(self.socketset.get(*h)))
        })
    }

    /// Take the oldest established connection on `port`, as a stream socket with a readiness
    /// identity of its own.
    pub fn accept(&mut self, port: u16) -> Option<(SocketHandle, SocketAddr)> {
        let listener = self.listeners.get_mut(&port)?;
        let idx = listener
            .pending
            .iter()
            .position(|h| listener_socket_ready(self.socketset.get(*h)))?;
        let (handle, group) = (listener.pending.remove(idx), listener.group);
        let remote = self.get_mutable_socket(handle).remote_endpoint().unwrap();
        self.groups.remove(&handle);
        WAITERS.init_waiter(WaitKey::Sock(handle));
        self.refresh_waiter(handle);
        self.refresh_group(group);
        Some((handle, SocketAddr::from((remote.addr, remote.port))))
    }

    /// Release pending sockets that will never be accepted: closed (the handshake timed out, or
    /// the connection was reset before accept), or listening again (their SYN was not taken, or
    /// the handshake was reset). The next SYN gets a fresh one.
    fn reap_pending(&mut self) {
        let mut dead = Vec::new();
        for listener in self.listeners.values_mut() {
            listener.pending.retain(|h| {
                let sock = self.socketset.get_mut::<Socket<'static>>(*h);
                match sock.state() {
                    State::Closed | State::Listen => {
                        dead.push(*h);
                        false
                    }
                    State::SynReceived => true,
                    // The handshake is done, and an established connection may sit idle.
                    _ => {
                        sock.set_timeout(None);
                        true
                    }
                }
            });
        }
        for handle in dead {
            self.release_socket(handle);
        }
    }

    fn wait_key(&self, handle: SocketHandle) -> WaitKey {
        match self.groups.get(&handle) {
            Some(&group) => WaitKey::Group(group),
            None => WaitKey::Sock(handle),
        }
    }

    /// Queue `handle` for release once it closes, taking it out of any listener group first: a dead
    /// socket left in a group would pin the group readable forever (listener_socket_ready is true
    /// for a closed socket), which spins every poller watching it.
    pub fn retire_socket(&mut self, handle: SocketHandle) {
        if let Some(group) = self.groups.remove(&handle) {
            self.refresh_group(group);
        }
        self.tracking.push((handle, 0, SockKind::Tcp, self.polls));
        TRACKING_LEN.fetch_add(1, Ordering::Relaxed);
    }

    /// TCP only, despite the name: `Socket` here is `tcp::Socket`, not the enum (see the `use`
    /// at the top of this file).
    ///
    /// # Panics
    /// If `handle` refers to a UDP or DNS socket, or to a socket already removed from the set.
    pub fn get_mutable_socket(&mut self, handle: SocketHandle) -> &mut Socket<'static> {
        self.socketset.get_mut(handle)
    }

    pub fn get_mutable_udp_socket(&mut self, handle: SocketHandle) -> &mut SmolUdpSocket<'static> {
        self.socketset.get_mut(handle)
    }

    pub fn get_mutable_dns_socket(&mut self, handle: SocketHandle) -> &mut DnsSocket<'static> {
        self.socketset.get_mut(handle)
    }

    /// Move a tracked stream in TIME-WAIT to the grave, keeping its port until it closes.
    fn bury(&mut self, handle: SocketHandle, port: u16) -> bool {
        let sock = self.get_mutable_socket(handle);
        let (Some(local), Some(remote)) = (sock.local_endpoint(), sock.remote_endpoint()) else {
            return false;
        };
        if self.groups.contains_key(&handle) {
            return false;
        }
        self.live.remove(&handle);
        let sock = self.socketset.remove(handle);
        WAITERS.mark_waiter(WaitKey::Sock(handle), true, true);
        self.wake_sleepers();
        let gh = self.grave.set.add(sock);
        self.grave.by_ends.insert((local, remote), gh);
        self.grave.members.push((gh, port, (local, remote)));
        self.grave.next.get_or_insert(Instant::now() + GRAVE_TICK);
        true
    }

    /// Drop grave members that have closed; returns their ports.
    fn reap_grave(&mut self) -> Vec<u16> {
        if !GRAVE_DUE.swap(false, Ordering::Relaxed) {
            return Vec::new();
        }
        let mut ports: Vec<u16> = std::mem::take(&mut self.grave.evicted)
            .into_iter()
            .filter(|&p| p != 0)
            .collect();
        let Grave { set, by_ends, members, .. } = &mut self.grave;
        members.retain(|&(h, port, ends)| {
            if set.get::<Socket>(h).state() != State::Closed {
                return true;
            }
            set.remove(h);
            by_ends.remove(&ends);
            if port != 0 {
                ports.push(port);
            }
            false
        });
        let empty = members.is_empty();
        if empty {
            self.grave.next = None;
        }
        ports
    }

    pub fn release_socket(&mut self, handle: SocketHandle) {
        if twizzler_net::diag_enabled("net") {
            twizzler_abi::klog_println!(
                "SOCKREL octet={} {:?}",
                ENGINE_OCTET.load(Ordering::Relaxed),
                handle
            );
        }
        let group = self.groups.remove(&handle);
        self.live.remove(&handle);
        self.socketset.remove(handle);
        match group {
            // The group outlives its members, so recompute rather than forcing it ready.
            Some(group) => self.refresh_group(group),
            // Closing must wake both a blocked reader and a blocked writer, so mark both sides
            // ready: mark_waiter only wakes a side it transitions to ready.
            None => WAITERS.mark_waiter(WaitKey::Sock(handle), true, true),
        }
        self.wake_sleepers();
    }

    /// Wake each blocked call that would now return. Call after any change to socket state that
    /// does not come from `poll`.
    pub fn wake_sleepers(&self) {
        for s in &self.sleepers {
            if !s.notified.load(Ordering::Relaxed) && self.unblocked(s.on) {
                s.notified.store(true, Ordering::Relaxed);
                s.cv.notify_one();
            }
        }
    }

    fn unblocked(&self, on: Blocked) -> bool {
        use smoltcp::socket::Socket as S;
        let sock = |h| {
            self.live
                .contains(&h)
                .then(|| self.socketset.get::<S<'static>>(h))
        };
        match on {
            Blocked::Accept(port) => !self.listeners.contains_key(&port) || self.accept_ready(port),
            Blocked::Read(h) => match sock(h) {
                Some(S::Tcp(s)) => stream_socket_ready(s, false),
                Some(S::Udp(s)) => udp_socket_ready(s, false),
                _ => true,
            },
            Blocked::Write(h) => match sock(h) {
                Some(S::Tcp(s)) => s.can_send() || !s.may_send(),
                Some(S::Udp(s)) => s.can_send() || !s.is_open(),
                _ => true,
            },
            Blocked::Connect(h) => match sock(h) {
                Some(S::Tcp(s)) => s.may_send() || s.may_recv() || !s.is_active(),
                _ => true,
            },
        }
    }

    /// Readiness of one socket, as its wait key's contributor. A listening socket's is "accept()
    /// has work here" rather than "there are bytes to read"; see listener_socket_ready.
    // `sock` is the enum, spelled out because a bare `Socket` in this file is `tcp::Socket`.
    fn socket_readiness(
        &self,
        handle: SocketHandle,
        sock: &smoltcp::socket::Socket<'static>,
    ) -> (bool, bool) {
        match sock {
            // rx_shutdown is per-fd and invisible here, so it is passed as false: this publishes
            // the socket's own readiness. A locally read-shutdown fd is still reported ready by
            // can_read, which does see the flag, and poll ORs the two.
            smoltcp::socket::Socket::Udp(socket) => {
                (udp_socket_ready(socket, false), socket.can_send())
            }
            smoltcp::socket::Socket::Tcp(socket) => {
                if self.groups.contains_key(&handle) {
                    // Write is meaningless for a listener; SmolTcpListener::can_write agrees.
                    (listener_socket_ready(socket), false)
                } else {
                    (stream_socket_ready(socket, false), socket.can_send())
                }
            }
            _ => (false, false),
        }
    }

    /// Re-publish one readiness source's state into its wait words, using the same expressions
    /// poll() uses. Call this after an app-side operation changes readiness -- a read that drains
    /// the receive buffer, a write that fills the send buffer, an accept that takes a connection
    /// out of a listener group. Without it the words only move on the background poll pass, so a
    /// drain followed by a refill before the next pass is never observed as a not-ready period at
    /// all, which is fatal for any edge-triggered consumer (see the EV_CLEAR handling in
    /// runtime::file::kqueue).
    pub fn refresh_waiter(&self, handle: SocketHandle) {
        self.refresh_key(self.wait_key(handle));
    }

    /// Per-state census of every listener group, sampled on a schedule the poll loop controls.
    ///
    /// Not in `refresh_key`: that fires from `waitpoint()`, which a peer calls once, so it sampled
    /// only the instants either side of the window under test and nothing within it. `Core::poll`
    /// publishes through `mark_waiter` directly and bypasses `refresh_key` altogether.
    pub fn census_groups(&self) {
        let groups: std::collections::BTreeSet<u64> = self.groups.values().copied().collect();
        for g in groups {
            let mut census = [0u16; 11];
            let mut ready = false;
            for (handle, sock) in self.socketset.iter() {
                if self.wait_key(handle) != WaitKey::Group(g) {
                    continue;
                }
                let (r, _) = self.socket_readiness(handle, sock);
                ready |= r;
                if let smoltcp::socket::Socket::Tcp(t) = sock {
                    census[match t.state() {
                        State::Closed => 0,
                        State::Listen => 1,
                        State::SynSent => 2,
                        State::SynReceived => 3,
                        State::Established => 4,
                        State::FinWait1 => 5,
                        State::FinWait2 => 6,
                        State::CloseWait => 7,
                        State::Closing => 8,
                        State::LastAck => 9,
                        State::TimeWait => 10,
                    }] += 1;
                }
            }
            if !ready {
                groupcensus(
                    "pollthread",
                    GROUP_NOTREADY.fetch_add(1, Ordering::Relaxed) + 1,
                    &census,
                );
            }
        }
    }

    pub fn refresh_group(&self, group: u64) {
        self.refresh_key(WaitKey::Group(group));
    }

    fn refresh_key(&self, key: WaitKey) {
        let (read, write) = match key {
            // A Sock key has exactly one contributor and we know which one, so look it up rather
            // than walking the set. This is on the per-read and per-write path -- every `read()`
            // and `write()` calls refresh_waiter -- where the scan cost one `groups` hash probe
            // per socket in the set, per syscall. (Reaching here with Sock(h) implies h is not in
            // a group: refresh_waiter routes through wait_key, which yields Group for a member.)
            WaitKey::Sock(handle) => {
                if self.live.contains(&handle) {
                    self.socket_readiness(
                        handle,
                        self.socketset
                            .get::<smoltcp::socket::Socket<'static>>(handle),
                    )
                } else {
                    (false, false)
                }
            }
            // A group aggregates every member, so it genuinely needs the walk.
            WaitKey::Group(_) => {
                let (mut read, mut write) = (false, false);
                // Per-state census of the backlog, for the not-ready case below.
                let mut census = [0u16; 11];
                for (handle, sock) in self.socketset.iter() {
                    if self.wait_key(handle) != key {
                        continue;
                    }
                    let (r, w) = self.socket_readiness(handle, sock);
                    read |= r;
                    write |= w;
                    if let smoltcp::socket::Socket::Tcp(t) = sock {
                        if twizzler_net::diag_enabled("net") {
                            let prev = self.group_last_state.borrow_mut().insert(handle, t.state());
                            if prev != Some(t.state()) {
                                twizzler_abi::klog_println!(
                                    "GROUPSTATE octet={} {:?} {:?}->{:?} remote={:?} ready={} now={}",
                                    ENGINE_OCTET.load(Ordering::Relaxed),
                                    handle,
                                    prev,
                                    t.state(),
                                    t.remote_endpoint(),
                                    r,
                                    Instant::now().total_millis()
                                );
                            }
                        }
                        census[match t.state() {
                            State::Closed => 0,
                            State::Listen => 1,
                            State::SynSent => 2,
                            State::SynReceived => 3,
                            State::Established => 4,
                            State::FinWait1 => 5,
                            State::FinWait2 => 6,
                            State::CloseWait => 7,
                            State::Closing => 8,
                            State::LastAck => 9,
                            State::TimeWait => 10,
                        }] += 1;
                    }
                }
                if !read {
                    let n = GROUP_NOTREADY.fetch_add(1, Ordering::Relaxed) + 1;
                    if n.is_power_of_two() {
                        groupcensus("readiness", n, &census);
                    }
                }
                (read, write)
            }
        };
        WAITERS.mark_waiter(key, read, write);
    }

    /// The wakes this owes are left in `deferred`; take them and make them after unlocking.
    fn poll(&mut self) -> bool {
        ENGINE_POLLS.fetch_add(1, Ordering::Relaxed);
        self.polls += 1;
        POLL_SUB.store(10, Ordering::Relaxed);
        let mut res = false;
        let Self {
            socketset,
            listeners,
            groups,
            live,
            deferred,
            grave,
            ..
        } = self;
        for ifaceset in &mut self.ifaceset {
            res |= ifaceset.poll(socketset, grave, &mut |frame, socketset| {
                admit_syn(frame, socketset, listeners, groups, live)
            });
            deferred
                .rings
                .extend(ifaceset.device.take_owed_rings().into_iter().flatten());
        }
        self.reap_pending();
        POLL_SUB.store(15, Ordering::Relaxed);
        // Aggregate before publishing: several listening sockets share one WaitKey, and marking
        // them one at a time would let a not-ready sibling clear a ready one's word (and count
        // a bogus falling edge while doing it).
        //
        // Every pass, not only when `res`: a TCP timer can close a socket inside `poll_egress`
        // without anything being sent, which smoltcp does not report.
        POLL_SUB.store(16, Ordering::Relaxed);
        let mut agg = std::mem::take(&mut self.agg_scratch);
        agg.clear();
        for (handle, sock) in self.socketset.iter() {
            let (read, write) = self.socket_readiness(handle, sock);
            let entry = agg.entry(self.wait_key(handle)).or_insert((false, false));
            entry.0 |= read;
            entry.1 |= write;
        }
        POLL_SUB.store(17, Ordering::Relaxed);
        for (key, (read, write)) in agg.drain() {
            WAITERS.mark_waiter_into(key, read, write, Some(&mut self.deferred.words));
        }
        self.agg_scratch = agg;
        POLL_SUB.store(18, Ordering::Relaxed);
        if res {
            let woken: Vec<Arc<Sleeper>> = self
                .sleepers
                .iter()
                .filter(|s| !s.notified.load(Ordering::Relaxed) && self.unblocked(s.on))
                .cloned()
                .collect();
            for s in &woken {
                s.notified.store(true, Ordering::Relaxed);
            }
            self.deferred.sleepers.extend(woken);
            POLL_SUB.store(19, Ordering::Relaxed);
        }
        // NOTE: notifying *unconditionally* here livelocks, and briefly did.
        //
        // The bug being fixed was real: `res` is smoltcp's `SocketStateChanged`, which cannot see
        // `check_completions()` reclaiming tx packets, so a sender blocked for want of a slot
        // slept through the event it was waiting for. But notifying on every poll instead closes a
        // cycle -- `blocking_inner`'s WouldBlock arm called `wake()` before it waited, so the woken
        // sender's failed retry wakes the poll thread, which polls, which notifies, forever.
        // Progress is reported through `IfaceSet::poll` (see `Pair::progress`) instead, so the
        // notify stays conditional and only fires when something a waiter cares about happened.
        res
    }

    fn poll_time(&mut self) -> Option<Duration> {
        let mut min_time = None;
        for ifaceset in &mut self.ifaceset {
            if let Some(time) = ifaceset.poll_time(&mut self.socketset, &self.grave) {
                min_time = Some(min_time.map_or(time, |t: Duration| t.min(time)));
            }
        }
        min_time
    }

    fn find_iface_for(&mut self, addr: SocketAddr) -> Option<&mut Interface> {
        for ifaceset in &mut self.ifaceset {
            if let Some(iface) = ifaceset.find_iface_for(addr) {
                return Some(iface);
            }
        }
        None
    }

    pub fn iface_for_dns(&mut self) -> Option<&mut Interface> {
        for ifaceset in &mut self.ifaceset {
            if let Some(iface) = ifaceset.find_iface_for_dns() {
                return Some(iface);
            }
        }
        None
    }
}

fn get_twznet_device_and_interface() -> (Interface, NetClient) {
    // Static address. net-srv hands out addresses in the order compartments happen to open a
    // client, which is fine for talking to the outside world but leaves two compartments unable
    // to name each other ahead of time -- so a test that needs a client and a server in separate
    // compartments can pin both, and init pins sshd to the address QEMU's hostfwd targets. The
    // octet is asked of net-srv first, so the MAC matches it and the server knows it is taken;
    // if the server refuses (another client holds it, or a just-exited one has not been reaped
    // yet) the address is still used here, as it always was: on-host delivery is keyed on MAC
    // and slirp NATs whatever source address it sees.
    let pinned = std::env::var("TWZ_NET_ADDR")
        .ok()
        .and_then(|a| a.parse::<std::net::IpAddr>().ok());
    let requested_octet = match pinned {
        Some(std::net::IpAddr::V4(v4)) if v4.octets()[..3] == [10, 0, 2] => v4.octets()[3],
        _ => 0,
    };
    let mut device = match NetClient::open(NetClientConfig { requested_octet }) {
        Ok(device) => device,
        Err(e) if requested_octet != 0 => {
            tracing::warn!(
                "net-srv refused octet {} ({}); using it unregistered",
                requested_octet,
                e
            );
            NetClient::open(NetClientConfig::default()).unwrap()
        }
        Err(e) => panic!("failed to open net client: {}", e),
    };

    // Create interface
    let mut config = Config::new(device.info.hwaddr.into());
    config.random_seed = std::random::random(..);

    let addr = match pinned {
        Some(addr) => {
            tracing::debug!("using static address {} from TWZ_NET_ADDR", addr);
            addr
        }
        None => device.info.addr,
    };

    // Take the diagnostic octet from the *effective* address, not `device.info.addr`.
    // net-srv hands out 10.0.2.15..30 in whatever order compartments open a client; the tests pin
    // themselves with TWZ_NET_ADDR (.100 parent, .101-.111 peers). Reading net-srv's assignment
    // gave octets 16-30 and no `.106` at all -- an identifier that looks authoritative while
    // quantifying over the wrong set, which is exactly what this file warns about for the
    // "new net client: addr = ..." log line.
    if let std::net::IpAddr::V4(v4) = addr {
        ENGINE_OCTET.store(v4.octets()[3] as u64, Ordering::Relaxed);
    }
    // Outside the `if`, deliberately. This is the positive control -- every compartment that
    // builds an engine announces itself with all counters at their initial values, so silence
    // carries one meaning (no engine was built) rather than standing in for any counter that
    // failed to cross a threshold. Written first *inside* the V4 arm under a comment calling it
    // unconditional, which would have made a non-V4 compartment read as unarmed: the control
    // reacquiring the exact blind spot it exists to remove, behind a comment asserting otherwise.
    // A non-V4 address now reports octet=999, which is a value, not an absence.
    //
    // Force `ENGINE_T0` to initialise *here*, at engine startup, and not wherever it is first
    // dereferenced. It is a `lazy_static`, so its zero point is set by the first reader -- which
    // would otherwise be `mono_ms()` inside the poll thread's sleep bracket. `engms` would then
    // measure "time since the first sleep" while being read as "engine age", and would report a
    // small number no matter which of the two hypotheses were true: an instrument that cannot
    // distinguish the cases it exists to distinguish.
    let _ = *ENGINE_T0;
    pollprobe("init");

    tracing::debug!(
        "setting up interface with addr {} and prefix {}",
        addr,
        device.info.addr_prefix_len
    );
    let mut iface = Interface::new(config, &mut device, Instant::now());
    iface.update_ip_addrs(|ip_addrs| {
        ip_addrs
            .push(IpCidr::new(
                IpAddress::from(addr),
                device.info.addr_prefix_len,
            ))
            .unwrap();
    });
    match device.info.gateway {
        std::net::IpAddr::V4(ipv4_addr) => iface
            .routes_mut()
            .add_default_ipv4_route(Ipv4Address::from(ipv4_addr))
            .unwrap(),
        std::net::IpAddr::V6(ipv6_addr) => iface
            .routes_mut()
            .add_default_ipv6_route(Ipv6Address::from(ipv6_addr))
            .unwrap(),
    };

    (iface, device)
}
