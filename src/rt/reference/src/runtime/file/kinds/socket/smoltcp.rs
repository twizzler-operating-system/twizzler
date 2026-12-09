use std::{
    io::{Error, ErrorKind},
    net::{Shutdown, SocketAddr, ToSocketAddrs},
    str::FromStr,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use secgate::TwzError;
use smoltcp::{
    iface::SocketHandle,
    socket::{
        dns::{GetQueryResultError, Socket as DnsSocket},
        tcp::{Socket, State},
        udp::{Socket as SmolUdpSocket, UdpMetadata},
    },
    storage::{PacketBuffer, PacketMetadata, RingBuffer},
    wire::{IpAddress, IpEndpoint},
};
use twizzler_rt_abi::{
    bindings::{wait_kind, SOCKET_FLAGS_NODELAY},
    fd::SocketAddress,
    io::IoFlags,
};

use super::engine::ENGINE;
use crate::runtime::file::kinds::socket::engine::{
    listener_socket_ready, stream_socket_ready, udp_socket_ready, SockKind, WaitKey, WAITERS,
};

pub type SocketBuffer<'a> = RingBuffer<'a, u8>;

/// `UdpSocket::read_from` outcomes after `can_recv()` said yes: whether `recv()` itself failed.
static UDP_RECV_OK: AtomicU64 = AtomicU64::new(0);
static UDP_RECV_ERR: AtomicU64 = AtomicU64::new(0);

const RX_BUF_SIZE: usize = 65536;
/// Parity with rx, up from 8 KiB.
///
/// This bounds in-flight data from a sender regardless of what the peer advertises: at 8 KiB and
/// an MSS of ~1474 that was ~5.5 segments, so raising the receive window elsewhere could not help
/// a sender. Linux's `tcp_wmem` reaches 4 MiB, but that is a *ceiling under demand* -- it
/// autotunes. Ours is a fixed allocation taken up front, and `SmolTcpListener::BACKLOG` is 8, so
/// every bound port pays 8x this whether or not a connection ever arrives (1 MiB per listener at
/// parity). Matching Linux's constant would be matching a symbol rather than a behaviour; if this
/// still binds, the answer is autotuning, not a bigger number.
const TX_BUF_SIZE: usize = 65536;

// a variant of std's tcplistener using smoltcp's api
pub struct SmolTcpListener {
    listeners: Mutex<Vec<Listener>>,
    local_addr: SocketAddr,
    port: u16,
    // Stable identity for this listener's readiness. accept() swaps socket handles in and out of
    // the backlog, so no individual handle can name the source a poller registered against; the
    // group's words are the OR over whichever sockets are currently in it.
    group: u64,
}

struct Listener {
    socket_handle: SocketHandle,
    local_addr: SocketAddr,
    port: u16,
}

impl Drop for Listener {
    fn drop(&mut self) {
        if twizzler_net::diag_enabled("net") {
            twizzler_abi::klog_println!("LISTENERDROP {:?} port={}", self.socket_handle, self.port);
        }
        ENGINE
            .core
            .lock()
            .unwrap()
            .get_mutable_socket(self.socket_handle)
            .abort();
        ENGINE.track(self.socket_handle, self.port, false, SockKind::Tcp);
        // The RST abort() queued still has to be transmitted by the poll thread.
        super::engine::wake_after_close();
    }
}

impl SmolTcpListener {
    pub fn flags(&self) -> u32 {
        0
    }

    pub fn set_flags(&self, _flags: u32) {}

    pub fn can_read(&self) -> bool {
        let mut core = ENGINE.core.lock().unwrap();
        for listener in self.listeners.lock().unwrap().iter() {
            // Must be the same predicate the engine publishes into the group's wait word: a live
            // check that disagrees with the word makes an edge-triggered consumer wait for an edge
            // that already happened. (can_recv() here also meant a pending connection went
            // unreported until the client sent data.)
            if listener_socket_ready(core.get_mutable_socket(listener.socket_handle)) {
                return true;
            }
        }
        false
    }

    pub fn can_write(&self) -> bool {
        false
    }

    pub fn addr(&self, peer: bool) -> SocketAddress {
        if peer {
            SocketAddress::default()
        } else {
            let mut addr = self.local_addr;
            addr.set_port(self.port);
            addr.into()
        }
    }

    pub fn waitpoint(&self, kind: wait_kind) -> Result<(Arc<AtomicU64>, u64), TwzError> {
        // Engine liveness, reported from the *caller's* thread rather than from the engine's.
        // Every previous readout rode on a line the poll thread had to emit, so a poll thread that
        // stopped also stopped reporting that it had stopped -- four instruments in a row blinded
        // the same way. A listener's waitpoint is driven by the waiting thread, which is the one
        // still demonstrably running when this fails.
        super::engine::report_engine_liveness();
        // See SmolTcpStream::waitpoint. Refreshing the group rather than one socket is the point:
        // readiness here is "any of the backlog has a connection for accept()", and which socket
        // that is changes on every accept.
        ENGINE.core.lock().unwrap().refresh_group(self.group);
        WAITERS.waitpoint(WaitKey::Group(self.group), kind)
    }

    pub fn down_waitpoint(&self, kind: wait_kind) -> Result<(Arc<AtomicU64>, u64), TwzError> {
        ENGINE.core.lock().unwrap().refresh_group(self.group);
        WAITERS.down_waitpoint(WaitKey::Group(self.group), kind)
    }
    /* each_addr():
     * parameters:
     * helper function for bind()
     * processes each address given to see whether it can implement ToSocketAddr, then tries to
     * listen on that addr keeps trying each address until one of them successfully listens
     */
    fn each_addr<A: ToSocketAddrs>(
        sock_addrs: A,
        s: &mut Socket<'static>,
    ) -> Result<(u16, SocketAddr), Error> {
        let addrs = sock_addrs.to_socket_addrs()?;
        for addr in addrs {
            if let Some(port) = ENGINE.allocate_port(Some(addr.port())) {
                match s.listen(port) {
                    Ok(_) => return Ok((port, addr)),
                    Err(_) => {}
                }
            }
        }
        Err(Error::new(
            ErrorKind::AddrNotAvailable,
            "failed to listen on any address",
        ))
    }

    /// Build a listening socket on a port this listener already owns.
    ///
    /// `accept()` runs inside `ENGINE.blocking`, which holds the engine's core lock for the whole
    /// closure, and the rebind there used to go through `do_bind` -> `each_addr` ->
    /// `ENGINE.allocate_port`, i.e. four cross-compartment calls (a monitor lookup, a dynamic-gate
    /// resolve, the net-srv gate, and the handle drop) *with the core lock held*. Every socket
    /// operation in the compartment queues behind those, and a stall anywhere in that path becomes
    /// a stall for the whole network stack. There is nothing to allocate anyway: net-srv already
    /// counts this port against this client, so re-allocating it only bumped a refcount that the
    /// single release on drop never brings back to zero.
    fn listen_on_owned_port(port: u16) -> Result<Socket<'static>, Error> {
        let mut sock = {
            let rx_buffer = SocketBuffer::new(vec![0; RX_BUF_SIZE]);
            let tx_buffer = SocketBuffer::new(vec![0; TX_BUF_SIZE]);
            Socket::new(rx_buffer, tx_buffer)
        };
        sock.listen(port).map_err(|_| {
            Error::new(
                ErrorKind::AddrNotAvailable,
                "failed to listen on owned port",
            )
        })?;
        sock.set_timeout(Some(Self::LISTENER_HALF_OPEN_TIMEOUT));
        Ok(sock)
    }

    /// Reap a handshake that starts and never finishes.
    ///
    /// A socket in SYN-RECEIVED is invisible to every other recovery path: `listener_socket_ready`
    /// excludes it so it is never accepted, `accept()`'s repair branch only fires on `!is_open()`
    /// and SYN-RECEIVED *is* open so it is never rebound, and smoltcp reaps it only via
    /// `timed_out()`, which consults exactly this field. With `BACKLOG` of them pinned the listener
    /// goes silently deaf -- no error, no log, just a port that stops answering.
    ///
    /// Costs nothing while idle, which is the reason it can be unconditional: `Socket::poll_at`
    /// returns `PollAt::Ingress` when `tuple.is_none()` (a listening socket has no peer) and again
    /// when `remote_last_ts.is_none()` (nothing ever received). A deadline therefore exists only
    /// after a packet has arrived -- exactly the half-open case -- so eight idle listeners add no
    /// timer and no wakeups.
    ///
    /// Generous rather than tight: a real handshake completes in milliseconds, and the only thing
    /// this must beat is "forever". `remote_last_ts` refreshes on every received packet, so on an
    /// *accepted* connection this same field would abort a healthy-but-idle stream -- which is why
    /// `accept()` clears it before handing the socket over, and why that clear is load-bearing
    /// rather than tidiness.
    /// smoltcp's own `Duration`, not `core::time::Duration` -- `set_timeout` takes the former.
    ///
    /// Verified against the implementation rather than the doc comment: `set_timeout`'s docs
    /// describe the established-connection case as requiring "data in the transmit buffer", but
    /// `dispatch()` checks `timed_out()` unconditionally (tcp.rs:2389) and closes the socket. So
    /// an accepted-but-idle stream really would be aborted if this were left set, and the clear in
    /// `accept()` is required, not defensive.
    const LISTENER_HALF_OPEN_TIMEOUT: smoltcp::time::Duration =
        smoltcp::time::Duration::from_secs(10);

    fn do_bind<A: ToSocketAddrs>(addrs: A) -> Result<(Socket<'static>, u16, SocketAddr), Error> {
        let mut sock = {
            let rx_buffer = SocketBuffer::new(vec![0; RX_BUF_SIZE]);
            let tx_buffer = SocketBuffer::new(vec![0; TX_BUF_SIZE]);
            Socket::new(rx_buffer, tx_buffer) // this is the listening socket
        };
        let (port, local_address) = Self::each_addr(addrs, &mut sock)?;
        Ok((sock, port, local_address))
    }

    fn bind_once<A: ToSocketAddrs>(addrs: A, group: u64) -> Result<Listener, Error> {
        let (sock, port, local_address) =
            Self::do_bind(addrs).inspect_err(|e| tracing::debug!("do_bind: {e}"))?;
        let handle = ENGINE.add_socket(sock, Some(group));
        let tcp_listener = Listener {
            socket_handle: handle,
            port,
            local_addr: local_address,
        };
        Ok(tcp_listener)
    }
    /* bind
     * accepts: address(es)
     * returns: a tcpsocket
     * creates a tcpsocket and binds the address to that socket.
     * if multiple addresses given, it will attempt to bind to each until successful

        example arguments passed to bind:
        "127.0.0.1:0"
        SocketAddr::from(([127, 0, 0, 1], 443))
        let addrs = [ SocketAddr::from(([127, 0, 0, 1], 80)),  SocketAddr::from(([127, 0, 0, 1], 443)), ];
    */
    const BACKLOG: usize = 8;
    pub fn bind<A: ToSocketAddrs>(addrs: A) -> Result<SmolTcpListener, Error> {
        let group = WAITERS.alloc_group();
        let mut listeners = Vec::with_capacity(Self::BACKLOG);

        for _ in 0..Self::BACKLOG {
            match Self::bind_once(&addrs, group) {
                Ok(listener) => listeners.push(listener),
                Err(e) => {
                    // Any listener already bound will free the group as its socket is released; if
                    // none were, nothing else will.
                    if listeners.is_empty() {
                        WAITERS.free_group(group);
                    }
                    return Err(e);
                }
            }
        }

        let smoltcplistener = SmolTcpListener {
            local_addr: listeners[0].local_addr,
            port: listeners[0].port,
            listeners: Mutex::new(listeners),
            group,
        };
        // all listeners are now in the socket set and in the array within the SmolTcpListener
        Ok(smoltcplistener) // return the first listener
    }

    // accept
    // create a new socket for tcpstream
    // ^^ creating a new one so that the user can call accept() on the previous one again
    // return tcpstream
    /* accept():
     * parameters: -
     * return: (SmolTcpStream, SocketAddr) upon success; Error upon failure
     * takes the current listener and advances the socket's state (in terms of the smoltcp state
     * machine)
     */
    // to think about: each socket must be pulled from the engine and checked for activeness.
    pub fn accept(
        &self,
        flags: IoFlags,
        timeout: Option<Duration>,
    ) -> Result<(SmolTcpStream, SocketAddr), Error> {
        tracing::debug!("accept: {}", self.local_addr);
        ENGINE.blocking(flags.contains(IoFlags::NONBLOCKING), timeout, |core| {
            let mut listeners = self.listeners.lock().unwrap();

            for listener in &mut *listeners {
                let sock = core.get_mutable_socket(listener.socket_handle);
                // Same predicate the engine publishes into the group's wait word, and for the same
                // reason `can_read` uses it: a live check that disagrees with the word strands an
                // edge-triggered consumer. It also keeps accept() from handing out a socket still
                // in SYN-RECEIVED -- see `listener_socket_ready`.
                if listener_socket_ready(sock) {
                    let remote = sock.remote_endpoint().unwrap(); // the socket addr returned is that of the remote endpoint. ie. the client.
                    let remote_addr = SocketAddr::from((remote.addr, remote.port));
                    // creating another listener and swapping self's socket handle
                    let sock = Self::listen_on_owned_port(self.port).inspect_err(|e| {
                        tracing::warn!("failed to rebind new socket after accept: {e}");
                        twizzler_abi::klog_println!(
                            "failed to rebind new socket on {} after accept: {}",
                            self.local_addr,
                            e
                        );
                    })?;
                    // The accepted socket leaves the accept queue and becomes a stream with a
                    // readiness identity of its own; a freshly-bound listener takes its place in
                    // the group. Both sides are then republished, which is what lets the group's
                    // falling edge be recorded when this was the last pending connection.
                    let accepted = listener.socket_handle;
                    // Clear the half-open reaper before this stops being a listener. It fires on
                    // `remote_last_ts + timeout`, and `remote_last_ts` refreshes on every packet
                    // received -- so left in place it would abort an established connection that
                    // is merely idle, which is a far worse failure than the one it prevents.
                    core.get_mutable_socket(accepted).set_timeout(None);
                    core.detach_from_group(accepted);
                    let newhandle = core.add_socket(sock, Some(self.group));
                    listener.socket_handle = newhandle;
                    core.refresh_waiter(accepted);
                    core.refresh_group(self.group);

                    let stream = SmolTcpStream {
                        inner: Arc::new(TcpStreamInner {
                            socket_handle: accepted,
                            port: self.port,
                            is_ephemeral_port: false,
                            rx_shutdown: AtomicBool::new(false),
                        }),
                    };
                    return Ok((stream, remote_addr));
                } else if !sock.is_open() {
                    // Connection was reset?
                    if let Ok(sock) = Self::listen_on_owned_port(self.port).inspect_err(|e| {
                        tracing::warn!("failed to rebind socket after detecting reset: {e}");
                        twizzler_abi::klog_println!(
                            "failed to rebind socket on {} after detecting reset: {}",
                            self.local_addr,
                            e
                        );
                    }) {
                        let dead = listener.socket_handle;
                        if twizzler_net::diag_enabled("net") {
                            twizzler_abi::klog_println!(
                                "LISTENERREPAIR {:?} port={} state={:?}",
                                dead,
                                self.port,
                                core.get_mutable_socket(dead).state()
                            );
                        }
                        let newhandle = core.add_socket(sock, Some(self.group));
                        listener.socket_handle = newhandle;
                        // Retire the broken socket rather than orphaning it in the group:
                        // listener_socket_ready is true for a closed socket, so leaving it in
                        // would pin the group readable forever and spin every poller on it.
                        // (retire_socket republishes the group itself.)
                        core.retire_socket(dead);
                    }
                }
            }
            Err(Error::from(ErrorKind::WouldBlock))
        })
    }
}

