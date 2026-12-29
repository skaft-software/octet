//! Raw-mode, keyboard-enhancement, panic, and terminal restoration lifecycle.
//!
//! The process-global guards are deliberately small and idempotent. Setup marks
//! each mode only after it succeeds; every exit path, including panic and
//! signal cleanup, funnels through the same restoration routine.
#![allow(missing_docs)]

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::{cursor, event, execute, terminal};

// Remote UI changes keyboard flags on the input thread while the renderer can
// switch screens. Serialize those writes so a push/pop is attributed to the
// screen that actually received it. Emergency restoration does not wait here.
static KEYBOARD_MODE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static RAW_ACTIVE: AtomicBool = AtomicBool::new(false);
static KEYBOARD_ENHANCEMENT_ACTIVE: AtomicBool = AtomicBool::new(false);
static ALT_KEYBOARD_ENHANCEMENT_ACTIVE: AtomicBool = AtomicBool::new(false);
static REMOTE_KEYBOARD_ON_PRIMARY: AtomicBool = AtomicBool::new(false);
static REMOTE_KEYBOARD_ON_ALT: AtomicBool = AtomicBool::new(false);
static FOCUS_REPORTING_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static ORIGINAL_TERMIOS: std::sync::Mutex<Option<libc::termios>> = std::sync::Mutex::new(None);

/// Keep ordinary text in the terminal's normal text path while asking Kitty
/// protocol terminals to include the layout-resolved alternate character for
/// modified keys. `REPORT_ALL_KEYS_AS_ESCAPE_CODES` intentionally does not
/// belong here: it turns every printable key into a physical/base-key event,
/// and crossterm cannot recover associated IME/dead-key text from that form.
pub(super) fn keyboard_enhancement_flags() -> event::KeyboardEnhancementFlags {
    event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        | event::KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
}

#[cfg(unix)]
pub(super) fn save_original_termios() {
    let mut saved = ORIGINAL_TERMIOS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if saved.is_none() {
        *saved = with_tty_fd(|fd| {
            let mut attributes = std::mem::MaybeUninit::<libc::termios>::uninit();
            (unsafe { libc::tcgetattr(fd, attributes.as_mut_ptr()) } == 0)
                .then(|| unsafe { attributes.assume_init() })
        })
        .flatten();
    }
}

#[cfg(not(unix))]
pub(super) fn save_original_termios() {}

#[cfg(unix)]
fn reapply_original_termios() {
    let saved = *ORIGINAL_TERMIOS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(attributes) = saved {
        with_tty_fd(|fd| unsafe { libc::tcsetattr(fd, libc::TCSANOW, &attributes) });
    }
}

#[cfg(not(unix))]
fn reapply_original_termios() {}

pub fn restore_starting_attributes() {
    reapply_original_termios();
}

#[cfg(unix)]
fn with_tty_fd<T>(apply: impl FnOnce(libc::c_int) -> T) -> Option<T> {
    use std::os::fd::AsRawFd;
    if unsafe { libc::isatty(libc::STDIN_FILENO) } == 1 {
        return Some(apply(libc::STDIN_FILENO));
    }
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    Some(apply(tty.as_raw_fd()))
}

/// Take the terminal back after a child that owned it has exited.
///
/// An editor started through an interactive shell makes itself the foreground
/// job. If it exits without handing that back, octet is a background job and
/// its next terminal access suspends it (#648). When the user's shell is in
/// front, octet really was put in the background and must not take over.
#[cfg(unix)]
pub(crate) fn reclaim_foreground() {
    // SAFETY: plain process-group queries plus a signal mask that is local to
    // this thread and restored before returning.
    with_tty_fd(|fd| unsafe {
        let own = libc::getpgrp();
        let front = libc::tcgetpgrp(fd);
        if front == own || front == libc::getsid(0) || front == libc::getpgid(libc::getppid()) {
            return;
        }
        // `tcsetpgrp` from the background raises SIGTTOU, which would stop us.
        let mut blocked = std::mem::zeroed::<libc::sigset_t>();
        let mut previous = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut blocked);
        libc::sigaddset(&mut blocked, libc::SIGTTOU);
        if libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, &mut previous) == 0 {
            libc::tcsetpgrp(fd, own);
            libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
        }
    });
}

#[cfg(not(unix))]
pub(crate) fn reclaim_foreground() {}

pub(super) fn lock_keyboard_mode() -> std::sync::MutexGuard<'static, ()> {
    KEYBOARD_MODE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn mark_raw_active() {
    RAW_ACTIVE.store(true, Ordering::SeqCst);
}

pub(super) fn mark_keyboard_enhancement_active() {
    KEYBOARD_ENHANCEMENT_ACTIVE.store(true, Ordering::SeqCst);
}

pub(super) fn mark_focus_reporting_active() {
    FOCUS_REPORTING_ACTIVE.store(true, Ordering::SeqCst);
}

pub(super) fn keyboard_enhancement_active() -> bool {
    KEYBOARD_ENHANCEMENT_ACTIVE.load(Ordering::SeqCst)
}

pub(super) fn mark_alt_keyboard_enhancement_active() {
    ALT_KEYBOARD_ENHANCEMENT_ACTIVE.store(true, Ordering::SeqCst);
}

pub(super) fn take_alt_keyboard_enhancement_active() -> bool {
    ALT_KEYBOARD_ENHANCEMENT_ACTIVE.swap(false, Ordering::SeqCst)
}

pub(super) fn mark_remote_keyboard_enhancement_active() {
    let stack = if ALT_KEYBOARD_ENHANCEMENT_ACTIVE.load(Ordering::SeqCst) {
        &REMOTE_KEYBOARD_ON_ALT
    } else {
        &REMOTE_KEYBOARD_ON_PRIMARY
    };
    stack.store(true, Ordering::SeqCst);
}

