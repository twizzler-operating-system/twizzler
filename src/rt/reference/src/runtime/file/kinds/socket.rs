pub(crate) mod engine;
mod smoltcp;

use std::{
    net::{SocketAddr, ToSocketAddrs},
    os::raw::c_void,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
    time::Duration,
};

use libc::S_IFSOCK;
use secgate::TwzError;
pub use smoltcp::{dns, SmolTcpListener, SmolTcpStream};
use twizzler_abi::syscall::{ThreadSyncFlags, ThreadSyncOp, ThreadSyncReference, ThreadSyncSleep};
use twizzler_rt_abi::{
    bindings::{
        option_duration, wait_kind, IO_REGISTER_ADDR, IO_REGISTER_BACKLOG, IO_REGISTER_PEER,
        IO_REGISTER_READTIMEOUT,
        IO_REGISTER_SOCKET_FLAGS, IO_REGISTER_WRITETIMEOUT, WAIT_READ, WAIT_WRITE,
    },
    fd::{FdFlags, SocketAddress},
    io::IoFlags,
    Result,
};

use crate::runtime::file::{kinds::socket::smoltcp::UdpSocket, Fd, WaitpointResult};

pub struct SocketKind {
    sock: Sock,
    /// Timeouts of blocking calls in nanoseconds, 0 for none: reads and accepts, then writes and
    /// connects.
    timeouts: [AtomicU64; 2],
}

enum Sock {
    TcpStream(Arc<SmolTcpStream>),
    TcpListener(Arc<SmolTcpListener>),
    UdpSocket(OnceLock<Arc<UdpSocket>>),
}

impl From<Sock> for SocketKind {
    fn from(sock: Sock) -> Self {
        Self {
            sock,
            timeouts: Default::default(),
        }
    }
}

impl SocketKind {
    fn timeout(&self, write: bool) -> Option<Duration> {
        match self.timeouts[write as usize].load(Ordering::Relaxed) {
            0 => None,
            nanos => Some(Duration::from_nanos(nanos)),
        }
    }

    /// A socket with no endpoint yet; only its registers mean anything until it is bound or
    /// connected.
    pub fn unbound() -> Self {
        Sock::UdpSocket(OnceLock::new()).into()
    }

    /// `sock` with the timeouts of `prior`, the unbound socket it takes the place of.
    fn replacing(prior: Option<&SocketKind>, sock: Sock) -> Self {
        let timeouts = [false, true]
            .map(|write| prior.and_then(|p| p.timeout(write)))
            .map(|t| AtomicU64::new(t.map_or(0, |t| t.as_nanos() as u64)));
        Self { sock, timeouts }
    }

    fn get_endpoint_addr(&self, peer: bool) -> Result<SocketAddress> {
        match &self.sock {
            Sock::TcpStream(smol_tcp_stream) => Ok(smol_tcp_stream.addr(peer)),
            Sock::TcpListener(smol_tcp_listener) => Ok(smol_tcp_listener.addr(peer)),
            Sock::UdpSocket(udp_socket) => Ok(udp_socket
                .get()
                .ok_or(TwzError::INVALID_ARGUMENT)?
                .addr(peer)),
        }
    }

    fn get_socket_flags(&self) -> Result<u32> {
        match &self.sock {
            Sock::TcpStream(smol_tcp_stream) => Ok(smol_tcp_stream.flags()),
            Sock::TcpListener(smol_tcp_listener) => Ok(smol_tcp_listener.flags()),
            Sock::UdpSocket(udp_socket) => {
                Ok(udp_socket.get().ok_or(TwzError::INVALID_ARGUMENT)?.flags())
            }
        }
    }

    fn set_socket_flags(&self, flags: u32) -> Result<()> {
        match &self.sock {
            Sock::TcpStream(smol_tcp_stream) => Ok(smol_tcp_stream.set_flags(flags)),
            Sock::TcpListener(smol_tcp_listener) => Ok(smol_tcp_listener.set_flags(flags)),
            Sock::UdpSocket(udp_socket) => Ok(udp_socket
                .get()
                .ok_or(TwzError::INVALID_ARGUMENT)?
                .set_flags(flags)),
        }
    }