struct TcpStreamInner {
    socket_handle: SocketHandle,
    port: u16,
    is_ephemeral_port: bool,
    rx_shutdown: AtomicBool,
}

pub struct SmolTcpStream {
    inner: Arc<TcpStreamInner>,
}

impl core::fmt::Debug for SmolTcpStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmolTcpStream")
            .field("socket_handle", &self.inner.socket_handle)
            .field("port", &self.inner.port)
            .finish_non_exhaustive()
    }
}

impl SmolTcpStream {
    pub fn flags(&self) -> u32 {
        let mut core = ENGINE.core.lock().unwrap();
        let sock = core.get_mutable_socket(self.inner.socket_handle);
        let mut flags = 0;
        if !sock.nagle_enabled() {
            flags |= SOCKET_FLAGS_NODELAY;
        }
        flags
    }

    pub fn set_flags(&self, flags: u32) {
        let mut core = ENGINE.core.lock().unwrap();
        let sock = core.get_mutable_socket(self.inner.socket_handle);
        if flags & SOCKET_FLAGS_NODELAY != 0 {
            sock.set_nagle_enabled(false);
        }
    }

    pub fn addr(&self, peer: bool) -> SocketAddress {
        let mut core = ENGINE.core.lock().unwrap();
        let sock = core.get_mutable_socket(self.inner.socket_handle);
        let ep = if peer {
            sock.remote_endpoint()
        } else {
            sock.local_endpoint()
        };
        let addr: Option<SocketAddr> = ep.map(|e| {
            let sock: SocketAddr = match e.addr {
                IpAddress::Ipv4(address) => (address, e.port).into(),
                IpAddress::Ipv6(address) => (address, e.port).into(),
            };
            sock
        });
        addr.map(|a| a.into()).unwrap_or_default()
    }

