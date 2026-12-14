//! Elastic hardware probing, tracing initialisation, and fault-isolated supervision for Corvette NVR.

pub mod hardware;
pub mod supervisor;

use tracing_subscriber::EnvFilter;

pub use hardware::{
    AcceleratorPaths, RuntimeProfile, detect_accelerators_in_fs, parse_proc_meminfo_mib,
    probe_host_capabilities,
};
pub use supervisor::{
    BackoffPolicy, CameraWorker, FlushHook, RuntimeError, Supervisor, SupervisorConfig,
    SupervisorSummary,
};

/// Initialises structured tracing with an environment-overridable filter.
pub fn init_tracing(default_filter: &str) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}