    pub fn bind<A: ToSocketAddrs>(addr: A, prior: Option<&SocketKind>) -> Result<Self> {
        tracing::debug!(
            "Binding TCP socket to address {:?}",
            addr.to_socket_addrs().map(|mut x| x.next())
        );
        SmolTcpListener::bind(addr)
            .map(|listener| Self::replacing(prior, Sock::TcpListener(Arc::new(listener))))
            .map_err(Into::into)
    }

    pub fn udp_bind<A: ToSocketAddrs>(addr: A, prior: Option<&SocketKind>) -> Result<Self> {
        UdpSocket::bind(addr)
            .map(|sock| Self::replacing(prior, Sock::UdpSocket(OnceLock::from(Arc::new(sock)))))
            .map_err(Into::into)
    }

    pub fn accept(&self, flags: IoFlags) -> Result<Self> {
        tracing::debug!("Accepting on socket");
        let r = match &self.sock {
            Sock::TcpListener(listener) => listener
                .accept(flags, self.timeout(false))
                .map(|stream| Sock::TcpStream(Arc::new(stream.0)).into())
                .map_err(Into::into),
            _ => Err(TwzError::NOT_SUPPORTED),
        };
        r
    }

    pub fn udp_connect<A: ToSocketAddrs>(&self, addr: A) -> Result<()> {
        match &self.sock {
            Sock::UdpSocket(udp_socket) => Ok(udp_socket
                .get()
                .ok_or(TwzError::INVALID_ARGUMENT)?
                .connect(addr)?),
            _ => panic!("invalid socket type"),
        }
    }

    /// Connect a stream, within the write timeout of `prior` if it has one.
    pub fn connect<A: ToSocketAddrs>(addr: A, prior: Option<&SocketKind>) -> Result<Self> {
        tracing::info!(
            "Connecting to socket at address {:?}",
            addr.to_socket_addrs().map(|mut x| x.next())
        );
        let timeout = prior.and_then(|p| p.timeout(true));
        SmolTcpStream::connect(IoFlags::empty(), addr, timeout)
            .map(|stream| Self::replacing(prior, Sock::TcpStream(Arc::new(stream))))
            .map_err(Into::into)
    }

    pub fn is_ready(&self, kind: wait_kind) -> bool {
        match kind {
            x if x == WAIT_READ => match &self.sock {
                Sock::TcpStream(smol_tcp_stream) => smol_tcp_stream.can_read(),
                Sock::TcpListener(smol_tcp_listener) => smol_tcp_listener.can_read(),
                Sock::UdpSocket(udp_socket) => udp_socket.get().map_or(false, |s| s.can_read()),
            },
            x if x == WAIT_WRITE => match &self.sock {
                Sock::TcpStream(smol_tcp_stream) => smol_tcp_stream.can_write(),
                Sock::TcpListener(smol_tcp_listener) => smol_tcp_listener.can_write(),
                Sock::UdpSocket(udp_socket) => udp_socket.get().map_or(false, |s| s.can_write()),
            },
            _ => false,
        }
    }
}

impl Fd for SocketKind {
    fn read(
        &self,
        buf: &mut [u8],
        flags: IoFlags,
        _offset: Option<u64>,
        ep: Option<&mut twizzler_rt_abi::io::Endpoint>,
    ) -> Result<usize> {
        if let Some(ep) = ep {
            match &self.sock {
                Sock::UdpSocket(stream) => {
                    let val = stream.get().ok_or(TwzError::INVALID_ARGUMENT)?.read_from(
                        buf,
                        flags,
                        self.timeout(false),
                    )?;
                    if let Some(addr) = val.1.map(|x| x.endpoint) {
                        let sa = SocketAddr::from((addr.addr, addr.port));
                        let sa = twizzler_rt_abi::fd::SocketAddress::from(sa);
                        *ep = sa.into();
                    }
                    Ok(val.0)
                }
                _ => Err(TwzError::NOT_SUPPORTED),
            }
        } else {
            match &self.sock {
                Sock::TcpStream(stream) => stream
                    .read(buf, flags, self.timeout(false))
                    .map_err(Into::into),
                Sock::UdpSocket(stream) => stream
                    .get()
                    .ok_or(TwzError::INVALID_ARGUMENT)?
                    .read(buf, flags, self.timeout(false))
                    .map_err(Into::into),
                _ => Err(TwzError::NOT_SUPPORTED),
            }
        }
    }