pub(super) fn take_remote_keyboard_enhancement_active() -> bool {
    let stack = if ALT_KEYBOARD_ENHANCEMENT_ACTIVE.load(Ordering::SeqCst) {
        &REMOTE_KEYBOARD_ON_ALT
    } else {
        &REMOTE_KEYBOARD_ON_PRIMARY
    };
    stack.swap(false, Ordering::SeqCst)
}

pub(super) fn take_remote_keyboard_on_alt() -> bool {
    REMOTE_KEYBOARD_ON_ALT.swap(false, Ordering::SeqCst)
}

/// Restore the process terminal state. Repeated calls are harmless.
pub fn force_restore() {
    restore_terminal(true);
}

/// Restore the terminal state without adding a line, for a renderer that has
/// already completed its final frame at the next line.
pub(super) fn restore_without_line() {
    restore_terminal(false);
}

/// Discard already-queued input without blocking.
///
/// Called during teardown to drop Kitty keyboard-protocol repeats/releases
/// (e.g. the exiting Ctrl+D as `ESC[100;5u`) and stale device-attribute
/// replies before the parent shell reads them as literal text. Bounded:
/// at most a handful of short synchronous polls/reads, never leaves a reader
/// armed for the parent shell.
fn drain_pending_input() {
    use std::time::Duration;
    // Enough to cover a held-key auto-repeat burst plus a DA reply; the loop
    // exits early as soon as the queue is empty.
    for _ in 0..32 {
        let pending = event::poll(Duration::ZERO);
        #[cfg(unix)]
        let pending = if matches!(pending, Ok(false)) {
            // The level-triggered decoder does not inspect its tty at a zero
            // timeout. Gate its positive poll on existing kernel input: waiting
            // for new input here can eat the next owner's freshly typed command
            // during a model/reload rebuild.
            let mut fd = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd, zero timeout, no bytes consumed.
            if unsafe { libc::poll(&mut fd, 1, 0) } > 0 && fd.revents & libc::POLLIN != 0 {
                event::poll(Duration::from_millis(1))
            } else {
                pending
            }
        } else {
            pending
        };
        match pending {
            Ok(true) => {
                // Poll true means a read will not block on the kernel buffer.
                // Discard whatever it is (key repeat/release, DA reply).
                if event::read().is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
}

fn restore_terminal(advance_line: bool) {
    let raw_active = RAW_ACTIVE.swap(false, Ordering::SeqCst);
    let keyboard_enhancement_active = KEYBOARD_ENHANCEMENT_ACTIVE.swap(false, Ordering::SeqCst);
    let alt_keyboard_enhancement_active = take_alt_keyboard_enhancement_active();
    let remote_keyboard_on_alt = take_remote_keyboard_on_alt();
    let remote_keyboard_enhancement_active =
        REMOTE_KEYBOARD_ON_PRIMARY.swap(false, Ordering::SeqCst);
    let focus_reporting_active = FOCUS_REPORTING_ACTIVE.swap(false, Ordering::SeqCst);
    if !raw_active
        && !keyboard_enhancement_active
        && !alt_keyboard_enhancement_active
        && !remote_keyboard_enhancement_active
        && !remote_keyboard_on_alt
        && !focus_reporting_active
    {
        // Even when modes are already clear, pending input (e.g. a Kitty
        // CSI-u repeat/release of the exiting Ctrl+D, tail `00;5u`) may still
        // sit in the kernel buffer and leak into the parent shell. Drain it.
        drain_pending_input();
        reapply_original_termios();
        return;
    }

    let mut out = std::io::stdout();
    if focus_reporting_active {
        let _ = execute!(out, event::DisableFocusChange);
    }
    if alt_keyboard_enhancement_active {
        if remote_keyboard_on_alt {
            let _ = execute!(out, event::PopKeyboardEnhancementFlags);
        }
        let _ = execute!(
            out,
            event::PopKeyboardEnhancementFlags,
            terminal::LeaveAlternateScreen,
            terminal::EnableLineWrap
        );
    }
    if remote_keyboard_enhancement_active {
        let _ = execute!(out, event::PopKeyboardEnhancementFlags);
    }
    if keyboard_enhancement_active {
        let _ = execute!(out, event::PopKeyboardEnhancementFlags);
        // Pop leaves any already-emitted key repeats/releases queued behind
        // it. Discard them before returning to cooked mode so the shell never
        // echoes a partial `ESC[100;5u` as literal `00;5u`.
        drain_pending_input();
    }
    if raw_active {
        let _ = terminal::disable_raw_mode();
        // A release arriving between Pop and raw-mode exit lands here; drain
        // again now that the terminal is back in cooked mode.
        drain_pending_input();
        reapply_original_termios();
        let _ = execute!(
            out,
            event::DisableBracketedPaste,
            event::DisableMouseCapture
        );
    }
    // Show the cursor independently of mouse restoration, which can fail on
    // Windows if capture was never enabled. Leave its shape untouched.
    let _ = execute!(out, cursor::Show);
    if advance_line {
        let _ = execute!(out, cursor::MoveToNextLine(1), cursor::MoveToColumn(0));
    }
    let _ = out.flush();
    // The console output mode changes line-feed and wrapping semantics for
    // whatever the parent shell writes next, so it is restored only after the
    // final mode-reset sequences above have reached the console.
    #[cfg(windows)]
    if raw_active {
        super::windows_console::restore();
    }
    crate::output::end_tui_diagnostics();
}

/// Install a panic hook which restores the terminal before delegating to the
/// hook that was installed by the caller (or by the standard library).
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        force_restore();
        previous(info);
    }));
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;
