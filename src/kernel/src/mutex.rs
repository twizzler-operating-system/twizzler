//! Implementation of a mutex that sleeps threads when there is contention.
//!
//! When a mutex's lock function is called, it first tries to wait a bit to see if the mutex frees
//! up, after which it will put the calling thread to sleep. When the current owner of the mutex
//! calls the unlock function, a sleeping thread is chosen and rescheduled.
//!
//! *NOTE*: Because mutexes may sleep threads, mutexes may not be used in critical contexts, such as
//! critical sections or interrupt context.
//!
//! Mutexes interact with the scheduler to perform priority forwarding so that if a high priority
//! thread comes in and sleeps on a mutex owned by a lower priority thread, that lower priority
//! thread will temporarily run with the priority of the thread that just called lock(). In general,
//! a thread that holds a mutex will run with the highest of the priorities of all threads sleeping
//! on that mutex.
//!
//! Uncontended acquire and release take a fast path: one CAS on a lock word holding the owning
//! thread's pointer, touching neither the queue spinlock nor the interrupt state. The first
//! contender converts the word to [`LOCKED_SLOW`] under the queue lock and imports the owner into
//! the queue, after which that owner's release must come through the queue lock too -- so a
//! sleeping waiter or a pending handoff can never be bypassed by the bare CAS. One visible
//! consequence: priority donation to an owner begins at first contention rather than at
//! acquisition, since an uncontended fast-mode owner is anonymous until a waiter converts it.
//!
//! Donation has two arms. A waiter of a higher class lends its priority (inheritance). A waiter
//! of the owner's own class lifts the owner to the top of that class instead: within a class,
//! values differ by the cache-miss penalty and by user choice, so "one step above the owner"
//! could leave a penalised holder still below an unpenalised peer running on its cpu -- which
//! is how a page-table-lock holder pinned behind a spinner stalled every waiter at tick cadence
//! while nothing could preempt for it. The ceiling holds only until release, so a peer waits at
//! most one critical section.

use alloc::sync::Arc;
use core::{
    cell::UnsafeCell,
    panic::Location,
    sync::atomic::{AtomicPtr, AtomicUsize, Ordering},
    time::Duration,
};

use intrusive_collections::{LinkedList, intrusive_adapter};
use twizzler_abi::{syscall::LockStats, thread::ExecutionState};

use crate::{
    idcounter::StableId,
    instant::Instant,
    once::Once,
    processor::{mp::all_processors, sched::schedule_thread},
    spinlock::Spinlock,
    syscall::sync::finish_blocking,
    thread::{Thread, ThreadRef, current_thread_ref, locktrack, priority::Priority},
    time::TimeStatCollector,
};

/// Iterations between repeats of the stuck-wait report. The first fires at 1000; after that a
/// sleeping waiter loops once per wakeup while an idle thread spins continuously, so this is sized
/// for the spinner to report on the order of seconds rather than flood.
const PAUSE_REPORT_EVERY: usize = 5_000_000;

/// Minimum wall-clock gap between repeats, which is what actually bounds the rate for a sleeping
/// waiter -- see the `is_spinner` comment in `lock`.
const PAUSE_REPORT_AFTER: Duration = Duration::from_secs(2);

/// Report an unresolved wait *from the waiter*, which is the one thread guaranteed to still be
/// running when it matters.
///
/// The owner's own wait edge is the part nothing else records. Every stuck-mutex transcript so far
/// has named an owner and nothing whatsoever about it, which is exactly one edge short of a cycle.
///
/// Never block: this runs inside `lock`'s wait loop, where anything that can block wedges the cpu
/// with interrupts masked.
fn report_stuck_owner(caller: &Location<'static>, iters: usize, owner: &ThreadRef) {
    // 0 for "no current thread": `IdCounter` asserts ids are non-zero, so it cannot collide.
    let waiter = current_thread_ref().map(|t| t.id()).unwrap_or(0);
    let this_cpu = locktrack::diag::this_cpu();
    // `ExecutionState::Running` covers both on-cpu and merely-runnable, and for a lock that is
    // never released those are entirely different bugs: a runnable owner is not being scheduled
    // (a spinner with interrupts masked cannot take a tick to reschedule), an on-cpu one is
    // looping inside its critical section.
    let on_cpu = if owner.is_active_running() {
        "on-cpu"
    } else {
        "runnable/off-cpu"
    };
    // Run queues are per-cpu, so a runnable owner queued on *this* cpu cannot be rescheduled by any
    // other: this loop spins with interrupts masked, so the cpu it is on takes no tick and reaches
    // neither `schedule()` nor `requeue_all()`. `rq == this cpu` is that wedge, stated outright
    // rather than inferred from `runnable/off-cpu`.
    let rq = owner.sched.current_cpu_rq().map(|c| c as i64).unwrap_or(-1);
    // Set by `lock` itself, not by the tracker, so it survives a dropped intent record. Disagreeing
    // with the tracker edge below means the tracker is lying about this owner, not that the owner
    // is running freely -- which is the one way "not waiting on a mutex" can hide a cycle.
    let mutex_wait = owner.get_mutex_wait();
    // Read after the flag, per `set_mutex_wait`'s store order.
    let waiting_at = owner.mutex_wait_at();
    // One console write, so a second cpu reporting concurrently cannot split this line in half.
    macro_rules! stall {
        ($edge:literal $(, $arg:expr)* $(,)?) => {
            emerglogln!(
                concat!(
                    "mutex stall: t{} (cpu {}) waited {} at {}; owner t{} ({:?}, {}, rq {}, ",
                    "idle {}, mutex_wait {}) ",
                    $edge,
                ),
                waiter,
                this_cpu,
                iters,
                caller,
                owner.id(),
                owner.get_state(),
                on_cpu,
                rq,
                owner.is_idle_thread(),
                mutex_wait,
                $($arg,)*
            )
        };
    }
    // An idle-thread owner cannot be reported like any other: `do_schedule` never reinserts an idle
    // thread on a run queue (`rq -1` is its normal state), so it resumes only when its own cpu next
    // finds nothing else to run. Whether that ever happens is a property of *that cpu*, and nothing
    // in the line above says which cpu it is or what it is doing.
    //
    // All of this reads plain atomics -- `is_idle`, the run-queue flags/load word, and the free-
    // running stat counters -- so it honours the wait loop's "nothing that takes another lock"
    // rule. The reports repeat, so successive snapshots are a time series: a `switches` count that
    // climbs says the owner's cpu is churning through work and simply never reaching its idle
    // thread; one that stands still says the cpu is stuck somewhere of its own.
    if owner.is_idle_thread() {
        let owner_cpu = all_processors()
            .iter()
            .flatten()
            .find(|p| {
                p.idle_thread
                    .poll()
                    .is_some_and(|idle| idle.objid() == owner.objid())
            })
            .map(|p| p.id as i64)
            .unwrap_or(-1);
        emerglogln!(
            "mutex stall:   owner t{} is the idle thread of cpu {}",
            owner.id(),
            owner_cpu
        );
        for p in all_processors().iter().flatten() {
            emerglogln!(
                "mutex stall:   cpu {}{}: idle {} rq_empty {} load {} switches {} steals {} preempts {} hardticks {}",
                p.id,
                if p.id as i64 == owner_cpu {
                    " (owner)"
                } else {
                    ""
                },
                p.is_idle(),
                p.rq_is_empty(),
                p.current_load(),
                p.stats.switches.load(Ordering::Relaxed),
                p.stats.steals.load(Ordering::Relaxed),
                p.stats.preempts.load(Ordering::Relaxed),
                p.stats.hardticks.load(Ordering::Relaxed),
            );
        }
    }
    // `mutex_wait_at` is set by `lock` itself, so it names the site the owner is waiting at but
    // not the holder; the chain may continue past a point this report cannot name.
    match waiting_at {
        Some(at) => stall!("is itself waiting for a mutex at {}, holder unknown", at),
        None if mutex_wait => stall!(
            "is in a mutex wait with no site recorded -- edge unknown, chain is longer than shown",
        ),
        None => stall!("is not waiting on a mutex"),
    }
}