    pub fn waitpoint(&self, kind: wait_kind) -> Result<(Arc<AtomicU64>, u64), TwzError> {
        // Publish current readiness before handing out a waitpoint. Callers compare the word
        // against the live check (SocketKind::is_ready) and expect them to agree; a word left
        // stale by a poll pass that hasn't run yet makes an edge-triggered waiter conclude the
        // wrong thing about which edge it is waiting for.
        ENGINE
            .core
            .lock()
            .unwrap()
            .refresh_waiter(self.inner.socket_handle);
        WAITERS.waitpoint(WaitKey::Sock(self.inner.socket_handle), kind)
    }

    pub fn down_waitpoint(&self, kind: wait_kind) -> Result<(Arc<AtomicU64>, u64), TwzError> {
        // Refresh first for the same reason as waitpoint: a drain that hasn't been published yet
        // has not bumped the falling-edge counter, and the caller would miss it.
        ENGINE
            .core
            .lock()
            .unwrap()
            .refresh_waiter(self.inner.socket_handle);
        WAITERS.down_waitpoint(WaitKey::Sock(self.inner.socket_handle), kind)
    }
    /// With `IoFlags::WAITALL` a blocking read returns only once `buf` is full, at EOF, or on an
    /// error (which is swallowed if some bytes were already taken). `IoFlags::PEEK` leaves the
    /// data queued and takes precedence.
    pub fn read(
        &self,
        buf: &mut [u8],
        flags: IoFlags,
        timeout: Option<Duration>,
    ) -> Result<usize, Error> {
        let non_block = flags.contains(IoFlags::NONBLOCKING);
        let peek = flags.contains(IoFlags::PEEK);
        let wait_all = flags.contains(IoFlags::WAITALL) && !peek && !non_block;
        let mut done = 0;
        let res = ENGINE.blocking(non_block, timeout, |core| {
            let socket = core.get_mutable_socket(self.inner.socket_handle);
            if socket.can_recv() {
                if peek {
                    return Ok(socket.peek_slice(buf).unwrap());
                }
                done += socket.recv_slice(&mut buf[done..]).unwrap();
                // This read may have drained the socket; publish that before anyone waits on it.
                core.refresh_waiter(self.inner.socket_handle);
                if !wait_all || done == buf.len() {
                    return Ok(done);
                }
            }
            let socket = core.get_mutable_socket(self.inner.socket_handle);
            if stream_socket_ready(socket, self.inner.rx_shutdown.load(Ordering::SeqCst)) {
                self.inner.rx_shutdown.store(true, Ordering::SeqCst);
                Ok(done)
            } else {
                Err(ErrorKind::WouldBlock.into())
            }
        });
        if done > 0 {
            return Ok(done);
        }
        res
    }
}

