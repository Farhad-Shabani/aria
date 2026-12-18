const DAEMON_READY: &str = "daemon ready";

/// Whether the daemon has announced it can serve. The socket is bound before
/// the model is loaded, so its existence says only that a connection will be
/// accepted, not answered.
pub(crate) fn is_ready(log: &str) -> bool {
    log.contains(DAEMON_READY)
}