struct SleepQueue {
    queue: LinkedList<MutexLinkAdapter>,
    pri: Option<Priority>,
    owner: Option<ThreadRef>,
    /// When true, release() has handed ownership to a waiter but that waiter
    /// hasn't called lock() yet. Prevents the releasing thread from re-acquiring
    /// and starving waiters (Bug #9 fairness fix).
    handoff: bool,
}

impl SleepQueue {
    /// Remove and return the highest-priority waiter, breaking ties in arrival order so that
    /// equal-priority waiters keep FIFO behavior, together with the highest priority left behind it
    /// -- which is what `pri` must become.
    ///
    /// One pass: every read costs two SeqCst loads per waiter (`effective_priority`) under the
    /// queue spinlock, and each priority is read once, so the pick and the leftover cannot
    /// disagree about a donation that lands mid-walk.
    fn pop_highest_priority(&mut self) -> Option<(ThreadRef, Option<Priority>)> {
        // Recomputed from the list rather than read from `pri`: a donation can raise a waiter's
        // effective priority after `pri` was last written.
        let mut best: Option<(Priority, *const Thread)> = None;
        let mut rest = None;
        for t in self.queue.iter() {
            let pri = t.effective_priority();
            match best {
                Some((b, _)) if pri <= b => rest = rest.max(Some(pri)),
                _ => {
                    rest = rest.max(best.map(|(b, _)| b));
                    best = Some((pri, t as *const Thread));
                }
            }
        }
        let (_, ptr) = best?;
        // Safety: read from this list under the same `&mut self`, so it is still linked here.
        let thread = unsafe { self.queue.cursor_mut_from_ptr(ptr) }.remove()?;
        Some((thread, rest))
    }
}

struct MutexStatCollector {
    nr_locks: usize,
    lock_time: TimeStatCollector,
    hold_time: TimeStatCollector,
}

static MUTEX_STATS: Once<Spinlock<MutexStatCollector>> = Once::new();

/// Whether acquisitions are timed and recorded.
///
/// Off until someone reads [`get_lock_stats`]. Every mutex in the kernel used to charge, per
/// lock/unlock pair, three `Instant::now()` calls and *two acquisitions of one global spinlock* --
/// so every cpu serialized on one cache line to record that it had taken a lock, on a path the
/// fault handler crosses four times. Same shape as the syscall path's `TIMING_ON` and the per-cpu
/// fault counters: cheap to leave available, not cheap to leave on.
static TIMING_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[inline]
fn timing_on() -> bool {
    TIMING_ON.load(Ordering::Relaxed)
}

fn get_mutex_stats() -> &'static Spinlock<MutexStatCollector> {
    MUTEX_STATS.call_once(|| {
        Spinlock::new(MutexStatCollector {
            nr_locks: 0,
            lock_time: TimeStatCollector::new(),
            hold_time: TimeStatCollector::new(),
        })
    })
}

fn add_hold_time_sample(sample: Duration) {
    get_mutex_stats().lock().hold_time.add_sample(sample.into());
}

fn add_lock_time_sample(sample: Duration) {
    let mut stats = get_mutex_stats().lock();
    stats.nr_locks += 1;
    stats.lock_time.add_sample(sample.into());
}

pub fn get_lock_stats() -> LockStats {
    // Asking for the stats is what turns their collection on; see `TIMING_ON`.
    TIMING_ON.store(true, Ordering::Relaxed);
    let stats = get_mutex_stats().lock();
    LockStats {
        mutex_lock_count: stats.nr_locks,
        mutex_waiting_count: 0,
        mutex_avg_waiting_time: stats.lock_time.get_stats(),
        mutex_hold_time: stats.hold_time.get_stats(),
    }
}

intrusive_adapter!(pub MutexLinkAdapter = ThreadRef: Thread { mutex_link: intrusive_collections::linked_list::AtomicLink });

/// The lock word's slow-mode value. Any other nonzero value is the owning thread's `Thread`
/// pointer (fast mode), which cannot collide with this: a `Thread` allocation is word-aligned.
const LOCKED_SLOW: usize = 1;
const _: () = assert!(core::mem::align_of::<Thread>() > 1);

/// A container data structure to manage mutual exclusion.
pub struct Mutex<T> {
    /// The lock word. 0 = unlocked. [`LOCKED_SLOW`] = held with `queue` authoritative (owner,
    /// waiters, handoff). Any other value = the owner's `Thread` pointer: held in fast mode with
    /// the queue untouched (no owner recorded, no waiters, no handoff). Waiters force
    /// `LOCKED_SLOW` under the queue lock before they ever sleep, and the word stays
    /// `LOCKED_SLOW` across a handoff, so the fast-path CAS from 0 can never bypass a sleeper or
    /// a pending handoff.
    state: AtomicUsize,
    queue: Spinlock<SleepQueue>,
    cell: UnsafeCell<T>,
    /// Where the lock was last acquired. Atomic rather than queue-lock-protected so the fast
    /// path can stamp it; diagnostic-only, and a racing reader can see a stamp one acquisition
    /// stale.
    locked_at: AtomicPtr<Location<'static>>,
    /// Whether `release` hands the lock to a waiter, or frees it and wakes one to retry.
    handoff: bool,
}

impl<T> Mutex<T> {
    /// Create a new mutex, moving data `T` into it.
    pub const fn new(data: T) -> Self {
        Self::with_handoff(data, true)
    }

