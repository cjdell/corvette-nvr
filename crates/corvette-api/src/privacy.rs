//! One admission gate for the whole camera, including non-HTTP consumers.
use corvette_domain::{Admission, CameraId};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;

/// A fresh token per generation. Cancellation is irreversible, including after resume.
#[derive(Clone)]
pub struct Lease {
    pub revoked: CancellationToken,
    _active: watch::Receiver<()>,
}

struct State {
    generation: u64,
    admission: Admission,
    lease: Option<Lease>,
}

pub struct Privacy {
    enabled: bool,
    configured: bool,
    marker: PathBuf,
    state: watch::Sender<State>,
    active: watch::Sender<()>,
    change: Mutex<()>,
    finalized: AtomicBool,
}

// Atomic mkdir/rmdir: no partial value can be parsed as permission to stream.
// The only mutable name is derived from a validated CameraId, never a URL.
fn held(marker: &Path) -> io::Result<bool> {
    match marker.symlink_metadata() {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(io::ErrorKind::InvalidData.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn persist(marker: &Path, hold: bool) -> io::Result<()> {
    if held(marker)? != hold {
        if hold {
            fs::create_dir(marker)?;
        } else {
            fs::remove_dir(marker)?;
        }
    }
    #[cfg(unix)]
    fs::File::open(marker.parent().ok_or(io::ErrorKind::InvalidInput)?)?.sync_all()?;
    Ok(())
}

impl Privacy {
    pub fn load(
        base: &Path,
        id: &CameraId,
        enabled: bool,
        configured: bool,
    ) -> io::Result<Arc<Self>> {
        let marker = base.join(format!(".corvette-private-{id}"));
        let local = held(&marker)?;
        let gate = Arc::new(Self {
            enabled,
            configured,
            marker,
            state: watch::channel(State {
                generation: 0,
                admission: Admission::Private,
                lease: None,
            })
            .0,
            active: watch::channel(()).0,
            change: Mutex::new(()),
            finalized: AtomicBool::new(true),
        });
        gate.reconcile(local);
        Ok(gate)
    }

    fn reconcile(&self, local: bool) {
        let admission = Admission::resolve(self.enabled, self.configured, local);
        self.state.send_if_modified(|state| {
            if state.admission == admission {
                return false;
            }
            if let Some(old) = state.lease.take() {
                old.revoked.cancel();
            }
            state.admission = admission;
            state.lease = (admission == Admission::Ready).then(|| {
                state.generation += 1;
                Lease {
                    revoked: CancellationToken::new(),
                    _active: self.active.subscribe(),
                }
            });
            true
        });
    }

    /// Identify a particular admission without retaining a lease while sending JSON.
    pub(crate) fn generation(&self) -> Option<u64> {
        let state = self.state.borrow();
        state.lease.as_ref().map(|_| state.generation)
    }

    pub(crate) fn private(&self) -> bool {
        self.state.borrow().admission == Admission::Private
    }

    pub(crate) fn acquire(&self) -> Option<Lease> {
        self.state.borrow().lease.clone()
    }

    pub async fn admitted(&self) -> Lease {
        let mut state = self.state.subscribe();
        loop {
            if let Some(lease) = state.borrow_and_update().lease.clone() {
                return lease;
            }
            // This gate owns the sender for the lifetime of this wait.
            let _ = state.changed().await;
        }
    }

    /// Never unlock before persistence; never acknowledge a hold before all readers
    /// and the worker (including recording finalisation) have dropped their leases.
    pub(crate) async fn set(&self, hold: bool, purge: impl FnOnce()) -> io::Result<()> {
        let _change = self.change.lock().await;
        if hold {
            self.reconcile(true);
        }
        let marker = self.marker.clone();
        let saved = tokio::task::spawn_blocking(move || persist(&marker, hold)).await;
        if hold {
            self.active.closed().await;
            purge();
            if !self.finalized.load(Ordering::Acquire) {
                return Err(io::Error::other("recording finalization failed"));
            }
        }
        saved??;
        if !hold {
            self.reconcile(false);
        }
        Ok(())
    }

    /// Updated by the sole camera writer before it releases the session lease.
    pub fn recording_finalized(&self, success: bool) {
        self.finalized.store(success, Ordering::Release);
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod policy_tests {
    use super::*;
    use tokio::time::{Duration, timeout};

    // @REQ-ING-006
    #[tokio::test]
    async fn hold_waits_for_last_lease_then_clear_respects_config_and_disabled() {
        timeout(Duration::from_secs(3), exercise_lease())
            .await
            .expect("policy change deadline");
    }

    async fn exercise_lease() {
        let dir = tempfile::tempdir().expect("root");
        let id = CameraId::new("door").expect("id");
        let load = |enabled, configured| {
            Privacy::load(dir.path(), &id, enabled, configured).expect("policy")
        };
        let gate = load(true, false);
        let session = gate.admitted().await;
        let old = session.revoked.clone();
        let change = gate.set(true, || ());
        tokio::pin!(change);
        tokio::select! {
            _ = &mut change => panic!("active lease"),
            () = old.cancelled() => (),
        }
        assert!(gate.acquire().is_none());
        drop(session);
        change.await.expect("hold");
        for (enabled, configured) in [(true, true), (false, false)] {
            let gate = load(enabled, configured);
            assert!(gate.private());
            gate.set(false, || panic!("purge on clear"))
                .await
                .expect("clear");
            assert_eq!(gate.private(), configured);
            assert!(gate.acquire().is_none());
            gate.set(true, || ()).await.expect("hold again");
        }
        gate.set(false, || ()).await.expect("resume");
        let active = gate.acquire().expect("unheld");
        gate.set(false, || ()).await.expect("duplicate");
        assert!(old.is_cancelled());
        assert!(!active.revoked.is_cancelled());
        assert!(!load(true, false).private());
    }

    // @REQ-ING-006
    #[tokio::test]
    async fn invalid_marker_fails_closed_and_never_removes_a_file() {
        timeout(Duration::from_secs(3), exercise_errors())
            .await
            .expect("policy change deadline");
    }

    async fn exercise_errors() {
        let dir = tempfile::tempdir().expect("root");
        let id = CameraId::new("cam").expect("id");
        let load = || Privacy::load(dir.path(), &id, true, false);
        let gate = load().expect("initial");
        assert!(gate.acquire().is_some());
        fs::write(&gate.marker, "invalid").expect("file");
        assert!(load().is_err());
        assert!(Privacy::load(&gate.marker, &id, true, false).is_err());
        for hold in [true, false] {
            assert!(gate.set(hold, || ()).await.is_err());
            assert!(gate.private());
        }
        assert!(gate.marker.is_file());
        fs::remove_file(&gate.marker).expect("repair");
        gate.recording_finalized(false);
        assert!(gate.set(true, || ()).await.is_err());
        assert!(load().expect("still persisted").private());
        gate.recording_finalized(true);
        gate.set(true, || ()).await.expect("recovered");
    }
}
