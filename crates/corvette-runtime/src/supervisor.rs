//! Fault-isolated per-camera supervision, exponential backoff restarts, and graceful shutdown.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use corvette_domain::CameraId;
use thiserror::Error;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// Runtime supervisor and worker errors.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RuntimeError {
    /// Backoff policy parameters were invalid.
    #[error("invalid backoff policy: {0}")]
    InvalidBackoff(String),
    /// Camera worker or flush hook execution failed.
    #[error("worker failed: {0}")]
    WorkerFailed(String),
}

/// Exponential backoff configuration for restarting failed camera tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackoffPolicy {
    initial: Duration,
    max: Duration,
    multiplier: u32,
}

impl BackoffPolicy {
    /// Validates and constructs a [`BackoffPolicy`].
    pub fn new(initial: Duration, max: Duration, multiplier: u32) -> Result<Self, RuntimeError> {
        if initial.is_zero() {
            return Err(RuntimeError::InvalidBackoff(
                "initial delay must be > 0".to_owned(),
            ));
        }
        if max < initial {
            return Err(RuntimeError::InvalidBackoff(
                "max delay must be >= initial delay".to_owned(),
            ));
        }
        if multiplier < 1 {
            return Err(RuntimeError::InvalidBackoff(
                "multiplier must be >= 1".to_owned(),
            ));
        }
        Ok(Self {
            initial,
            max,
            multiplier,
        })
    }

    /// Computes the capped backoff delay for a zero-based restart attempt.
    #[must_use]
    pub fn delay_for_attempt(&self, attempt: u32) -> Duration {
        let factor = self.multiplier.saturating_pow(attempt);
        self.initial.saturating_mul(factor).min(self.max)
    }
}

/// Boxed future type returned by supervisor ports.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Port trait implemented by supervised per-camera workers.
pub trait CameraWorker: Send + Sync + 'static {
    /// Runs the camera pipeline until cancelled or failed.
    fn run(
        &self,
        camera_id: CameraId,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<(), RuntimeError>>;
}

/// Port trait executed during graceful shutdown to flush WAL/segments.
pub trait FlushHook: Send + Sync + 'static {
    /// Human-readable hook name for diagnostics.
    fn name(&self) -> &'static str;

    /// Flushes pending state to durable storage.
    fn flush(&self) -> BoxFuture<'static, Result<(), RuntimeError>>;
}

/// Configuration for [`Supervisor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupervisorConfig {
    /// Restart delay policy on worker failure or panic.
    pub backoff: BackoffPolicy,
    /// Shared deadline for draining camera tasks and flushing storage after cancellation.
    pub shutdown_timeout: Duration,
    /// Optional cap on restarts per camera (`None` = unlimited).
    pub max_restarts: Option<u32>,
}

/// Outcome summary returned after [`Supervisor::run_cameras`] shuts down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupervisorSummary {
    /// Number of camera pipelines launched.
    pub cameras_started: usize,
    /// Total restarts triggered across all cameras.
    pub total_restarts: u32,
    /// Number of flush hooks that succeeded on shutdown.
    pub flushes_succeeded: usize,
    /// Number of flush hooks that failed on shutdown.
    pub flushes_failed: usize,
    /// Whether the camera drain or any flush exceeded `shutdown_timeout`.
    pub timed_out: bool,
}

/// Fault-isolated camera task supervisor.
pub struct Supervisor {
    config: SupervisorConfig,
    root_cancel: CancellationToken,
    worker: Arc<dyn CameraWorker>,
    flush_hooks: Vec<Arc<dyn FlushHook>>,
}

impl Supervisor {
    /// Creates a new [`Supervisor`].
    #[must_use]
    pub fn new(
        config: SupervisorConfig,
        root_cancel: CancellationToken,
        worker: Arc<dyn CameraWorker>,
        flush_hooks: Vec<Arc<dyn FlushHook>>,
    ) -> Self {
        Self {
            config,
            root_cancel,
            worker,
            flush_hooks,
        }
    }

    /// Launches one isolated task per camera, restarts faults with backoff, and flushes on shutdown.
    pub async fn run_cameras(&self, cameras: Vec<CameraId>) -> SupervisorSummary {
        self.run_with_auxiliary(cameras, std::iter::empty()).await
    }

