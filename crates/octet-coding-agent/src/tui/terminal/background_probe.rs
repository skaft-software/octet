//! One nonblocking OSC 11 intent shared by the input and output owners.
//! Only the renderer can claim a queued write. Revoking an unsent intent
//! leaves no expected reply; once emitted, a reply remains protocol forever.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::SeqCst};

const IDLE: u8 = 0;
const QUEUED: u8 = 1;
const SENT: u8 = 2;
pub(super) const QUERY: &[u8] = b"\x1b]11;?\x1b\\";

pub(crate) struct AutoBackgroundProbe {
    phase: AtomicU8,
    enabled: AtomicBool,
    focused: AtomicBool,
}

impl AutoBackgroundProbe {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            phase: AtomicU8::new(IDLE),
            enabled: AtomicBool::new(enabled),
            focused: AtomicBool::new(true),
        }
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, SeqCst);
        if !enabled {
            self.cancel_queued();
        }
    }

    pub(crate) fn set_focused(&self, focused: bool) {
        self.focused.store(focused, SeqCst);
        if !focused {
            self.cancel_queued();
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.enabled.load(SeqCst)
    }

    pub(super) fn request(&self) {
        if !cfg!(windows) && self.enabled() && self.focused.load(SeqCst) {
            let _ = self.phase.compare_exchange(IDLE, QUEUED, SeqCst, SeqCst);
        }
    }

    pub(crate) fn cancel_queued(&self) {
        let _ = self.phase.compare_exchange(QUEUED, IDLE, SeqCst, SeqCst);
    }

    pub(super) fn sent(&self) -> bool {
        self.phase.load(SeqCst) == SENT
    }

    pub(super) fn answered(&self) {
        let _ = self.phase.compare_exchange(SENT, IDLE, SeqCst, SeqCst);
    }

    /// Renderer thread only, between complete frames. Do not hold the shell
    /// model lock while obtaining or writing to the physical output stream.
    pub(crate) fn service(&self) {
        if self.phase.load(SeqCst) != QUEUED {
            return;
        }
        if !super::terminal_color_queries_allowed() {
            self.cancel_queued();
            return;
        }
        self.write_queued(&mut io::stdout().lock());
    }

    fn write_queued(&self, out: &mut impl Write) {
        // Recheck after acquiring stdout: focus, a preview, or suspension may
        // have withdrawn the request while another output writer was blocked.
        if self
            .phase
            .compare_exchange(QUEUED, SENT, SeqCst, SeqCst)
            .is_err()
        {
            return;
        }
        if out.write_all(QUERY).is_err() {
            // An incomplete query has no terminator, hence no solicited reply.
            self.answered();
        } else {
            // Even on a flush error the complete request may already be on the
            // wire. Never turn its late reply into a key sequence.
            let _ = out.flush();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn queued_is_not_sent_and_withdrawal_never_forgets_a_wire_reply() {
        let probe = AutoBackgroundProbe::new(true);
        let mut wire = Vec::new();
        probe.request();
        assert!(!probe.sent());
        probe.set_focused(false);
        probe.write_queued(&mut wire);
        probe.request();
        probe.write_queued(&mut wire);
        assert!(wire.is_empty());

        probe.set_focused(true);
        probe.request();
        probe.set_enabled(false);
        probe.write_queued(&mut wire);
        assert!(wire.is_empty());

        probe.set_enabled(true);
        probe.request();
        probe.write_queued(&mut wire);
        probe.set_enabled(false);
        assert!(probe.sent());
        probe.set_enabled(true);
        probe.request();
        probe.write_queued(&mut wire);
        assert_eq!(wire, QUERY);
        probe.answered();
        probe.request();
        probe.write_queued(&mut wire);
        assert_eq!(wire, [QUERY, QUERY].concat());
    }

    #[test]
    fn a_blocked_renderer_never_owns_an_input_thread_lock() {
        use std::sync::mpsc;

        struct Blocked(mpsc::SyncSender<()>, mpsc::Receiver<()>);
        impl Write for Blocked {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.send(()).unwrap();
                self.1.recv().unwrap();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let probe = AutoBackgroundProbe::new(true);
        probe.request();
        let (start, started) = mpsc::sync_channel(0);
        let (release, resume) = mpsc::channel();
        std::thread::scope(|scope| {
            let probe = &probe;
            scope.spawn(move || probe.write_queued(&mut Blocked(start, resume)));
            started.recv().unwrap();
            probe.request();
            probe.set_focused(false);
            assert!(probe.sent(), "an in-flight write may already have a reply");
            release.send(()).unwrap();
        });
    }

    #[test]
    fn rejected_output_never_arms_a_phantom_reply() {
        let probe = AutoBackgroundProbe::new(true);
        probe.request();
        // A fixed-length slice cannot fit even the first query byte.
        probe.write_queued(&mut &mut [][..]);
        assert!(!probe.sent());
        let mut wire = Vec::new();
        probe.request();
        probe.write_queued(&mut wire);
        assert_eq!(wire, QUERY);
    }
}