impl SmolTcpStream {
    /* write():
     * parameters - reference to data to be written (represented as an array of u8)
     * result - number of bytes written upon success; error upon error.
     * writes given data to the connected socket.
     */
    pub fn write(
        &self,
        buf: &[u8],
        flags: IoFlags,
        timeout: Option<Duration>,
    ) -> Result<usize, Error> {
        let engine = &ENGINE;
        engine.blocking_egress(flags.contains(IoFlags::NONBLOCKING), timeout, |core| {
            let socket = core.get_mutable_socket(self.inner.socket_handle);
            if socket.can_send() {
                let n = socket.send_slice(buf).unwrap();
                // This write may have filled the send buffer; publish that before anyone waits.
                core.refresh_waiter(self.inner.socket_handle);
                Ok(n)
            } else if !socket.may_send() {
                Err(ErrorKind::ConnectionReset.into())
            } else {
                Err(ErrorKind::WouldBlock.into())
            }
        })
    }
    /* flush():
     */
    pub fn flush(&self) -> Result<(), Error> {
        Ok(())
        // lol this is what std::net::TcpStream::flush() does:
        // https://doc.rust-lang.org/src/std/net/tcp.rs.html#695
        // also smoltcp doesn't have a flush method for its socket buffer
    }
}

impl SmolTcpStream {
    pub fn can_read(&self) -> bool {
        let mut core = ENGINE.core.lock().unwrap();
        let socket = core.get_mutable_socket(self.inner.socket_handle);
        stream_socket_ready(socket, self.inner.rx_shutdown.load(Ordering::SeqCst))
    }

    pub fn can_write(&self) -> bool {
        let mut core = ENGINE.core.lock().unwrap();
        let socket = core.get_mutable_socket(self.inner.socket_handle);
        socket.can_send()
    }