    /// Run additional independently retried inputs under the same cancellation
    /// and drain deadline. Count physical cameras once, not once per source.
    pub async fn run_with_auxiliary(
        &self,
        cameras: Vec<CameraId>,
        auxiliary: impl Iterator<Item = (CameraId, Arc<dyn CameraWorker>)>,
    ) -> SupervisorSummary {
        let cameras_started = cameras.len();
        let mut join_set = JoinSet::new();
        let primary = cameras
            .into_iter()
            .map(|cam| (cam, Arc::clone(&self.worker)));
        for (cam, worker) in primary.chain(auxiliary) {
            let cancel = self.root_cancel.child_token();
            let config = self.config;
            join_set.spawn(async move { run_camera_loop(cam, cancel, worker, config).await });
        }

        self.root_cancel.cancelled().await;
        info!(cameras = cameras_started, "supervisor shutdown initiated");

        let deadline = Instant::now() + self.config.shutdown_timeout;
        let (total_restarts, drain_timeout) = drain_camera_tasks(&mut join_set, deadline).await;
        let (flushes_succeeded, flushes_failed, flush_timeout) =
            run_flush_hooks(&self.flush_hooks, deadline).await;

        SupervisorSummary {
            cameras_started,
            total_restarts,
            flushes_succeeded,
            flushes_failed,
            timed_out: drain_timeout || flush_timeout,
        }
    }
}

async fn run_camera_loop(
    camera_id: CameraId,
    cancel: CancellationToken,
    worker: Arc<dyn CameraWorker>,
    config: SupervisorConfig,
) -> u32 {
    let mut restarts: u32 = 0;
    let mut backoff_attempt: u32 = 0;

    loop {
        if cancel.is_cancelled() {
            return restarts;
        }
        let child_cancel = cancel.child_token();
        let w = Arc::clone(&worker);
        let cam = camera_id.clone();
        let started = Instant::now();
        let outcome = tokio::spawn(async move { w.run(cam, child_cancel).await }).await;

        if cancel.is_cancelled() {
            return restarts;
        }

        // A run that survived the longest backoff interval was healthy. Start
        // the next failure sequence at the initial delay instead of carrying
        // the old restart count into a later outage.
        backoff_attempt =
            backoff_attempt_after_run(backoff_attempt, started.elapsed(), config.backoff.max);

        log_worker_exit(&camera_id, &outcome);
        if config.max_restarts.is_some_and(|max| restarts >= max) {
            return restarts;
        }

        let delay = config.backoff.delay_for_attempt(backoff_attempt);
        restarts = restarts.saturating_add(1);
        backoff_attempt = backoff_attempt.saturating_add(1);

        tokio::select! {
            () = cancel.cancelled() => return restarts,
            () = tokio::time::sleep(delay) => {}
        }
    }
}

fn backoff_attempt_after_run(attempt: u32, elapsed: Duration, max_delay: Duration) -> u32 {
    if elapsed >= max_delay { 0 } else { attempt }
}

fn log_worker_exit(
    camera_id: &CameraId,
    outcome: &Result<Result<(), RuntimeError>, tokio::task::JoinError>,
) {
    match outcome {
        Ok(Ok(())) => warn!(camera = %camera_id, "camera worker exited unexpectedly; restarting"),
        Ok(Err(err)) => {
            error!(camera = %camera_id, error = %err, "camera worker failed; restarting")
        }
        Err(join_err) => error!(
            camera = %camera_id,
            panicked = join_err.is_panic(),
            "camera worker panicked or aborted; isolating and restarting"
        ),
    }
}

async fn drain_camera_tasks(join_set: &mut JoinSet<u32>, deadline: Instant) -> (u32, bool) {
    let mut total_restarts: u32 = 0;
    let deadline = tokio::time::sleep_until(deadline);
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            joined = join_set.join_next() => {
                match joined {
                    Some(Ok(restarts)) => total_restarts = total_restarts.saturating_add(restarts),
                    Some(Err(_)) => {}
                    None => return (total_restarts, false),
                }
            }
            () = &mut deadline => {
                join_set.abort_all();
                return (total_restarts, true);
            }
        }
    }
}

