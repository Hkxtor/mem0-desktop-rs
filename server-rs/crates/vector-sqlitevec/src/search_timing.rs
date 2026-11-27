//! Search-only timing snapshots emitted by the SQLite vector store.
//!
//! The store owns this contract so it can report measurements without depending on the
//! application's request-local counters. Observers run synchronously on the caller's task.

use std::sync::Arc;

/// The KNN page was too small after payload filtering, so an exact scan was required.
pub const EXACT_SCAN_KNN_PAGE_SHORT: &str = "knn_page_short";

/// Non-overlapping timings for one vector or keyword store operation, in milliseconds.
#[derive(Debug, Clone, Copy, Default)]
pub struct SearchTimings {
    pub lock_wait_ms: f64,
    pub knn_ms: f64,
    pub fts_ms: f64,
    pub exact_scan_ms: f64,
    pub exact_scan: bool,
    pub exact_scan_reason: Option<&'static str>,
}

/// Receives one snapshot per vector search and one per keyword search.
pub type SearchObserver = Arc<dyn Fn(&SearchTimings) + Send + Sync>;
