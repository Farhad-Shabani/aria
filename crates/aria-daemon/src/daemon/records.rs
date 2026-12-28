use std::sync::Arc;

use super::history::HistoryStore;
use super::stats::StatsRecorder;

#[derive(Clone)]
pub(super) struct Records {
    pub(super) history: Arc<HistoryStore>,
    pub(super) stats: StatsRecorder,
}

#[cfg(test)]
impl Records {
    pub(super) fn without_stats(history: Arc<HistoryStore>) -> Self {
        Self {
            history,
            stats: StatsRecorder::detached(),
        }
    }
}
