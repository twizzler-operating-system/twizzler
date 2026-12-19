use std::{
    cell::RefCell,
    sync::{atomic::AtomicU64, Arc},
};

use secgate::TwzError;
use twizzler_abi::syscall::{sys_thread_sync, ThreadSync};
use twizzler_rt_abi::bindings::{wait_kind, WAIT_READ, WAIT_WRITE};

use crate::runtime::{file::get_fd_slots, ReferenceRuntime};

/// The buffers one `poll` call fills, reused across calls on the same thread.
///
/// Same reasoning as `kqueue`'s `KeventScratch`: an event loop calls `poll` at the frequency of
/// the workload, and these are the same three vectors every time. Emptied on release so an idle
/// thread holds no `keepalive` `Arc`s from a call that already returned.
#[derive(Default)]
struct PollScratch {
    wps: Vec<ThreadSync>,
    info: Vec<(usize, wait_kind)>,
    keepalives: Vec<Option<Arc<AtomicU64>>>,
}

impl PollScratch {
    fn clear(&mut self) {
        self.wps.clear();
        self.info.clear();
        self.keepalives.clear();
    }
}

thread_local! {
    static POLL_SCRATCH: RefCell<PollScratch> = RefCell::new(PollScratch::default());
}

struct ScratchGuard(Option<PollScratch>);

impl ScratchGuard {
    fn take() -> Self {
        let mut s = POLL_SCRATCH.with(|c| core::mem::take(&mut *c.borrow_mut()));
        s.clear();
        Self(Some(s))
    }

    fn get(&mut self) -> &mut PollScratch {
        // Unwrap-Ok: only `drop` takes the value, and that is the end of this guard's life.
        self.0.as_mut().unwrap()
    }
}

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        if let Some(mut s) = self.0.take() {
            s.clear();
            POLL_SCRATCH.with(|c| *c.borrow_mut() = s);
        }
    }
}

pub struct PollState<'a> {
    pub timeout: Option<std::time::Duration>,
    pub fds: &'a mut [twizzler_rt_abi::bindings::pollfd],
    pub wps: &'a mut Vec<ThreadSync>,
    pub info: &'a mut Vec<(usize, wait_kind)>,
    pub ready: usize,
    // Held alive for as long as `wps` may still be read -- see WaitpointResult::keepalive. Never
    // read itself, only appended to, hence `allow(dead_code)`.
    #[allow(dead_code)]
    pub keepalives: &'a mut Vec<Option<Arc<AtomicU64>>>,
}

fn events_to_wait_kind_iter(events: libc::c_short) -> impl Iterator<Item = wait_kind> {
    let mut events = events;
    std::iter::from_fn(move || {
        if events == 0 {
            None
        } else {
            if events & libc::POLLIN != 0 {
                events &= !libc::POLLIN;
                Some(WAIT_READ)
            } else if events & libc::POLLOUT != 0 {
                events &= !libc::POLLOUT;
                Some(WAIT_WRITE)
            } else {
                // We ignore other event types for now
                events = 0;
                None
            }
        }
    })
}

fn wait_kind_to_poll_revents(kind: wait_kind) -> libc::c_short {
    if kind == WAIT_READ {
        libc::POLLIN
    } else if kind == WAIT_WRITE {
        libc::POLLOUT
    } else {
        0
    }
}

impl<'a> PollState<'a> {
    pub fn new(
        fds: &'a mut [twizzler_rt_abi::bindings::pollfd],
        timeout: Option<std::time::Duration>,
        wps: &'a mut Vec<ThreadSync>,
        info: &'a mut Vec<(usize, wait_kind)>,
        keepalives: &'a mut Vec<Option<Arc<AtomicU64>>>,
    ) -> Result<Self, TwzError> {
        let slots = get_fd_slots().read().unwrap();
        let mut ready = 0;
        fds.iter_mut().enumerate().try_for_each(|(idx, fd)| {
            // Borrowed: `slots` is held for this whole loop either way, so cloning the
            // descriptor only bumped four `Arc`s per fd to reach `.file`.
            let file_desc = slots.get(fd.fd as usize).ok_or(TwzError::BAD_HANDLE)?;
            tracing::debug!("PollState::new: fd={}, events={:#x}", fd.fd, fd.events,);
            fd.revents = 0;
            for wk in events_to_wait_kind_iter(fd.events) {
                if let Some(wp) = file_desc.file.waitpoint(wk).ok() {
                    if wp.ready || wp.sleep.ready() {
                        if fd.revents == 0 {
                            ready += 1;
                        }
                        fd.revents |= wait_kind_to_poll_revents(wk);
                    } else {
                        wps.push(ThreadSync::new_sleep(wp.sleep));
                        info.push((idx, wk));
                        keepalives.push(wp.keepalive);
                    }
                }
            }
            Ok::<_, TwzError>(())
        })?;

        Ok(Self {
            timeout,
            fds,
            wps,
            ready,
            info,
            keepalives,
        })
    }

    fn wait(&mut self) -> Result<usize, TwzError> {
        tracing::debug!("PollState::wait: initial ready={}", self.ready,);
        // A zero timeout is a readiness check: the kernel would block and wake on the timer.
        if self.ready > 0 || self.timeout.is_some_and(|t| t.is_zero()) {
            return Ok(self.ready);
        }
        let r = sys_thread_sync(self.wps.as_mut_slice(), self.timeout);
        tracing::debug!("PollState::wait: sys_thread_sync returned {:?}", r);
        match r {
            Ok(_) => {}
            Err(TwzError::TIMED_OUT) => {}
            Err(e) => return Err(e),
        }

        for (wp, (idx, wk)) in self.wps.iter().zip(self.info.iter()) {
            if wp.ready() {
                if self.fds[*idx].revents == 0 {
                    self.ready += 1;
                }
                self.fds[*idx].revents |= wait_kind_to_poll_revents(*wk);
            }
        }
        tracing::debug!("PollState::wait: final ready={}", self.ready,);

        Ok(self.ready)
    }
}

impl ReferenceRuntime {
    pub fn poll(
        &self,
        fds: &mut [twizzler_rt_abi::bindings::pollfd],
        timeout: Option<std::time::Duration>,
    ) -> Result<usize, TwzError> {
        self.ppoll(fds, timeout, std::ptr::null())
    }

    pub fn ppoll(
        &self,
        fds: &mut [twizzler_rt_abi::bindings::pollfd],
        timeout: Option<std::time::Duration>,
        _sigmask: *const libc::sigset_t,
    ) -> Result<usize, TwzError> {
        let mut guard = ScratchGuard::take();
        let PollScratch {
            wps,
            info,
            keepalives,
        } = guard.get();
        let mut ps = PollState::new(fds, timeout, wps, info, keepalives)?;
        ps.wait()
    }
}