    /* each_addr:
     * helper function for connect()
     * processes each address given to see whether it can implement ToSocketAddr, then tries to
     * connect to that addr keeps trying each address until one of them successfully connects
     * parameters: addresses passed into connect(), reference to socket, reference to
     * interface context, and port.
     * return: port and address
     */
    fn each_addr<A: ToSocketAddrs>(
        sock_addrs: A,
        s: &mut Socket<'static>,
        port: u16,
    ) -> Result<(), Error> {
        let addrs = sock_addrs.to_socket_addrs()?;
        for addr in addrs {
            if let Some(res) =
                ENGINE.with_iface_for(addr, |iface| match s.connect(iface.context(), addr, port) {
                    Ok(_) => return Ok(()),
                    Err(_) => return Err(ErrorKind::AddrNotAvailable.into()),
                })
            {
                return res;
            }
        }
        Err(ErrorKind::AddrNotAvailable.into()) // is that the correct thing to return?
    }
    /* connect():
     * parameters: address(es) a list of addresses may be given. must take a REMOTE HOST'S
     * address return: a smoltcpstream that is connected to the remote server.
     */
    /// A blocking connect that outlasts `timeout` fails with `TimedOut`.
    pub fn connect<A: ToSocketAddrs>(
        flags: IoFlags,
        addr: A,
        timeout: Option<Duration>,
    ) -> Result<SmolTcpStream, Error> {
        let mut sock = {
            // create new socket
            let rx_buffer = SocketBuffer::new(vec![0; RX_BUF_SIZE]);
            let tx_buffer = SocketBuffer::new(vec![0; TX_BUF_SIZE]);
            Socket::new(rx_buffer, tx_buffer)
        };
        let Some(port) = ENGINE.get_ephemeral_port() else {
            return Err(Error::other("dynamic port overflow!"));
        };
        tracing::debug!("connect: {}", port);
        if let Err(e) = Self::each_addr(addr, &mut sock, port) {
            ENGINE.return_port(port);
            return Err(e);
        };
        // Not a listener: a connecting socket's readiness is can_recv/can_send like any stream's.
        // It used to be added as one purely to borrow poll()'s retire-on-first-connection path,
        // which claimed the socket was *readable* on establishment as a side effect.
        let handle = ENGINE.add_socket(sock, None);
        // Built before the wait so that a failed connect drops it, which closes the socket and
        // returns the port.
        let smoltcpstream = SmolTcpStream {
            inner: Arc::new(TcpStreamInner {
                socket_handle: handle,
                port,
                rx_shutdown: AtomicBool::new(false),
                is_ephemeral_port: true,
            }),
        };

        let non_block = flags.contains(IoFlags::NONBLOCKING);
        ENGINE
            .blocking(non_block, timeout, |core| {
                let socket = core.get_mutable_socket(handle);
                if socket.may_send() || socket.may_recv() {
                    Ok(())
                } else if !socket.is_active() {
                    tracing::debug!("connection reset! ({:?})", socket.state());
                    return Err(ErrorKind::ConnectionReset.into());
                } else {
                    Err(ErrorKind::WouldBlock.into())
                }
            })
            .map_err(|e| match e.kind() {
                ErrorKind::WouldBlock if non_block => ErrorKind::InProgress.into(),
                ErrorKind::WouldBlock => ErrorKind::TimedOut.into(),
                _ => e,
            })?;
        Ok(smoltcpstream)
    }

    /* shutdown():
     * parameters: how - an enum of Shutdown that specifies what part of the socket to shutdown.
     *             options are Read, Write, or Both.
     * return: Result<> indicating success, (), or failure, Error
     */
    /*
    "Calling this function multiple times may result in different behavior,
    depending on the operating system. On Linux, the second call will
    return `Ok(())`, but on macOS, it will return `ErrorKind::NotConnected`.
    This may change in the future." -- std::net documentation
    // Twizzler returns Ok(())
    */
    pub fn shutdown(&self, how: Shutdown) -> Result<(), Error> {
        // specifies shutdown of read, write, or both with enum Shutdown
        let engine = &ENGINE;
        let mut core = engine.core.lock().unwrap(); // acquire mutex
        let socket = core.get_mutable_socket(self.inner.socket_handle);
        if socket.state() == State::Closed {
            // if already closed, exit early
            return Ok(());
        }
        match how {
            Shutdown::Read => {
                self.inner.rx_shutdown.store(true, Ordering::SeqCst);
                return Ok(());
            }
            Shutdown::Write => {
                socket.close();
                drop(core);
                super::engine::wake_after_close();
                return Ok(());
            }
            Shutdown::Both => {
                socket.close();
                self.inner.rx_shutdown.store(true, Ordering::SeqCst);
                drop(core);
                super::engine::wake_after_close();
                return Ok(());
            }
        }
    }
}

impl Drop for TcpStreamInner {
    fn drop(&mut self) {
        // Close before tracking: check_tracking releases a tracked socket (and returns its port)
        // only once it reaches State::Closed, and a stream dropped without an explicit shutdown()
        // -- and whose peer never reset it -- had no way of getting there. Such a stream emitted
        // no FIN, lingered in the socket set for the life of the process, and never gave its
        // ephemeral port back. close() is a no-op in the states an explicit shutdown() leaves
        // behind, so doing it unconditionally here is safe.
        // Capture under the lock, report after it. `note_tcp_close` writes to the console, and a
        // syscall inside this critical section blocks every other socket operation in the
        // compartment plus the poll thread -- which would perturb the very race being measured.
        let (lport, raddr, rport, before, after) = {
            let mut core = ENGINE.core.lock().unwrap();
            let sock = core.get_mutable_socket(self.socket_handle);
            // Endpoints captured before close(): they identify which of the ~20 closes per boot
            // this is, which the old global counter could not.
            let (lp, rep) = (sock.local_endpoint(), sock.remote_endpoint());
            let before = sock.state();
            sock.close();
            let after = sock.state();
            (
                lp.map(|e| e.port).unwrap_or(0),
                rep.map(|e| e.addr.into())
                    .unwrap_or(core::net::IpAddr::V4(core::net::Ipv4Addr::UNSPECIFIED)),
                rep.map(|e| e.port).unwrap_or(0),
                before,
                after,
            )
        };
        // Both reports outside the lock, not just one. `note_tcp_drop` reaches `pollprobe` on
        // power-of-two counts, which is a console write -- the same syscall-under-`core` the
        // capture block above exists to avoid, three lines from the comment saying so.
        super::engine::note_tcp_drop(before);
        super::engine::note_tcp_close(lport, raddr, rport, before, after);
        ENGINE.track(
            self.socket_handle,
            self.port,
            self.is_ephemeral_port,
            SockKind::Tcp,
        );
        // The FIN needs a poll pass to go out, and the polling thread may be parked on a timeout
        // computed before the close.
        ENGINE.wake();
    }
}

