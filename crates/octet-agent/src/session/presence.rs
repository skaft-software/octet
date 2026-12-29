//! Which sessions are open, so a second octet can say so before it writes.
//!
//! The session file's own lock is only held around each append, so it cannot
//! answer that. A lock file beside the session is held for as long as the
//! session is open; the system releases it if the process dies.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use fs2::FileExt;

use super::Session;
use crate::secure_fs;

/// Marks held by this process, with how many open handles share each. One
/// process may open its own session twice while it resumes or rebuilds.
static HELD: Mutex<BTreeMap<PathBuf, (File, usize)>> = Mutex::new(BTreeMap::new());

fn held() -> MutexGuard<'static, BTreeMap<PathBuf, (File, usize)>> {
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) struct SessionPresence(PathBuf);

enum Claim {
    Held(SessionPresence),
    Elsewhere,
    /// The mark cannot be made here, for example in a read-only folder.
    Unknown,
}

impl SessionPresence {
    fn claim(session: &Path) -> Claim {
        let Ok(session) = session.canonicalize() else {
            return Claim::Unknown;
        };
        let mut mark = session.into_os_string();
        mark.push(".open");
        let mark = PathBuf::from(mark);
        let mut held = held();
        if let Some((_, handles)) = held.get_mut(&mark) {
            *handles += 1;
            return Claim::Held(Self(mark));
        }
        // Twice, because a closing process may remove the file between our
        // opening it and locking it.
        for _ in 0..2 {
            let Ok(file) = secure_fs::open_private_lock_file(&mark) else {
                return Claim::Unknown;
            };
            if let Err(error) = FileExt::try_lock_exclusive(&file) {
                let contended = error.raw_os_error() == fs2::lock_contended_error().raw_os_error();
                return if contended {
                    Claim::Elsewhere
                } else {
                    Claim::Unknown
                };
            }
            if secure_fs::validate_private_lock_after_acquire(&mark, &file).is_ok() {
                held.insert(mark.clone(), (file, 1));
                return Claim::Held(Self(mark));
            }
        }
        Claim::Unknown
    }
}

impl Drop for SessionPresence {
    fn drop(&mut self) {
        let mut held = held();
        let Some((_, handles)) = held.get_mut(&self.0) else {
            return;
        };
        *handles -= 1;
        if *handles == 0 {
            let _ = std::fs::remove_file(&self.0);
            if let Some((file, _)) = held.remove(&self.0) {
                // Closing is not enough: a child being started right now may
                // still hold a copy of the descriptor.
                let _ = FileExt::unlock(&file);
            }
        }
    }
}

impl Session {
    /// Mark this session as open until it is dropped. Returns `false` when
    /// another running process already has it open.
    ///
    /// This only informs: saving is protected by the check on every append, so
    /// a mark that cannot be made is not reported.
    pub fn claim_presence(&mut self) -> bool {
        if self.presence.is_some() {
            return true;
        }
        match SessionPresence::claim(&self.path) {
            Claim::Held(presence) => {
                self.presence = Some(presence);
                true
            }
            Claim::Elsewhere => false,
            Claim::Unknown => true,
        }
    }
}