async fn run_flush_hooks(hooks: &[Arc<dyn FlushHook>], deadline: Instant) -> (usize, usize, bool) {
    let mut tasks = JoinSet::new();
    for hook in hooks {
        let hook = Arc::clone(hook);
        tasks.spawn(async move {
            hook.flush().await.inspect_err(|err| {
                error!(hook = hook.name(), error = %err, "shutdown flush hook failed");
            })
        });
    }
    let mut succeeded = 0;
    let mut failed = 0;
    loop {
        match tokio::time::timeout_at(deadline, tasks.join_next()).await {
            Ok(Some(Ok(Ok(())))) => succeeded += 1,
            Ok(Some(_)) => failed += 1,
            Ok(None) => return (succeeded, failed, false),
            Err(_) => return (succeeded, failed + tasks.len(), true),
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;

    // @REQ-FND-001
    #[test]
    fn backoff_attempt_after_run_only_resets_after_the_max_delay() {
        let max = Duration::from_millis(800);
        assert_eq!(
            backoff_attempt_after_run(3, Duration::from_millis(799), max),
            3
        );
        assert_eq!(backoff_attempt_after_run(3, max, max), 0);
    }

    struct HealthyThenFailingWorker {
        attempts: Arc<Mutex<Vec<Instant>>>,
        ready: Arc<Notify>,
    }

    impl CameraWorker for HealthyThenFailingWorker {
        fn run(
            &self,
            _camera_id: CameraId,
            cancel: CancellationToken,
        ) -> BoxFuture<'static, Result<(), RuntimeError>> {
            let attempts = Arc::clone(&self.attempts);
            let ready = Arc::clone(&self.ready);
            Box::pin(async move {
                let attempt = {
                    let mut guard = attempts
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let attempt = guard.len();
                    guard.push(Instant::now());
                    attempt
                };
                if attempt == 2 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                if attempt == 3 {
                    ready.notify_one();
                    cancel.cancelled().await;
                    return Ok(());
                }
                Err(RuntimeError::WorkerFailed("test failure".to_owned()))
            })
        }
    }

    // @REQ-FND-001
    #[tokio::test(start_paused = true)]
    async fn healthy_run_resets_restart_backoff() {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let ready = Arc::new(Notify::new());
        let worker = Arc::new(HealthyThenFailingWorker {
            attempts: Arc::clone(&attempts),
            ready: Arc::clone(&ready),
        });
        let cancel = CancellationToken::new();
        let config = SupervisorConfig {
            backoff: BackoffPolicy::new(Duration::from_millis(200), Duration::from_millis(800), 2)
                .expect("valid backoff"),
            shutdown_timeout: Duration::from_secs(1),
            max_restarts: None,
        };
        let task = tokio::spawn(run_camera_loop(
            CameraId::new("camera").expect("valid camera"),
            cancel.clone(),
            worker.clone() as Arc<dyn CameraWorker>,
            config,
        ));
        tokio::time::timeout(Duration::from_secs(5), ready.notified())
            .await
            .expect("fourth attempt");
        cancel.cancel();
        assert_eq!(task.await.expect("camera loop"), 3);
        let times = attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(times.len(), 4);
        assert_eq!(times[3] - times[2], Duration::from_millis(1200));
    }

    // @REQ-FND-001
    #[tokio::test]
    async fn no_flush_hooks_complete_even_at_the_shutdown_deadline() {
        assert_eq!(run_flush_hooks(&[], Instant::now()).await, (0, 0, false));
    }

    // @REQ-FND-001
    #[test]
    fn backoff_policy_validates_inputs_and_caps_exponential_delay() {
        assert!(BackoffPolicy::new(Duration::ZERO, Duration::from_millis(10), 2).is_err());
        assert!(
            BackoffPolicy::new(Duration::from_millis(10), Duration::from_millis(5), 2).is_err()
        );
        assert!(
            BackoffPolicy::new(Duration::from_millis(5), Duration::from_millis(10), 0).is_err()
        );

        let policy = BackoffPolicy::new(Duration::from_millis(2), Duration::from_millis(10), 2)
            .expect("valid backoff");
        assert_eq!(policy.delay_for_attempt(0), Duration::from_millis(2));
        assert_eq!(policy.delay_for_attempt(1), Duration::from_millis(4));
        assert_eq!(policy.delay_for_attempt(2), Duration::from_millis(8));
        assert_eq!(policy.delay_for_attempt(3), Duration::from_millis(10));
    }
}