    /// A mutex whose release frees the lock and wakes one waiter to retry, so running threads may
    /// take it first. For short critical sections that many threads cross: a hand-off leaves the
    /// lock owned by a thread that is not running yet, and once a queue forms every acquisition
    /// costs a wake-up and two context switches. Waiters can be overtaken without bound.
    pub const fn new_barging(data: T) -> Self {
        Self::with_handoff(data, false)
    }

    const fn with_handoff(data: T, handoff: bool) -> Self {
        Self {
            handoff,
            state: AtomicUsize::new(0),
            queue: Spinlock::new(SleepQueue {
                queue: LinkedList::new(MutexLinkAdapter::NEW),
                pri: None,
                owner: None,
                handoff: false,
            }),
            cell: UnsafeCell::new(data),
            locked_at: AtomicPtr::new(Location::caller() as *const _ as *mut _),
        }
    }

    /// Get a mut reference to the contained data. Does not perform locking, but is safe because we
    /// have a mut reference to the mutex itself.
    pub fn get_mut(&mut self) -> &mut T {
        self.cell.get_mut()
    }

    #[inline]
    fn stamp_locked_at(&self, caller: &'static Location<'static>) {
        self.locked_at
            .store(caller as *const _ as *mut _, Ordering::Relaxed);
    }

    /// Always sound to deref: the field is only ever stamped from a `&'static Location`. Which
    /// acquisition it names is best-effort (see the field).
    #[inline]
    fn locked_at(&self) -> &'static Location<'static> {
        unsafe { &*self.locked_at.load(Ordering::Relaxed) }
    }

    /// Lock the mutex and return a lock guard to manage a reference to the managed data. When the
    /// lock guard goes out of scope, the lock will be released.
    #[track_caller]
    pub fn lock(&self) -> LockGuard<'_, T> {
        let timing = timing_on();
        let start_time = if timing {
            Instant::now()
        } else {
            Instant::zero()
        };
        let caller = core::panic::Location::caller();
        let current_thread = current_thread_ref();

        if let Some(ref current_thread) = current_thread {
            if current_thread.is_critical() {
                // The count is almost never this call site's doing -- Mode C is a leaked
                // enter_critical surfacing at whichever mutex the thread takes next -- so name the
                // caller that took the counter off zero, which is the one worth reading.
                panic!(
                    "cannot lock mutex in critical context (called from {}), thread {}, count {}, critical since {}",
                    caller,
                    current_thread.id(),
                    current_thread.critical_counter.load(Ordering::SeqCst),
                    current_thread
                        .critical_origin()
                        .map(|l| l as &dyn core::fmt::Display)
                        .unwrap_or(&"<unknown>"),
                );
            }
            assert!(!current_thread.is_critical());
            assert!(
                !current_thread.mutex_link.is_linked(),
                "cannot lock mutex while waiting for another mutex (called from {}), ct = {}, owner = {}",
                caller,
                current_thread.id(),
                self.queue.lock().locker
            );
            current_thread.inc_mutex_count();
        }
        // The thread charged with the count above. `release` decrements *this* thread rather than
        // whoever is current at drop time: those are two independent resolutions of
        // `current_thread_ref()`, and they diverge across the switch window (where a thread is
        // current on two cpus at once), when one side has no current thread at all, and whenever a
        // guard crosses threads.
        let charged = current_thread.cloned();

        // Uncontended fast path: one CAS installs this thread's pointer as the owner. Everything
        // below is contention machinery -- interrupt masking, the critical section, the queue
        // spinlock, `set_mutex_wait` -- while everything above (the critical-context panic, the
        // charged mutex count, the tracker intent) has already run. Losing the CAS proves
        // nothing beyond "not free right now"; the loop below sorts out why.
        if let Some(ct) = current_thread {
            let ptr = Arc::as_ptr(ct) as usize;
            let mut spins = 0u32;
            loop {
                if self
                    .state
                    .compare_exchange(0, ptr, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    // After the CAS, not before: the stamp is owned along with the lock. A
                    // converter can read the previous acquisition's stamp in the window before
                    // this store lands; diagnostic-only.
                    self.stamp_locked_at(caller);
                    if timing {
                        add_lock_time_sample(Instant::now() - start_time);
                    }
                    if spins != 0 {
                        spinstats::won(spins);
                    }
                    return LockGuard {
                        lock: self,
                        start_time,
                        timed: timing,
                        charged,
                    };
                }
                if spins >= MUTEX_SPIN_LIMIT {
                    break;
                }
                // Read-only until it looks free. Retrying the CAS against a held lock bounces the
                // line between every waiter and the owner, which slows down the one thread whose
                // progress ends the wait.
                while spins < MUTEX_SPIN_LIMIT && self.state.load(Ordering::Relaxed) != 0 {
                    spins += 1;
                    core::hint::spin_loop();
                }
            }
            spinstats::lost();
            // Inside the `if let`, not below it: an acquisition with no current thread never
            // attempts the CAS, so counting it there scored every pre-threading acquisition as
            // contended. That is ~10k initrd `add_frame` calls per boot, which is how a
            // single-threaded boot path came to look like the most contended lock in the system.
            contend::record(caller);
        }