struct UdpSocketInner {
    socket_handle: SocketHandle,
    port: u16,
    is_ephemeral_port: bool,
    rx_shutdown: AtomicBool,
    connect_addr: Mutex<Option<IpEndpoint>>,
}

pub struct UdpSocket {
    inner: Arc<UdpSocketInner>,
}

impl core::fmt::Debug for UdpSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmolTcpStream")
            .field("socket_handle", &self.inner.socket_handle)
            .field("port", &self.inner.port)
            .finish_non_exhaustive()
    }
}

impl UdpSocket {
    pub fn flags(&self) -> u32 {
        0
    }

    pub fn set_flags(&self, _flags: u32) {}

    pub fn addr(&self, peer: bool) -> SocketAddress {
        let mut core = ENGINE.core.lock().unwrap();
        let sock = core.get_mutable_udp_socket(self.inner.socket_handle);
        let ep = if peer { None } else { Some(sock.endpoint()) };
        let addr: Option<SocketAddress> = ep.map(|e| {
            let sock: SocketAddr = match e.addr {
                Some(IpAddress::Ipv4(address)) => (address, e.port).into(),
                Some(IpAddress::Ipv6(address)) => (address, e.port).into(),
                None => return SocketAddress::default(),
            };
            sock.into()
        });
        addr.unwrap_or_default()
    }

    pub fn waitpoint(&self, kind: wait_kind) -> Result<(Arc<AtomicU64>, u64), TwzError> {
        // See SmolTcpStream::waitpoint.
        ENGINE
            .core
            .lock()
            .unwrap()
            .refresh_waiter(self.inner.socket_handle);
        WAITERS.waitpoint(WaitKey::Sock(self.inner.socket_handle), kind)
    }

    pub fn down_waitpoint(&self, kind: wait_kind) -> Result<(Arc<AtomicU64>, u64), TwzError> {
        // See SmolTcpStream::down_waitpoint.
        ENGINE
            .core
            .lock()
            .unwrap()
            .refresh_waiter(self.inner.socket_handle);
        WAITERS.down_waitpoint(WaitKey::Sock(self.inner.socket_handle), kind)
    }

    pub fn can_write(&self) -> bool {
        let mut core = ENGINE.core.lock().unwrap();
        let sock = core.get_mutable_udp_socket(self.inner.socket_handle);
        sock.can_send()
    }

    pub fn can_read(&self) -> bool {
        let mut core = ENGINE.core.lock().unwrap();
        let sock = core.get_mutable_udp_socket(self.inner.socket_handle);
        udp_socket_ready(sock, self.inner.rx_shutdown.load(Ordering::SeqCst))
    }

    pub fn read_from(
        &self,
        buf: &mut [u8],
        flags: IoFlags,
        timeout: Option<Duration>,
    ) -> Result<(usize, Option<UdpMetadata>), Error> {
        let engine = &ENGINE;
        engine.blocking(flags.contains(IoFlags::NONBLOCKING), timeout, |core| {
            let socket = core.get_mutable_udp_socket(self.inner.socket_handle);
            if socket.can_recv() {
                // `can_recv()` answers "is a datagram queued", not "does it fit in `buf`" -- and
                // `recv_slice` dequeues *before* it checks the length, returning Truncated with
                // the datagram already consumed. Unwrapping that aborted the process and lost the
                // data, on nothing worse than a reader with a small buffer. POSIX truncates and
                // discards the remainder; `recv()` hands the payload back so the copy is bounded
                // here and cannot fail for size.
                //
                // ASYMMETRY, because it reads like an inconsistency and is not: `TcpStream::read`
                // unwraps `recv_slice` and is correct to. A stream read is partial-capable, so a
                // short buffer is merely a short read. A datagram is atomic, so the guard that
                // suffices for TCP does not suffice here -- in *either* direction; see
                // `write_to`, where `can_send()` likewise cannot promise the payload fits.
                // Auditing these four sites by pattern gives the right answer for the two TCP
                // ones and the wrong answer for the two UDP ones.
                let peek = flags.contains(IoFlags::PEEK);
                let res = if peek {
                    socket.peek().map(|(payload, meta)| (payload, *meta))
                } else {
                    socket.recv()
                };
                let r = match res {
                    Ok((payload, meta)) => {
                        let n_ok = UDP_RECV_OK.fetch_add(1, Ordering::Relaxed) + 1;
                        // Age of the last read-readiness rising edge at the moment the app's
                        // read succeeds: publication -> recv-return latency (wake + schedule +
                        // recv), as opposed to ingest -> publication. Approximate under
                        // concurrency (one global word), exact for the one-socket UDP bench.
                        {
                            use crate::runtime::file::kinds::socket::engine::{
                                READ_RISE_LAST_NS, RISE_CLOCK,
                            };
                            static SUM: core::sync::atomic::AtomicU64 =
                                core::sync::atomic::AtomicU64::new(0);
                            let rise = READ_RISE_LAST_NS.load(Ordering::Relaxed);
                            if rise != 0 {
                                let d = (RISE_CLOCK.get().as_nanos() as u64).saturating_sub(rise);
                                SUM.fetch_add(d, Ordering::Relaxed);
                                if n_ok.is_power_of_two() && twizzler_net::diag_enabled("net") {
                                    println!(
                                        "UDPRISE n={} avg_us={}",
                                        n_ok,
                                        SUM.load(Ordering::Relaxed) / n_ok / 1000
                                    );
                                }
                            }
                        }
                        let n = payload.len().min(buf.len());
                        buf[..n].copy_from_slice(&payload[..n]);
                        (n, Some(meta))
                    }
                    // can_recv() said there was one; treat losing the race as "nothing yet".
                    //
                    // This arm swallows the reason. Measured on the peer: 103 datagrams enqueued
                    // into this socket, 3 dequeued -- so if the error is real and recurring rather
                    // than a lost race, every counter downstream sees only WouldBlock and the
                    // datagrams are unreachable. Name it before discarding it.
                    Err(e) => {
                        let n = UDP_RECV_ERR.fetch_add(1, Ordering::Relaxed) + 1;
                        if n.is_power_of_two() {
                            tracing::warn!("UDPRECVERR n={} err={:?} (can_recv was true)", n, e);
                        }
                        return Err(ErrorKind::WouldBlock.into());
                    }
                };
                // This read may have taken the last queued datagram.
                core.refresh_waiter(self.inner.socket_handle);
                Ok(r)
            } else if udp_socket_ready(socket, self.inner.rx_shutdown.load(Ordering::SeqCst)) {
                self.inner.rx_shutdown.store(true, Ordering::SeqCst);
                Ok((0, None))
            } else {
                Err(ErrorKind::WouldBlock.into())
            }
        })
    }

