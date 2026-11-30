//! Search-only timing snapshots emitted by the SQLite vector store.
//!
//! The store owns this contract so it can report measurements without depending on the
//! application's request-local counters. Observers run synchronously on the caller's task.

use std::sync::Arc;

/// The KNN page was too small after payload filtering, so an exact scan was required.
pub const EXACT_SCAN_KNN_PAGE_SHORT: &str = "knn_page_short";

/// Non-overlapping timings for one vector or keyword store operation, in milliseconds.
#[derive(Debug, Clone, Default)]
pub struct SearchTimings {
    pub lock_wait_ms: f64,
    pub knn_ms: f64,
    /// Filter compilation, SQL construction, and statement preparation.
    pub knn_prepare_ms: f64,
    /// Query initiation and every SQLite row step.
    pub knn_query_ms: f64,
    /// Column extraction, payload JSON parsing, and SearchHit construction.
    pub knn_row_read_ms: f64,
    /// Raw KNN-page candidates; None when outer filtering yields no rows to carry the count.
    pub knn_candidate_rows: Option<u64>,
    /// Candidate rows remaining after outer filtering and LIMIT.
    pub knn_filtered_candidate_rows: Option<u64>,
    /// COUNT/EXPLAIN collection time, available only after the slow-KNN threshold is met.
    pub knn_diagnostics_ms: Option<f64>,
    /// Collection row count, available only after the slow-KNN threshold is met.
    pub collection_rows: Option<u64>,
    /// SQLite plan detail text, available only after the slow-KNN threshold is met.
    pub knn_query_plan: Option<String>,
    pub fts_ms: f64,
    pub exact_scan_ms: f64,
    pub exact_scan: bool,
    pub exact_scan_reason: Option<&'static str>,
}

/// Receives one snapshot per vector search and one per keyword search.
pub type SearchObserver = Arc<dyn Fn(&SearchTimings) + Send + Sync>;
