use std::{cell::Cell, ffi::c_void, sync::OnceLock};

use twizzler_abi::{
    syscall::{sys_thread_get_upcall, sys_thread_set_upcall},
    upcall::{UpcallData, UpcallFrame, UpcallHandlerFlags, UpcallInfo, UpcallMode},
};

use crate::{runtime::RuntimeState, OUR_RUNTIME};

pub(crate) fn upcall_rust_entry(frame: &mut UpcallFrame, info: &UpcallData) {
    if !matches!(info.info, UpcallInfo::Mailbox(_))
        && !info.flags.contains(UpcallHandlerFlags::SWITCHED_CONTEXT)
        && !OUR_RUNTIME.state().contains(RuntimeState::IS_MONITOR)
    {
        return take_fault(frame, info);
    }
    let imp = UPCALL_IMPL.get();
    if let Some(Some(imp)) = imp {
        unsafe {
            imp(
                frame as *mut _ as *mut c_void,
                info as *const _ as *const c_void,
            )
        }
    } else {
        upcall_def_handler(frame, info)
    }
}

pub type HandlerType = unsafe extern "C-unwind" fn(frame: *mut c_void, info: *const c_void);
static UPCALL_IMPL: OnceLock<Option<HandlerType>> = OnceLock::new();

pub fn set_upcall_handler(handler: Option<HandlerType>) -> Result<(), HandlerSetError> {
    UPCALL_IMPL.set(handler).map_err(|_| HandlerSetError)
}

#[derive(Clone, Copy, Debug)]
pub struct HandlerSetError;

/// What an unhandled signal does to this compartment.
///
/// This is the only copy of that table. It is called from [upcall_def_handler] below when libc has
/// no disposition installed, and -- as a weak symbol -- from mlibc when it raises a signal against
/// this process itself (`raise`/`abort`/`kill` of self), where there is no upcall to fall back to.
#[no_mangle]
pub extern "C" fn __twz_rt_default_signal_action(sig: i32) {
    match sig {
        // A status request; there is nothing to report yet. A dump would want the upcall frame,
        // so it belongs in upcall_def_handler rather than here.
        libc::SIGINFO
        // There is no job control to stop a compartment with, so ^Z is ignored rather than fatal.
        | libc::SIGTSTP
        | libc::SIGWINCH
        | libc::SIGCHLD
        | libc::SIGCONT
        | libc::SIGURG => {}
        libc::SIGINT => {
            twizzler_abi::klog_println!("interrupted");
            OUR_RUNTIME.die(128 + sig);
        }
        _ => OUR_RUNTIME.die(128 + sig),
    }
}

/// A fault the monitor handed back (`RunComp::offer_fault`): run the program's handler for its
/// signal, or the default action, ending the program with 128 + the signal.
///
/// A handler that returns resumes the faulting instruction; if that faults again at the same place
/// the program ends rather than looping. One that leaves by `longjmp` gets the next fault too.
/// A signal blocked or ignored is no handler, as for any synchronous fault on Linux.
fn take_fault(frame: &mut UpcallFrame, info: &UpcallData) {
    #[thread_local]
    static RETURNED_AT: Cell<(usize, usize)> = Cell::new((0, 0));
    let sig = info.info.signal();
    let code = 128 + sig as i32;
    // Back to the monitor before anything else, so whatever faults from here on ends the program
    // there.
    let restored = sys_thread_get_upcall().is_ok_and(|mut target| {
        target.options[info.info.number()].mode = UpcallMode::CallSuper;
        sys_thread_set_upcall(target).is_ok()
    });
    if !restored {
        let _ = monitor_api::monitor_rt_comp_ctrl(monitor_api::MonitorCompControlCmd::Exit(code));
        twizzler_abi::syscall::sys_thread_exit(code as u64);
    }
    let at = (frame.ip(), frame.sp());
    // A blocked signal comes back as handled (queued), so it ends the program on the refault.
    if RETURNED_AT.replace((0, 0)) != at && mlibc_signal(sig) == MLIBC_SIGNAL_HANDLED {
        RETURNED_AT.set(at);
        return;
    }
    OUR_RUNTIME.die(code);
}

extern "C" {
    #[linkage = "extern_weak"]
    static __mlibc_handle_signal: *mut u8;
}

/// Values returned by mlibc's `__mlibc_handle_signal`. Mirrored from
/// `sysdeps/twizzler/sysdeps.cpp` in the mlibc tree -- keep the two in sync.
const MLIBC_SIGNAL_DEFAULT: i32 = 0;
const MLIBC_SIGNAL_HANDLED: i32 = 1;
const MLIBC_SIGNAL_IGNORED: i32 = 2;

/// Offer a signal to libc's disposition table.
///
/// Twizzler keeps no in-kernel signal dispositions, so `sigaction` state lives in mlibc. Resolved
/// weakly: a compartment that doesn't link mlibc has no table to consult, and gets the default.
fn mlibc_signal(sig: u64) -> i32 {
    let handler = unsafe { __mlibc_handle_signal };
    if handler.is_null() {
        return MLIBC_SIGNAL_DEFAULT;
    }
    let handler = unsafe { core::mem::transmute::<_, extern "C" fn(i32) -> i32>(handler) };
    handler(sig as i32)
}

/// Offer a mailbox signal to libc, falling through to [__twz_rt_default_signal_action]. Returns
/// true if libc dealt with the signal (ran a handler, queued it behind a mask, or was explicitly
/// told to ignore it).
fn mlibc_handled_signal(sig: u64) -> bool {
    matches!(
        mlibc_signal(sig),
        MLIBC_SIGNAL_HANDLED | MLIBC_SIGNAL_IGNORED
    )
}

pub(crate) fn upcall_def_handler(_frame: &mut UpcallFrame, info: &UpcallData) {
    if info.flags.contains(UpcallHandlerFlags::SWITCHED_CONTEXT) {
        twizzler_abi::klog_println!("got supervisor upcall");
    }
    match info.info {
        twizzler_abi::upcall::UpcallInfo::Mailbox(sig) => {
            if !mlibc_handled_signal(sig) {
                __twz_rt_default_signal_action(sig as i32);
            }
        }
        _ => {
            panic!("unexpected supervisor upcall in runtime: {:?}", info);
        }
    }
}