        let int_state = crate::interrupt::disable();
        let mut i = 0;
        let mut stuck_owner: Option<ThreadRef> = None;
        // An idle thread spins here; every other thread loops once per wakeup. `i` therefore
        // measures wildly different things for the two, and a purely iteration-based repeat means a
        // sleeping waiter reports once at 1000 and never again -- so the one transcript that caught
        // a sleeping owner caught it at 1000 iterations, describing a moment rather than the wedge.
        // Repeat on elapsed time instead, reading the clock every iteration only for the sleeper
        // (where a clock read is lost against a sleep/wake round trip) and rarely for the spinner.
        // Set by the first report, at i == 1000, before any arm below consults it.
        let mut last_report = Instant::zero();
        let is_spinner = current_thread
            .as_ref()
            .map(|t| t.is_idle_thread())
            .unwrap_or(true);
        loop {
            i += 1;
            if i == 1000 {
                emerglogln!(
                    "mutex pause: {:?}: {} ({:?})",
                    caller,
                    i,
                    current_thread.as_ref().map(|t| t.is_idle_thread())
                );
            }
            // Nothing may be called from here that takes another lock. This loop runs with
            // interrupts disabled for its whole duration, and the calling thread is mid-acquisition
            // of `self` -- so acquiring a second mutex here either trips `lock`'s own "cannot lock
            // mutex while waiting for another mutex" assert or wedges the cpu with interrupts
            // masked. `check_timed_out_requests()` used to run here and does exactly that
            // (`inflight_mgr().lock()`); it is a timeout sweep the idle thread already drives, so
            // a contended waiter is the wrong place to drive it from.
            let guard = current_thread.as_ref().map(|ct| ct.enter_critical());
            {
                let mut queue = self.queue.lock();
                let state = self.state.load(Ordering::Relaxed);
                if state == 0 {
                    // Free. Only a fast locker's CAS can race this one; every slow-path claim is
                    // serialized by the queue lock.
                    if self
                        .state
                        .compare_exchange(0, LOCKED_SLOW, Ordering::Acquire, Ordering::Relaxed)
                        .is_ok()
                    {
                        if let Some(ref thread) = current_thread {
                            if let Some(ref pri) = queue.pri {
                                thread.donate_priority(pri.clone());
                            }
                        }

                        queue.owner = current_thread.cloned();
                        self.stamp_locked_at(caller);
                        break;
                    }
                    // A fast locker won the word between the load and the CAS. Do not fall
                    // through to the wait list: until the word reads LOCKED_SLOW, the owner can
                    // release with a bare CAS that never looks at the queue, so a sleeper
                    // enqueued now is stranded forever. Retry; the next pass converts the new
                    // owner.
                    drop(queue);
                    crate::arch::processor::spin_wait_iteration();
                    continue;
                }
                if state != LOCKED_SLOW {
                    // A fast-mode owner: `state` is its `Thread` pointer. The address comparison
                    // below needs no deref, so re-entrancy is caught before the owner is pinned.
                    if let Some(ct) = current_thread {
                        if Arc::as_ptr(ct) as usize == state {
                            crate::panic::backtrace(false, None);
                            panic!(
                                "this mutex is not re-entrant: thread {} ({}) at {}, fast-mode owner recorded at {}",
                                ct.id(),
                                ct.objid(),
                                caller,
                                self.locked_at(),
                            );
                        }
                    }
                    // Convert to slow mode so the owner's release must come through the queue
                    // lock. The CAS succeeding is what pins the owner: only from then on is it
                    // barred from completing a release and dropping its charged ThreadRef, so
                    // the deref below sits strictly after the CAS.
                    if self
                        .state
                        .compare_exchange(state, LOCKED_SLOW, Ordering::AcqRel, Ordering::Relaxed)
                        .is_err()
                    {
                        // The owner released between the load and the CAS; the word is free now.
                        drop(queue);
                        crate::arch::processor::spin_wait_iteration();
                        continue;
                    }
                    // The word held a borrow with no strong count behind it, so reconstruction
                    // is increment-then-from_raw, sound by the pin above: the Thread stays alive
                    // at least until this queue lock is dropped, and the new reference keeps it
                    // alive in the queue past that.
                    let owner = unsafe {
                        Arc::increment_strong_count(state as *const Thread);
                        Arc::from_raw(state as *const Thread)
                    };
                    debug_assert!(!queue.handoff);
                    queue.owner = Some(owner);
                }
                if let Some(ref cur_owner) = queue.owner {
                    // Sampled here where the owner is in hand, reported after the queue lock is
                    // dropped -- emerglogln takes no lock, but holding this one across a console
                    // write is a needless widening.
                    let due = i == 1000
                        || i % PAUSE_REPORT_EVERY == 0
                        || (i > 1000
                            && (!is_spinner || i % 4096 == 0)
                            && Instant::now()
                                .checked_sub_instant(&last_report)
                                .is_some_and(|d| d >= PAUSE_REPORT_AFTER));
                    if due {
                        last_report = Instant::now();
                        stuck_owner = Some(cur_owner.clone());
                    }
                    if let Some(ref cur_thread) = current_thread {
                        // Compare by objid, not `id()`: the latter comes from `IdCounter`, which
                        // recycles, so a stale owner naming a dead thread whose id was handed to
                        // the caller would read as re-entrancy. objid is the thread's control
                        // object and is never reused.
                        if cur_thread.objid() == cur_owner.objid() {
                            if queue.handoff {
                                // This thread was handed ownership by release(). Clear
                                // the handoff flag and proceed as the new owner.
                                queue.handoff = false;
                                self.stamp_locked_at(caller);
                                break;
                            }
                            crate::panic::backtrace(false, None);
                            // Two hypotheses reach this line and the message has to separate
                            // them: the thread really did lock twice, or `lock()` recorded the
                            // wrong owner because `current_thread_ref()` named the wrong thread
                            // at acquisition. In the second the "owner" never ran the acquiring
                            // code, so it is not on the wait list and `locked_at` names a site
                            // this thread has not reached in this call.
                            panic!(
                                "this mutex is not re-entrant: thread {} ({}) at {}, owner recorded at {} (owner state {:?}, on wait list: {}, this thread on wait list: {}, handoff {})",
                                cur_thread.id(),
                                cur_thread.objid(),
                                caller,
                                self.locked_at(),
                                cur_owner.get_state(),
                                cur_owner.mutex_link.is_linked(),
                                cur_thread.mutex_link.is_linked(),
                                queue.handoff,
                            );
                        }
                    }
                    // `release` hands ownership straight to a waiter rather than unlocking, so a
                    // handoff target that dies before consuming it (force-exit, for one) leaves
                    // the mutex owned forever by a thread that will never take it, and every
                    // later locker sleeps behind it. Nothing else can notice: there is no
                    // back-pointer from a thread to the mutexes handed to it, so the exit path
                    // cannot clean this up. Reclaim it here instead.
                    if queue.handoff && cur_owner.get_state() == ExecutionState::Exited {
                        if locktrack::diag::MUTEX_HANDOFF_TO_DEAD.hit() {
                            emerglogln!(
                                "reclaiming mutex handed off to exited thread {} (locked at {})",
                                cur_owner.id(),
                                self.locked_at()
                            );
                        }
                        queue.handoff = false;
                        queue.owner = current_thread.cloned();
                        self.stamp_locked_at(caller);
                        break;
                    }
                }

                if let Some(thread) = current_thread {
                    thread.set_mutex_wait(Some(caller));
                    if !thread.is_idle_thread() {
                        thread.set_state(ExecutionState::Sleeping);
                        queue.queue.push_back(thread.clone());
                        queue.pri = queue.queue.iter().map(|t| t.effective_priority()).max();
                        if let Some(ref owner) = queue.owner {
                            if let Some(ref pri) = queue.pri {
                                let owner_pri = owner.effective_priority();
                                if pri.class > owner_pri.class {
                                    owner.donate_priority(pri.clone());
                                } else if pri.class == owner_pri.class {
                                    // Same-class contention, which is all of it for the pager and
                                    // page-table locks: the ceiling of the owner's own class, so
                                    // no class boundary is crossed and no same-class runner -- an
                                    // unpenalised peer included -- can hold the cpu against it.
                                    // `donate_priority` is a no-op when already there.
                                    let value = if crate::mutex_step_boost() {
                                        (owner_pri.value + 1)
                                            .min(crate::thread::priority::MAX_PRIORITY - 1)
                                    } else {
                                        crate::thread::priority::MAX_PRIORITY - 1
                                    };
                                    owner.donate_priority(Priority {
                                        class: owner_pri.class,
                                        value,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            if let Some(owner) = stuck_owner.take() {
                report_stuck_owner(caller, i, &owner);
            }
            crate::arch::processor::spin_wait_iteration();
            if let Some(guard) = guard {
                finish_blocking(guard);
                if let Some(ct) = current_thread_ref() {
                    assert!(ct.get_mutex_wait());
                    assert!(!ct.mutex_link.is_linked());
                }
            }
        }

        if let Some(ct) = current_thread_ref() {
            assert!(!ct.mutex_link.is_linked());
            ct.set_mutex_wait(None);
        }

        if timing {
            add_lock_time_sample(Instant::now() - start_time);
        }
        crate::interrupt::set(int_state);
        LockGuard {
            lock: self,
            start_time,
            timed: timing,
            charged,
        }
    }

    /// The uncontended fast path alone: the lock if it is free right now, else `None`, without
    /// ever entering the wait loop. For callers that must not block -- an idle thread above all,
    /// which cannot sleep and so spins that loop with interrupts masked, deafening its cpu to
    /// wake ipis and ticks for as long as the owner keeps the lock.
    #[track_caller]
    pub fn try_lock(&self) -> Option<LockGuard<'_, T>> {
        let current_thread = current_thread_ref();
        let Some(ct) = current_thread else {
            // Pre-threading there is nothing to deafen and no one to contend with.
            return Some(self.lock());
        };
        let ptr = Arc::as_ptr(ct) as usize;
        if self
            .state
            .compare_exchange(0, ptr, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        let timing = timing_on();
        ct.inc_mutex_count();
        self.stamp_locked_at(core::panic::Location::caller());
        Some(LockGuard {
            lock: self,
            start_time: if timing {
                Instant::now()
            } else {
                Instant::zero()
            },
            timed: timing,
            charged: Some(ct.clone()),
        })
    }

    fn release(&self, charged: Option<&ThreadRef>) {
        // Uncontended fast path: the word still holds this hold's own thread pointer, so no
        // waiter ever registered -- nothing to pop, no donation to transfer, nothing to
        // schedule. Failure means the word reads LOCKED_SLOW (a waiter converted this hold, or
        // it was acquired through the queue), and the queue decides below.
        if let Some(ct) = charged {
            if self
                .state
                .compare_exchange(
                    Arc::as_ptr(ct) as usize,
                    0,
                    Ordering::Release,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                ct.dec_mutex_count();
                return;
            }
        }
        // Ahead of the queue lock rather than under it, now that the guard has to enclose a scope
        // the lock does not. Widening it costs nothing -- the extra span is a spinlock acquisition,
        // which runs with interrupts off regardless -- and it is what covers the schedule below.
        let g = current_thread_ref().map(|ct| ct.enter_critical());

        let next = {
            let mut queue = self.queue.lock();
            if !self.handoff {
                // The woken waiter is still inside `lock`, charged a mutex count that defers its
                // exit, so it will retry; its own release is what reaches the waiters behind it.
                let next = queue.pop_highest_priority();
                queue.owner = None;
                queue.pri = next.as_ref().and_then(|(_, rest)| rest.clone());
                self.state.store(0, Ordering::Release);
                next.map(|(thread, _)| thread)
            } else if let Some((thread, rest_pri)) = queue.pop_highest_priority() {
                // Hand off ownership directly to the next waiter instead of releasing.
                // This prevents the current thread from immediately re-acquiring and
                // starving waiters (Bug #9 fairness fix).
                queue.owner = Some(thread.clone());
                queue.handoff = true;
                // queue.owned stays true
                // Transfer the pending priority donation to the new owner, so it starts
                // running at the correct priority immediately. This prevents priority
                // inversion between schedule_thread() and the new owner's lock() call.
                //
                // And lift it to the ceiling of its class: it wakes into a critical section
                // every other waiter is queued behind, onto a cpu that may since have taken an
                // equal-priority peer (with pinned waiters, an unpinned peer lands on exactly
                // the cpu a blocked waiter vacated). At equal priority the wake waits out the
                // rotation granularity, so four pinned threads faulting one object paid ~1 ms
                // per page-table-lock handoff. The guard drops the donation at release.
                let ceiling = Priority {
                    class: thread.effective_priority().class,
                    value: crate::thread::priority::MAX_PRIORITY - 1,
                };
                let donated = match (&queue.pri, crate::mutex_step_boost()) {
                    (_, true) => queue.pri.clone(),
                    (Some(pri), false) => Some(core::cmp::max(pri.clone(), ceiling)),
                    (None, false) => Some(ceiling),
                };
                if let Some(pri) = donated {
                    thread.donate_priority(pri);
                }
                queue.pri = rest_pri;
                Some(thread)
            } else {
                queue.owner = None;
                queue.handoff = false;
                queue.pri = None;
                // Published last, under the queue lock, after the fields above: this store is
                // what re-opens the word to fast lockers.
                self.state.store(0, Ordering::Release);
                None
            }
        };
        // Hand off under the lock, schedule outside it, exactly as `requeue_all` does and for the
        // same reason: `schedule_thread` is a topology walk, a remote run queue lock and a wakeup
        // IPI, and running it under this spinlock put all of that in an interrupts-off region on
        // the contended-release path -- the one path where the queue is longest and the most cpus
        // are waiting for it.
        //
        // Correctness of deferring it: the handoff *is* the claim, and it is fully committed above.
        // A waiter reaching `lock` finds itself recorded as owner with `handoff` set and takes the
        // mutex whether or not we have scheduled it yet, and no other thread can take it from it,
        // so the gap is not a window anyone else can use. The critical guard is what keeps this
        // thread from being preempted -- and so from exiting at a poll point -- before it
        // schedules.
        if let Some(thread) = next {
            schedule_thread(thread);
        }
        if let Some(ct) = charged {
            let cur = current_thread_ref().map(|c| c.id());
            if cur == Some(ct.id()) {
                assert!(!ct.mutex_link.is_linked());
            } else if locktrack::diag::MUTEX_COUNT_CROSSED.hit() {
                // Deliberately not an assert: this is the case that used to underflow, and the
                // point of charging `ct` is that it is now harmless. `mutex_link` is only known
                // quiet for the thread doing the releasing, so the check above stays scoped to it.
                emerglogln!(
                    "mutex charged to thread {} released while {:?} was current (cpu {})",
                    ct.id(),
                    cur,
                    locktrack::diag::this_cpu()
                );
            }
            ct.dec_mutex_count();
        }
        drop(g);
    }
}

/// Manages a reference to the data controlled by a mutex.
#[must_use = "a dropped guard releases immediately; bind it to a variable"]
pub struct LockGuard<'a, T> {
    lock: &'a Mutex<T>,
    start_time: Instant,
    /// Whether `start_time` is a real reading. Carried rather than re-tested at drop, so a reader
    /// turning timing on mid-hold cannot record a hold time measured from boot.
    timed: bool,
    /// Thread charged with `inc_mutex_count` at acquisition, decremented at release regardless of
    /// who is current then.
    charged: Option<ThreadRef>,
}

impl<T> core::ops::Deref for LockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.lock.cell.get() }
    }
}

impl<T> core::ops::DerefMut for LockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.lock.cell.get() }
    }
}

