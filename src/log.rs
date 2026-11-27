//! Logging setup via tracing. Safe to call multiple times (no-op after first).

/// Initialize the global tracing subscriber at INFO level.
pub fn init() {
    use tracing_subscriber::fmt;
    let _ = fmt().with_max_level(tracing::Level::INFO).try_init();
}