    pub fn read(
        &self,
        buf: &mut [u8],
        flags: IoFlags,
        timeout: Option<Duration>,
    ) -> Result<usize, Error> {
        self.read_from(buf, flags, timeout).map(|x| x.0)
    }
}

impl UdpSocket {
    /* write():
     * parameters - reference to data to be written (represented as an array of u8)
     * result - number of bytes written upon success; error upon error.
     * writes given data to the connected socket.
     */
    pub fn write_to(
        &self,
        buf: &[u8],
        meta: UdpMetadata,
        flags: IoFlags,
        timeout: Option<Duration>,
    ) -> Result<(), Error> {
        ENGINE.blocking_egress(flags.contains(IoFlags::NONBLOCKING), timeout, |core| {
            let socket = core.get_mutable_udp_socket(self.inner.socket_handle);
            if socket.can_send() {
                // See the ASYMMETRY note in `read_from`: this is the send-side half of it.
                // `can_send()` answers "open, and able to send a packet at all" -- not "this
                // payload fits in what is left of the tx buffer". A send that does not fit
                // returns BufferFull, and unwrapping it killed the process: a tight send loop
                // fills the buffer, which is ordinary backpressure, not a fault. The contract of
                // this closure is to report WouldBlock so `blocking_inner` waits for the poll
                // thread to drain and retries (or hands a non-blocking caller EAGAIN), which is
                // exactly what the `else` arm below already does for the not-ready case.
                match socket.send_slice(buf, meta) {
                    Ok(()) => {
                        twizzler_net::UDP_SEND_ACCEPTED
                            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        // This write may have filled the transmit queue.
                        core.refresh_waiter(self.inner.socket_handle);
                        Ok(())
                    }
                    Err(smoltcp::socket::udp::SendError::BufferFull) => {
                        Err(ErrorKind::WouldBlock.into())
                    }
                    Err(smoltcp::socket::udp::SendError::Unaddressable) => {
                        Err(ErrorKind::AddrNotAvailable.into())
                    }
                }
            } else if !socket.is_open() {
                Err(ErrorKind::ConnectionReset.into())
            } else {
                Err(ErrorKind::WouldBlock.into())
            }
        })
    }

    pub fn write(
        &self,
        buf: &[u8],
        flags: IoFlags,
        timeout: Option<Duration>,
    ) -> Result<(), Error> {
        let target = *self.inner.connect_addr.lock().unwrap();
        let meta = match target {
            Some(addr) => UdpMetadata::from(addr),
            None => return Err(ErrorKind::NotConnected.into()),
        };
        self.write_to(buf, meta, flags, timeout)
    }

    pub fn flush(&self) -> Result<(), Error> {
        Ok(())
    }
}

impl UdpSocket {
    pub fn connect<A: ToSocketAddrs>(&self, addr: A) -> Result<(), Error> {
        *self.inner.connect_addr.lock().unwrap() =
            Some(addr.to_socket_addrs()?.next().unwrap().into());
        Ok(())
    }

    pub fn bind_ephemeral(addr: SocketAddr) -> Result<Self, Error> {
        let mut sock = {
            SmolUdpSocket::new(
                PacketBuffer::new(vec![PacketMetadata::EMPTY; 1024], vec![0; RX_BUF_SIZE]),
                PacketBuffer::new(vec![PacketMetadata::EMPTY; 1024], vec![0; TX_BUF_SIZE]),
            )
        };

        let port = ENGINE.get_ephemeral_port().ok_or(ErrorKind::ResourceBusy)?;

        let addr = ENGINE
            .with_iface_for(addr, |iface| iface.ip_addrs()[0])
            .unwrap();
        if let Err(e) = sock.bind((addr.address(), port)) {
            ENGINE.return_port(port);
            return Err(Error::new(
                ErrorKind::AddrNotAvailable,
                format!("failed to bind to ephemeral port: {e}"),
            ));
        }
        if !sock.endpoint().is_specified() {
            return Err(Error::new(
                ErrorKind::AddrNotAvailable,
                "address not available",
            ));
        }
        let port = sock.endpoint().port;
        let socket_handle = ENGINE.add_udp_socket(sock);
        Ok(Self {
            inner: Arc::new(UdpSocketInner {
                socket_handle,
                port,
                is_ephemeral_port: true,
                rx_shutdown: AtomicBool::new(false),
                connect_addr: Mutex::new(None),
            }),
        })
    }