impl<T> Drop for LockGuard<'_, T> {
    fn drop(&mut self) {
        // One donation slot per thread, so only the last mutex released may reset it: an inner or
        // out-of-order release restoring its own acquire-time value dropped a donation another
        // held lock still needed, or put back one whose lock was already gone.
        if let Some(thread) = current_thread_ref()
            && thread.get_mutex_count() <= 1
        {
            thread.remove_donated_priority();
            if let Some(base) = thread.mutex_base_donation() {
                thread.donate_priority(base);
            }
        }
        self.lock.release(self.charged.as_ref());
        if self.timed {
            add_hold_time_sample(Instant::now() - self.start_time);
        }
    }
}

unsafe impl<T> Send for Mutex<T> where T: Send {}
unsafe impl<T> Sync for Mutex<T> where T: Send {}
unsafe impl<T> Send for LockGuard<'_, T> where T: Send {}
unsafe impl<T> Sync for LockGuard<'_, T> where T: Send + Sync {}

impl<T> PartialEq for Mutex<T>
where
    T: StableId,
{
    fn eq(&self, other: &Self) -> bool {
        unsafe { (&*self.cell.get()).id() == (&*other.cell.get()).id() }
    }
}

impl<T> Eq for Mutex<T> where T: StableId {}

impl<T> PartialOrd for Mutex<T>
where
    T: StableId,
{
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        unsafe {
            (&*self.cell.get())
                .id()
                .partial_cmp((&*other.cell.get()).id())
        }
    }
}

