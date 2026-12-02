//! # SIGINT handling for the rinflex driver
//!
//! Each Ctrl-C ends the current phase instead of killing the driver:
//!
//! 1. During the analysis: stop searching for OCs and continue with the
//!    ones found so far.
//! 2. During validation: stop and report what was collected.
//! 3. Any further Ctrl-C: exit immediately.
//!
//! A phase calls [`arm`] when it starts. [`requested`] then reports
//! whether a SIGINT arrived since. The execution that was running when
//! the signal arrived is discarded (the SUT, being in the same process
//! group, receives the terminal's SIGINT too).

use std::sync::atomic::{AtomicU32, Ordering};

use lotto::raw;

static COUNT: AtomicU32 = AtomicU32::new(0);
static ARMED_AT: AtomicU32 = AtomicU32::new(0);

/// Number of SIGINTs after which the driver exits immediately.
const HARD_EXIT: u32 = 3;

extern "C" fn on_sigint(_sig: libc::c_int) {
    let n = COUNT.fetch_add(1, Ordering::SeqCst) + 1;
    let msg: &[u8] = match n {
        1 => b"\n[rinflex] interrupted: stopping the analysis, validating the OCs found so far (Ctrl-C again to stop validation)\n",
        2 => b"\n[rinflex] interrupted: stopping validation (Ctrl-C again to quit)\n",
        _ => b"\n[rinflex] interrupted: quitting\n",
    };
    // Only async-signal-safe calls here.
    unsafe {
        libc::write(libc::STDERR_FILENO, msg.as_ptr().cast(), msg.len());
        if n >= HARD_EXIT {
            libc::_exit(130);
        }
    }
}

/// Install the handler and keep it installed while `execute()` runs.
pub fn install() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_sigint as extern "C" fn(libc::c_int) as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        // No SA_RESTART: interrupted waits are retried by their callers.
        sa.sa_flags = 0;
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        raw::execute_set_keep_sigint(true);
    }
}

/// Start a new phase: only SIGINTs from now on count for it.
pub fn arm() {
    ARMED_AT.store(COUNT.load(Ordering::SeqCst), Ordering::SeqCst);
}

/// Whether a SIGINT arrived since the current phase started.
pub fn requested() -> bool {
    COUNT.load(Ordering::SeqCst) > ARMED_AT.load(Ordering::SeqCst)
}

/// Whether the analysis was cut short by a SIGINT.
pub fn ever() -> bool {
    COUNT.load(Ordering::SeqCst) > 0
}