    fn write(
        &self,
        buf: &[u8],
        flags: IoFlags,
        _offset: Option<u64>,
        to: Option<&twizzler_rt_abi::io::Endpoint>,
    ) -> Result<usize> {
        if let Some(to) = to {
            let sa = twizzler_rt_abi::fd::SocketAddress::try_from(*to)?;
            let sa = SocketAddr::from(sa);
            match &self.sock {
                Sock::UdpSocket(stream) => {
                    let stream = stream.get_or_try_init(|| {
                        Ok::<_, std::io::Error>(Arc::new(UdpSocket::bind_ephemeral(sa)?))
                    })?;
                    stream.write_to(buf, sa.into(), flags, self.timeout(true))?;
                    Ok(buf.len())
                }
                _ => Err(TwzError::NOT_SUPPORTED),
            }
        } else {
            match &self.sock {
                Sock::TcpStream(stream) => stream
                    .write(buf, flags, self.timeout(true))
                    .map_err(Into::into),
                Sock::UdpSocket(stream) => stream
                    .get()
                    .ok_or(TwzError::INVALID_ARGUMENT)?
                    .write(buf, flags, self.timeout(true))
                    .map(|_| buf.len())
                    .map_err(Into::into),
                _ => Err(TwzError::NOT_SUPPORTED),
            }
        }
    }

    fn stat(&self) -> Result<twizzler_rt_abi::fd::FdInfo> {
        Ok(twizzler_rt_abi::fd::FdInfo {
            kind: twizzler_rt_abi::fd::FdKind::Socket.into(),
            size: 0,
            flags: FdFlags::empty(),
            id: 0,
            created: Duration::ZERO,
            accessed: Duration::ZERO,
            modified: Duration::ZERO,
            unix_mode: S_IFSOCK | 0o777,
            nlink: 1,
        })
    }

    fn seek(&self, _pos: std::io::SeekFrom) -> Result<usize> {
        Ok(0)
    }

    fn flush(&self) -> Result<()> {
        match &self.sock {
            Sock::TcpStream(stream) => stream.flush().map_err(Into::into),
            Sock::UdpSocket(stream) => stream
                .get()
                .ok_or(TwzError::INVALID_ARGUMENT)?
                .flush()
                .map_err(Into::into),
            _ => Ok(()),
        }
    }

    fn fd_cmd(&self, _cmd: u32, _arg: *const u8, _ret: *mut u8) -> Result<()> {
        Ok(())
    }

    fn set_config(&self, reg: u32, val: *const c_void, val_len: usize) -> Result<()> {
        fn read_data<T>(ptr: *const c_void, val_len: usize) -> Result<T> {
            if val_len < size_of::<T>() || ptr.is_null() {
                return Err(TwzError::INVALID_ARGUMENT);
            }
            Ok(unsafe { ptr.cast::<T>().read() })
        }

        match reg {
            x if x == IO_REGISTER_SOCKET_FLAGS => self.set_socket_flags(read_data(val, val_len)?),
            x if x == IO_REGISTER_BACKLOG => match &self.sock {
                Sock::TcpListener(listener) => {
                    listener.set_backlog(read_data::<u32>(val, val_len)? as usize);
                    Ok(())
                }
                _ => Err(TwzError::INVALID_ARGUMENT),
            },
            x if x == IO_REGISTER_READTIMEOUT || x == IO_REGISTER_WRITETIMEOUT => {
                // Rust's std writes milliseconds as a u64, the C library an option_duration.
                let dur = if val_len == size_of::<u64>() {
                    Duration::from_millis(read_data(val, val_len)?)
                } else {
                    let dur: option_duration = read_data(val, val_len)?;
                    if dur.is_some != 0 {
                        dur.dur.into()
                    } else {
                        Duration::ZERO
                    }
                };
                self.timeouts[(x == IO_REGISTER_WRITETIMEOUT) as usize]
                    .store(dur.as_nanos() as u64, Ordering::Relaxed);
                Ok(())
            }

            _ => Err(TwzError::INVALID_ARGUMENT),
        }
    }