impl<T> Ord for Mutex<T>
where
    T: StableId,
{
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        unsafe { (&*self.cell.get()).id().cmp((&*other.cell.get()).id()) }
    }
}

impl<T: Default> Default for Mutex<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

mod test {
    use alloc::{sync::Arc, vec::Vec};
    use core::{
        cmp::max,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Duration,
    };

    use twizzler_kernel_macros::kernel_test;

    use super::Mutex;
    use crate::{
        instant::Instant,
        processor::mp::NR_CPUS,
        spinlock::Spinlock,
        syscall::sync::sys_thread_sync,
        thread::{entry::run_closure_in_new_thread, locktrack, priority::Priority},
        utils::quick_random,
    };

    /// How long a batch of workers gets before we call it wedged. A batch is at most a handful of
    /// threads doing `INNER_ITER` short acquisitions with the occasional 1ms sleep between them, so
    /// it finishes in tens of milliseconds; this is orders of magnitude above that. Bounding it at
    /// all is the point -- an unbounded wait turns any lost wakeup into a silent guest that only
    /// the sweep's watchdog ends, with no backtrace and no idea which thread stopped.
    const BATCH_LIMIT: Duration = Duration::from_secs(30);

    #[kernel_test]
    fn test_mutex() {
        const ITERS: usize = 50;
        const INNER_ITER: usize = 80;
        for _ in 0..ITERS {
            log!(".");
            for nr_threads in
                (1..max(8, NR_CPUS.load(core::sync::atomic::Ordering::SeqCst) * 2)).step_by(2)
            {
                let lock = Arc::new(Mutex::new(0));
                let mut locks = Vec::new();
                locks.extend((0..nr_threads).into_iter().map(|_| lock.clone()));
                let handles: Vec<_> = locks
                    .into_iter()
                    .map(|lock| {
                        run_closure_in_new_thread(Priority::USER, move || {
                            for _ in 0..INNER_ITER {
                                *lock.lock() += 1;
                                // Outside the guard deliberately. Sleeping while holding it makes
                                // every other worker -- and the parent's wait below -- depend on
                                // the timeout firing, so a lost timer wake reads here as a mutex
                                // hang. Between acquisitions it still spreads arrival order out.
                                if quick_random() % 20 == 0 {
                                    let _ = sys_thread_sync(
                                        &mut [],
                                        Some(&mut Duration::from_millis(1)),
                                    );
                                }
                            }
                        })
                    })
                    .collect();

                for (nth, (thread, closure)) in handles.into_iter().enumerate() {
                    if closure.wait_timeout(BATCH_LIMIT).is_some() {
                        continue;
                    }
                    // Sampled and copied out before panicking: the queue spinlock must not be held
                    // across the unwind, and these are the fields that separate the failure modes
                    // -- an owner that is gone with `handoff` still set is a lost handoff, waiters
                    // queued behind a live owner is a lock that is merely held too long.
                    let (waiters, state, handoff, owner, owner_state) = {
                        let queue = lock.queue.lock();
                        let owner = queue.owner.as_ref();
                        (
                            queue.queue.iter().count(),
                            lock.state.load(core::sync::atomic::Ordering::Relaxed),
                            queue.handoff,
                            owner.map(|o| o.id()),
                            owner.map(|o| o.get_state()),
                        )
                    };
                    panic!(
                        "test_mutex: worker {} of {} (thread {}, state {:?}) did not finish in \
                         {:?}; mutex state {:#x} handoff {} owner {:?} ({:?}) waiters {}",
                        nth,
                        nr_threads,
                        thread.id(),
                        thread.get_state(),
                        BATCH_LIMIT,
                        state,
                        handoff,
                        owner,
                        owner_state,
                        waiters,
                    );
                }
                let inner = lock.lock();
                let val = *inner;
                drop(inner);
                assert_eq!(val, nr_threads * INNER_ITER);
            }
        }
    }

    /// Block until `n` threads are queued on `lock`'s wait list, so waiter arrival order is
    /// established by observation rather than by guessing at sleep durations.
    fn wait_for_waiters<T>(lock: &Mutex<T>, n: usize) {
        for _ in 0..10000 {
            let queued = {
                let queue = lock.queue.lock();
                queue.queue.iter().count()
            };
            if queued >= n {
                return;
            }
            let _ = sys_thread_sync(&mut [], Some(&mut Duration::from_millis(1)));
        }
        panic!("waiters never blocked on the mutex");
    }