    pub fn bind<A: ToSocketAddrs>(addr: A) -> Result<Self, Error> {
        let mut sock = {
            SmolUdpSocket::new(
                PacketBuffer::new(vec![PacketMetadata::EMPTY; 1024], vec![0; RX_BUF_SIZE]),
                PacketBuffer::new(vec![PacketMetadata::EMPTY; 1024], vec![0; TX_BUF_SIZE]),
            )
        };
        let mut ephem = false;
        for addr in addr.to_socket_addrs()? {
            let (addr, mut port) = (addr.ip(), addr.port());
            ephem = port == 0;
            if ephem {
                port = ENGINE.get_ephemeral_port().ok_or(ErrorKind::ResourceBusy)?;
            } else {
                port = ENGINE
                    .allocate_port(Some(port))
                    .ok_or(ErrorKind::ResourceBusy)?;
            }
            // A wildcard address must bind the port alone. `(addr, port)` goes through
            // `From<(T, u16)>`, which yields `IpListenEndpoint { addr: Some(0.0.0.0) }` rather
            // than `None`, and smoltcp then reads that literally in both directions: `accepts()`
            // rejects every datagram not addressed to 0.0.0.0, and dispatch uses 0.0.0.0 as the
            // packet's *source* address. So a wildcard-bound socket could neither receive nor
            // usefully send.
            let bound = if addr.is_unspecified() {
                sock.bind(port).is_ok()
            } else {
                sock.bind((addr, port)).is_ok()
            };
            if bound {
                break;
            }
            if ephem {
                ENGINE.return_port(port);
            }
        }
        // Not `is_specified()`: that requires an address, which a wildcard bind legitimately does
        // not have. The port is what has to be settled.
        if sock.endpoint().port == 0 {
            return Err(Error::new(
                ErrorKind::AddrNotAvailable,
                "address not available",
            ));
        }
        let port = sock.endpoint().port;
        let socket_handle = ENGINE.add_udp_socket(sock);
        Ok(Self {
            inner: Arc::new(UdpSocketInner {
                socket_handle,
                port,
                is_ephemeral_port: ephem,
                rx_shutdown: AtomicBool::new(false),
                connect_addr: Mutex::new(None),
            }),
        })
    }

    pub fn shutdown(&self, how: Shutdown) -> Result<(), Error> {
        // specifies shutdown of read, write, or both with enum Shutdown
        let engine = &ENGINE;
        let mut core = engine.core.lock().unwrap(); // acquire mutex
        let socket = core.get_mutable_udp_socket(self.inner.socket_handle);
        tracing::debug!("socket {} shutdown: {:?}", self.inner.socket_handle, how,);
        if !socket.is_open() {
            // if already closed, exit early
            return Ok(());
        }
        match how {
            Shutdown::Read => {
                self.inner.rx_shutdown.store(true, Ordering::SeqCst);
                return Ok(());
            }
            Shutdown::Write => {
                socket.close();
                drop(core);
                super::engine::wake_after_close();
                return Ok(());
            }
            Shutdown::Both => {
                socket.close();
                self.inner.rx_shutdown.store(true, Ordering::SeqCst);
                drop(core);
                super::engine::wake_after_close();
                return Ok(());
            }
        }
    }
}

impl Drop for UdpSocketInner {
    fn drop(&mut self) {
        ENGINE.track(
            self.socket_handle,
            self.port,
            self.is_ephemeral_port,
            SockKind::Udp,
        );
    }
}

pub fn dns(query: &str) -> Result<Vec<SocketAddr>, Error> {
    let (name, port) = query.rsplit_once(":").ok_or(ErrorKind::InvalidInput)?;
    let port = port.parse::<u16>().map_err(|_| ErrorKind::InvalidInput)?;
    let mut q = vec![];
    q.extend((0..16).map(|_| None));
    let mut socket = DnsSocket::new(
        &[IpAddress::from_str("8.8.8.8").map_err(|_| ErrorKind::InvalidInput)?],
        q,
    );
    let mut core = ENGINE.core.lock().unwrap();
    let iface = core.iface_for_dns().ok_or(ErrorKind::Unsupported)?;
    let qh = match socket.start_query(iface.context(), name, smoltcp::wire::DnsQueryType::A) {
        Ok(qh) => qh,
        Err(e) => match e {
            smoltcp::socket::dns::StartQueryError::NoFreeSlot => Err(ErrorKind::OutOfMemory),
            _ => Err(ErrorKind::InvalidInput),
        }?,
    };
    let handle = core.add_dns_socket(socket);
    drop(core);

    let res = ENGINE.blocking(false, None, |core| {
        let socket = core.get_mutable_dns_socket(handle);
        let res = socket.get_query_result(qh);
        match res {
            Err(GetQueryResultError::Pending) => Err(ErrorKind::WouldBlock.into()),
            Err(GetQueryResultError::Failed) => Err(ErrorKind::AddrNotAvailable.into()),
            Ok(v) => Ok(v),
        }
    });
    let mut core = ENGINE.core.lock().unwrap();
    core.release_socket(handle);
    drop(core);
    let res = res?;
    Ok(res.into_iter().map(|a| (a, port).into()).collect())
}