    fn get_config(&self, reg: u32, val: *mut c_void, val_len: usize) -> Result<()> {
        let bytes = unsafe { std::slice::from_raw_parts_mut(val as *mut u8, val_len) };
        bytes.fill(0);

        fn write_data<T>(data: T, ptr: *mut c_void, val_len: usize) -> Result<()> {
            if val_len < size_of::<T>() || ptr.is_null() {
                return Err(TwzError::INVALID_ARGUMENT);
            }
            Ok(unsafe { ptr.cast::<T>().write(data) })
        }

        match reg {
            x if x == IO_REGISTER_ADDR => write_data(self.get_endpoint_addr(false)?, val, val_len),
            x if x == IO_REGISTER_PEER => write_data(self.get_endpoint_addr(true)?, val, val_len),
            x if x == IO_REGISTER_SOCKET_FLAGS => {
                write_data(self.get_socket_flags()?, val, val_len)
            }
            x if x == IO_REGISTER_READTIMEOUT || x == IO_REGISTER_WRITETIMEOUT => {
                let dur = self.timeout(x == IO_REGISTER_WRITETIMEOUT);
                if val_len == size_of::<u64>() {
                    write_data(dur.map_or(0, |d| d.as_millis() as u64), val, val_len)
                } else {
                    write_data(option_duration::from(dur), val, val_len)
                }
            }

            _ => Ok(()),
        }
    }

    fn waitpoint(&self, kind: wait_kind) -> Result<WaitpointResult> {
        let (arc, value): (Arc<AtomicU64>, u64) = match &self.sock {
            Sock::TcpStream(smol_tcp_stream) => smol_tcp_stream.waitpoint(kind)?,
            Sock::TcpListener(smol_tcp_listener) => smol_tcp_listener.waitpoint(kind)?,
            Sock::UdpSocket(udp_socket) => udp_socket
                .get()
                .ok_or(TwzError::INVALID_ARGUMENT)?
                .waitpoint(kind)?,
        };
        Ok(WaitpointResult {
            sleep: ThreadSyncSleep {
                reference: ThreadSyncReference::Virtual(Arc::as_ptr(&arc)),
                value,
                op: ThreadSyncOp::Equal,
                flags: ThreadSyncFlags::empty(),
            },
            ready: self.is_ready(kind),
            keepalive: Some(arc),
        })
    }

    fn waitpoint_not_ready(&self, kind: wait_kind) -> Result<WaitpointResult> {
        let (arc, value): (Arc<AtomicU64>, u64) = match &self.sock {
            Sock::TcpStream(smol_tcp_stream) => smol_tcp_stream.down_waitpoint(kind)?,
            Sock::TcpListener(smol_tcp_listener) => smol_tcp_listener.down_waitpoint(kind)?,
            Sock::UdpSocket(udp_socket) => udp_socket
                .get()
                .ok_or(TwzError::INVALID_ARGUMENT)?
                .down_waitpoint(kind)?,
        };
        Ok(WaitpointResult {
            sleep: ThreadSyncSleep {
                reference: ThreadSyncReference::Virtual(Arc::as_ptr(&arc)),
                value,
                op: ThreadSyncOp::Equal,
                flags: ThreadSyncFlags::empty(),
            },
            ready: false,
            keepalive: Some(arc),
        })
    }

    fn shutdown(&self, sh: std::net::Shutdown) -> Result<()> {
        match &self.sock {
            Sock::TcpStream(stream) => stream.shutdown(sh).map_err(Into::into),
            Sock::UdpSocket(stream) => stream
                .get()
                .ok_or(TwzError::INVALID_ARGUMENT)?
                .shutdown(sh)
                .map_err(Into::into),
            _ => Err(TwzError::NOT_SUPPORTED),
        }
    }

    fn as_socket(&self) -> Option<&SocketKind> {
        Some(self)
    }
}