    #[kernel_test]
    fn test_mutex_priority_handoff() {
        let lock = Arc::new(Mutex::new(0u32));
        let order: Arc<Spinlock<Vec<u32>>> = Arc::new(Spinlock::new(Vec::new()));

        let guard = lock.lock();

        // Queue the low-priority waiter first, so FIFO order and priority order disagree.
        let bg = {
            let (lock, order) = (lock.clone(), order.clone());
            run_closure_in_new_thread(Priority::BACKGROUND, move || {
                let _g = lock.lock();
                order.lock().push(1u32);
            })
        };
        wait_for_waiters(&lock, 1);

        let rt = {
            let (lock, order) = (lock.clone(), order.clone());
            run_closure_in_new_thread(Priority::REALTIME, move || {
                let _g = lock.lock();
                order.lock().push(2u32);
            })
        };
        wait_for_waiters(&lock, 2);

        drop(guard);
        bg.1.wait();
        rt.1.wait();

        let order = order.lock();
        assert_eq!(
            &order[..],
            &[2u32, 1][..],
            "release() must hand off to the realtime waiter before the background one"
        );
    }

    /// Cost of an uncontended lock/unlock pair, printed to serial so every sweep transcript
    /// carries the number. Timed once per batch (an `Instant::now` is ~40-54 cycles here, so
    /// per-op reads would swamp the thing measured) and reported as best/median/mean: the best
    /// batch is the warm floor with interrupt and preemption noise filtered out, and the gap
    /// between median and best is the tell for how much of the floor is a warm-cache artefact.
    #[kernel_test]
    fn bench_uncontended_mutex() {
        const BATCH: usize = 100;
        const BATCHES: usize = 1000;
        let lock = Mutex::new(0usize);
        for _ in 0..BATCH {
            *lock.lock() += 1;
        }
        let mut samples: Vec<u64> = Vec::with_capacity(BATCHES);
        for _ in 0..BATCHES {
            let start = Instant::now();
            for _ in 0..BATCH {
                *lock.lock() += 1;
            }
            samples.push((Instant::now() - start).as_nanos() as u64);
        }
        samples.sort_unstable();
        let mean = samples.iter().sum::<u64>() / BATCHES as u64;
        emerglogln!(
            "bench_uncontended_mutex: best {} median {} mean {} ns/op ({} batches of {})",
            samples[0] / BATCH as u64,
            samples[BATCHES / 2] / BATCH as u64,
            mean / BATCH as u64,
            BATCHES,
            BATCH,
        );
        let val = *lock.lock();
        assert_eq!(val, BATCH * (BATCHES + 1));
    }

    /// Spin until `turn` reads `want`, bounded by wall clock. The ping-pong sides must spin (a
    /// sleep-poll would put scheduler wakes inside the measured turn), but the driver runs at
    /// REALTIME under the test harness while its peer is USER -- so a co-scheduled peer starves
    /// forever and an unbounded spin is a silent sweep wedge (the sleeper-test bug's shape; the
    /// smp1 guard does not constrain placement above one cpu). The bound is a deadline rather
    /// than an iteration count: iterations map to very different wall time across profiles, and
    /// a spurious panic on a slow config would fake a regression. Clock read once per 4096
    /// spins so the check cannot swamp what the bench measures. Under total co-scheduling only
    /// the REALTIME side can fire -- a starved peer accrues no spins -- but both sides use this
    /// for symmetry.
    fn spin_turn(turn: &core::sync::atomic::AtomicUsize, want: usize) {
        let mut spins = 0usize;
        let mut start: Option<Instant> = None;
        while turn.load(Ordering::Acquire) != want {
            core::hint::spin_loop();
            spins += 1;
            if spins % 4096 == 0 {
                let now = Instant::now();
                let s = *start.get_or_insert(now);
                if now - s > Duration::from_secs(5) {
                    panic!(
                        "pingpong turn starved (co-scheduled peer?): {} spins in {:?}",
                        spins,
                        now - s
                    );
                }
            }
        }
    }

    /// Cross-core uncontended cost: two threads alternate strict turns on one mutex, so nearly
    /// every acquire finds the lock free but its cache line last written by the other core --
    /// the shape a real uncontended acquire usually has, and the one the warm single-thread
    /// bench above cannot see (its line never leaves the local L1). The turn handshake's own
    /// line transfer is included in the number, but it is a constant across kernels, so deltas
    /// still isolate the mutex. Skipped on one cpu, where each turn would cost a timeslice and
    /// the number would measure the scheduler.
    #[kernel_test]
    fn bench_pingpong_mutex() {
        const OPS: usize = 20_000;
        if NR_CPUS.load(core::sync::atomic::Ordering::SeqCst) < 2 {
            emerglogln!("bench_pingpong_mutex: skipped (1 cpu)");
            return;
        }
        let lock = Arc::new(Mutex::new(0usize));
        let turn = Arc::new(AtomicUsize::new(0));
        // Placement is verified rather than requested: pinning constrains migration but not wake
        // placement (`select_cpu` discards the hard-pin flag), so a co-scheduled run cannot be
        // ruled out -- and one would degenerate this bench toward the warm case while wearing the
        // "no cross-core effect" signature. The peer publishes its cpu each turn; we count turns
        // where both sides ran on one cpu and print it, so a degenerate run names itself.
        let peer_cpu = Arc::new(AtomicUsize::new(usize::MAX));
        let peer = {
            let (lock, turn, peer_cpu) = (lock.clone(), turn.clone(), peer_cpu.clone());
            run_closure_in_new_thread(Priority::USER, move || {
                for _ in 0..OPS {
                    spin_turn(&turn, 1);
                    *lock.lock() += 1;
                    peer_cpu.store(locktrack::diag::this_cpu() as usize, Ordering::Relaxed);
                    turn.store(0, Ordering::Release);
                }
            })
        };
        let mut same_cpu = 0usize;
        let start = Instant::now();
        for _ in 0..OPS {
            spin_turn(&turn, 0);
            *lock.lock() += 1;
            if locktrack::diag::this_cpu() as usize == peer_cpu.load(Ordering::Relaxed) {
                same_cpu += 1;
            }
            turn.store(1, Ordering::Release);
        }
        if peer.1.wait_timeout(BATCH_LIMIT).is_none() {
            panic!("pingpong peer did not finish in {:?}", BATCH_LIMIT);
        }
        let total = Instant::now() - start;
        emerglogln!(
            "bench_pingpong_mutex: {} ns/op over {} alternating ops ({} co-scheduled turns)",
            total.as_nanos() as u64 / (2 * OPS) as u64,
            2 * OPS,
            same_cpu,
        );
        let val = *lock.lock();
        assert_eq!(val, 2 * OPS);
    }

