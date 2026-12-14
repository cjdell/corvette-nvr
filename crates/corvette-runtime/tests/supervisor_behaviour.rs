use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use corvette_domain::CameraId;
use corvette_runtime::supervisor::BoxFuture;
use corvette_runtime::{
    BackoffPolicy, CameraWorker, FlushHook, RuntimeError, Supervisor, SupervisorConfig,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct FlakyAndHealthyWorker {
    attempts: Mutex<BTreeMap<String, usize>>,
    notify_ready: Arc<Notify>,
}

impl CameraWorker for FlakyAndHealthyWorker {
    fn run(
        &self,
        camera_id: CameraId,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<(), RuntimeError>> {
        let attempt = {
            let mut guard = self
                .attempts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = guard.entry(camera_id.as_str().to_owned()).or_insert(0);
            let current = *entry;
            *entry += 1;
            current
        };
        let notify = Arc::clone(&self.notify_ready);

        Box::pin(async move {
            if camera_id.as_str() == "flaky_cam" {
                match attempt {
                    0 => panic!("simulated codec panic on flaky_cam"),
                    1 => return Err(RuntimeError::WorkerFailed("simulated io error".to_owned())),
                    _ => notify.notify_one(),
                }
            }
            cancel.cancelled().await;
            Ok(())
        })
    }
}

struct CountingFlush {
    name: &'static str,
    should_fail: bool,
    calls: AtomicUsize,
}

impl FlushHook for CountingFlush {
    fn name(&self) -> &'static str {
        self.name
    }

    fn flush(&self) -> BoxFuture<'static, Result<(), RuntimeError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let fail = self.should_fail;
        Box::pin(async move {
            if fail {
                Err(RuntimeError::WorkerFailed("disk busy".to_owned()))
            } else {
                Ok(())
            }
        })
    }
}

struct StubbornWorker {
    started: Arc<Notify>,
}

impl CameraWorker for StubbornWorker {
    fn run(
        &self,
        _camera_id: CameraId,
        _cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<(), RuntimeError>> {
        let started = Arc::clone(&self.started);
        Box::pin(async move {
            started.notify_one();
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(())
        })
    }
}

// @REQ-FND-001
#[tokio::test]
#[allow(clippy::expect_used)]
async fn supervisor_isolates_panics_restarts_with_backoff_and_flushes_on_cancel() {
    let notify_ready = Arc::new(Notify::new());
    let worker = Arc::new(FlakyAndHealthyWorker {
        attempts: Mutex::new(BTreeMap::new()),
        notify_ready: Arc::clone(&notify_ready),
    });

    let ok_flush = Arc::new(CountingFlush {
        name: "wal_flush",
        should_fail: false,
        calls: AtomicUsize::new(0),
    });
    let err_flush = Arc::new(CountingFlush {
        name: "segment_flush",
        should_fail: true,
        calls: AtomicUsize::new(0),
    });

    let cancel = CancellationToken::new();
    let supervisor = Supervisor::new(
        SupervisorConfig {
            backoff: BackoffPolicy::new(Duration::from_millis(1), Duration::from_millis(5), 2)
                .expect("valid backoff"),
            shutdown_timeout: Duration::from_millis(500),
            max_restarts: Some(5),
        },
        cancel.clone(),
        Arc::clone(&worker) as Arc<dyn CameraWorker>,
        vec![
            Arc::clone(&ok_flush) as Arc<dyn FlushHook>,
            Arc::clone(&err_flush) as Arc<dyn FlushHook>,
        ],
    );

    let cameras = vec![
        CameraId::new("healthy_cam").expect("valid"),
        CameraId::new("flaky_cam").expect("valid"),
    ];

    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_millis(500), notify_ready.notified()).await;
        cancel_trigger.cancel();
    });

    let summary = supervisor.run_cameras(cameras).await;
    assert_eq!(summary.cameras_started, 2);
    assert_eq!(summary.total_restarts, 2);
    assert_eq!(summary.flushes_succeeded, 1);
    assert_eq!(summary.flushes_failed, 1);
    assert!(!summary.timed_out);
    assert_eq!(ok_flush.calls.load(Ordering::SeqCst), 1);
    assert_eq!(err_flush.calls.load(Ordering::SeqCst), 1);

    let counts = worker
        .attempts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(counts.get("healthy_cam"), Some(&1));
    assert_eq!(counts.get("flaky_cam"), Some(&3));
}

// @REQ-FND-001
#[tokio::test]
#[allow(clippy::expect_used)]
async fn supervisor_reports_timeout_when_worker_ignores_cancellation() {
    let started = Arc::new(Notify::new());
    let cancel = CancellationToken::new();
    let supervisor = Supervisor::new(
        SupervisorConfig {
            backoff: BackoffPolicy::new(Duration::from_millis(1), Duration::from_millis(5), 1)
                .expect("valid"),
            shutdown_timeout: Duration::from_millis(20),
            max_restarts: None,
        },
        cancel.clone(),
        Arc::new(StubbornWorker {
            started: Arc::clone(&started),
        }),
        Vec::new(),
    );

    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_millis(200), started.notified()).await;
        cancel_trigger.cancel();
    });

    let summary = supervisor
        .run_cameras(vec![CameraId::new("stuck_cam").expect("valid")])
        .await;
    assert!(summary.timed_out);
}

struct BlockedFlush;
impl FlushHook for BlockedFlush {
    fn name(&self) -> &'static str {
        "blocked"
    }
    fn flush(&self) -> BoxFuture<'static, Result<(), RuntimeError>> {
        Box::pin(std::future::pending())
    }
}

// @REQ-FND-001
#[tokio::test]
#[allow(clippy::expect_used)]
async fn blocked_flush_cannot_extend_shutdown_or_hide_completed_hooks() {
    let cancel = CancellationToken::new();
    cancel.cancel();
    let supervisor = Supervisor::new(
        SupervisorConfig {
            backoff: BackoffPolicy::new(Duration::from_secs(1), Duration::from_secs(10), 2)
                .expect("backoff"),
            shutdown_timeout: Duration::from_millis(20),
            max_restarts: None,
        },
        cancel,
        Arc::new(StubbornWorker {
            started: Arc::new(Notify::new()),
        }),
        vec![
            Arc::new(BlockedFlush),
            Arc::new(CountingFlush {
                name: "other",
                should_fail: false,
                calls: AtomicUsize::new(0),
            }),
        ],
    );
    let summary = tokio::time::timeout(Duration::from_millis(300), supervisor.run_cameras(vec![]))
        .await
        .expect("shutdown bounded");
    assert!(summary.timed_out);
    assert_eq!((summary.flushes_succeeded, summary.flushes_failed), (1, 1));
}