    /// Churn the boundary between uncontended and contended acquisition: a tight loop of short
    /// holds with one contender arriving at unpredictable intervals. Uniform load (test_mutex)
    /// settles into one regime; this oscillates, which is where a protocol bug at the
    /// transition -- a sleeper enqueued that a release never sees, a lost handoff -- actually
    /// lives. Both sides count their acquisitions and the final sum is asserted, so a lost
    /// increment is loud and a stranded thread turns into the wait_timeout panic rather than a
    /// silent guest.
    #[kernel_test]
    fn test_mutex_transition_stress() {
        const MAIN_ITERS: usize = 100_000;
        let lock = Arc::new(Mutex::new(0usize));
        let stop = Arc::new(AtomicBool::new(false));
        let contender_count = Arc::new(AtomicUsize::new(0));
        let handle = {
            let (lock, stop, count) = (lock.clone(), stop.clone(), contender_count.clone());
            run_closure_in_new_thread(Priority::USER, move || {
                while !stop.load(Ordering::Relaxed) {
                    *lock.lock() += 1;
                    count.fetch_add(1, Ordering::Relaxed);
                    if quick_random() % 8 == 0 {
                        let _ = sys_thread_sync(&mut [], Some(&mut Duration::from_millis(1)));
                    } else {
                        for _ in 0..(quick_random() % 512) {
                            core::hint::spin_loop();
                        }
                    }
                }
            })
        };
        for i in 0..MAIN_ITERS {
            *lock.lock() += 1;
            // Occasional short sleeps so the two threads genuinely interleave on one cpu rather
            // than the main loop finishing inside a single timeslice.
            if i % 4096 == 0 {
                let _ = sys_thread_sync(&mut [], Some(&mut Duration::from_millis(1)));
            }
        }
        stop.store(true, Ordering::Relaxed);
        if handle.1.wait_timeout(BATCH_LIMIT).is_none() {
            panic!(
                "transition-stress contender did not finish in {:?}",
                BATCH_LIMIT
            );
        }
        let expected = MAIN_ITERS + contender_count.load(Ordering::Relaxed);
        let val = *lock.lock();
        assert_eq!(val, expected);
    }
}

/// Which call sites lose the mutex CAS, and how often.
///
/// Only the slow path touches this, so an uncontended lock pays nothing. Keyed on the address of
/// the `&'static Location` -- unique per call site, and printable at the end without storing a
/// string.
/// Iterations to spin before parking on a contended mutex.
///
/// Without this every lost CAS became a park plus a wake plus two context switches: half of all
/// thread wakes during an on-target cargo build were kernel mutex handoffs (37,997 of 74,902),
/// matching the contended-acquisition count essentially exactly. Linux's mutex spins while the
/// owner is on-cpu and usually never sleeps, which is why the same build there costs a fifth of
/// the wakes.
///
/// A blind bound rather than Linux's "spin while the owner is running": reading the owner means
/// dereferencing the `Arc` pointer in `state`, which the owner may drop as it releases. The bound
/// is what keeps a descheduled owner from turning this into a spinlock. Zero disables the spin,
/// restoring the old behaviour for an A/B against one tree.
const MUTEX_SPIN_LIMIT: u32 = 200;

/// Outcome of the spin above: `won` after spinning, against `lost` (spun out and parked). The
/// ratio is what says whether the budget is right -- all-lost means it is wasted work, all-won
/// means it could be shorter.
pub mod spinstats {
    use core::sync::atomic::{AtomicU64, Ordering};

    static WON: AtomicU64 = AtomicU64::new(0);
    static WON_SPINS: AtomicU64 = AtomicU64::new(0);
    static LOST: AtomicU64 = AtomicU64::new(0);

    pub fn won(spins: u32) {
        WON.fetch_add(1, Ordering::Relaxed);
        WON_SPINS.fetch_add(spins as u64, Ordering::Relaxed);
    }

    pub fn lost() {
        LOST.fetch_add(1, Ordering::Relaxed);
    }

    pub fn print() {
        let (won, lost) = (WON.load(Ordering::Relaxed), LOST.load(Ordering::Relaxed));
        if won + lost == 0 {
            return;
        }
        logln!(
            "== mutex spin (limit {}): {} won after spinning ({} mean spins), {} parked, {}% avoided ==",
            super::MUTEX_SPIN_LIMIT,
            won,
            WON_SPINS.load(Ordering::Relaxed) / won.max(1),
            lost,
            won * 100 / (won + lost),
        );
    }
}

pub mod contend {
    use core::{
        panic::Location,
        sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
    };

    const CAP: usize = 64;
    static SITE: [AtomicUsize; CAP] = [const { AtomicUsize::new(0) }; CAP];
    static HITS: [AtomicU64; CAP] = [const { AtomicU64::new(0) }; CAP];
    static OVERFLOW: AtomicU64 = AtomicU64::new(0);

    pub fn record(caller: &'static Location<'static>) {
        let key = caller as *const Location<'static> as usize;
        let home = (key >> 4) % CAP;
        let mut i = home;
        for _ in 0..CAP {
            match SITE[i].compare_exchange(0, key, Relaxed, Relaxed) {
                Ok(_) => break,
                Err(cur) if cur == key => break,
                Err(_) => i = (i + 1) % CAP,
            }
        }
        if SITE[i].load(Relaxed) != key {
            OVERFLOW.fetch_add(1, Relaxed);
            return;
        }
        HITS[i].fetch_add(1, Relaxed);
    }

    /// Sorted, descending. An unsorted dump reads as a ranking to anyone who truncates it, and
    /// truncating one is how a site that was flat across two arms got reported as 0 -> 10,079.
    pub fn print() {
        let mut order: [usize; CAP] = [0; CAP];
        for (i, o) in order.iter_mut().enumerate() {
            *o = i;
        }
        for a in 0..CAP {
            for b in (a + 1)..CAP {
                if HITS[order[b]].load(Relaxed) > HITS[order[a]].load(Relaxed) {
                    order.swap(a, b);
                }
            }
        }
        let mut any = false;
        for &i in order.iter() {
            let key = SITE[i].load(Relaxed);
            if key == 0 {
                continue;
            }
            if !any {
                emerglogln!("== mutex contention (acquisitions that lost the cas), by call site:");
                any = true;
            }
            // SAFETY: the key is the address of a `&'static Location`, which outlives everything.
            let loc = unsafe { &*(key as *const Location<'static>) };
            emerglogln!(
                "  {}: {}:{} ",
                HITS[i].load(Relaxed),
                loc.file(),
                loc.line()
            );
        }
        let of = OVERFLOW.load(Relaxed);
        if any && of != 0 {
            emerglogln!("  (overflow: {})", of);
        }
    }
}
