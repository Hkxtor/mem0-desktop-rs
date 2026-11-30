//! Where an operation's time went.
//!
//! The Requests page already showed a total, which answers "was that slow?" and not "slow where?".
//! An add spends its time in three places that fail for different reasons — the model extracting,
//! the embedder vectorizing, the classifier tagging — and the retry advice differs for each
//! (add keys, pick a faster embedder, turn classification off).
//!
//! Timing happens *above* the clients, in delegating wrappers, so the fork needs no changes and
//! every wrapper already in the chain (key pooling, the failed-embed log) keeps working.
//!
//! # Why a task-local
//!
//! The wrapped clients are built once per configuration and live inside `Memory` for the life of
//! the process, so they cannot hold per-request state. A task-local counter is created by
//! [`measure`] around the handler body, so it is per-request by construction and gone when the
//! request is.
//!
//! Spawned tasks do **not** inherit it, and that is now the whole story for classification:
//! tagging moved to a background worker ([`crate::classify_queue`]), so it does not happen
//! inside any request and records nothing here. `classify_ms` stays in the shape at 0 — the
//! Requests page keeps its four segments, and dropping the key would move every golden file.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use mem0::{Embedder, GenerateOptions, Llm, MemoryAction, Message, Result};
use serde_json::{json, Value};
use vector_sqlitevec::SearchTimings;

/// Time attributed to each stage of one operation, in milliseconds.
#[derive(Debug, Clone, Default)]
pub struct StageTimers {
    pub llm_ms: f64,
    pub embed_ms: f64,
    pub classify_ms: f64,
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

tokio::task_local! {
    /// The counter of the operation currently running on this task, when it is being measured.
    static STAGES: Arc<Mutex<StageTimers>>;
}

fn millis(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// Add to the current operation's counter, if it is being measured.
///
/// Silent when it is not: a retry loop and a spawned classify task both drive the same clients
/// outside any measured scope, and bookkeeping must never fail a call.
fn add(f: impl FnOnce(&mut StageTimers)) {
    let _ = STAGES.try_with(|timers| {
        if let Ok(mut t) = timers.lock() {
            f(&mut t);
        }
    });
}

/// Note time spent waiting on the model.
pub fn add_llm_ms(ms: f64) {
    add(|t| t.llm_ms += ms);
}

/// Note time spent waiting on the embedder.
pub fn add_embed_ms(ms: f64) {
    add(|t| t.embed_ms += ms);
}

/// Add one vector-store snapshot without overwriting an earlier KNN or FTS snapshot.
pub fn add_search_timings(timings: &SearchTimings) {
    add(|t| {
        t.lock_wait_ms += timings.lock_wait_ms;
        t.knn_ms += timings.knn_ms;
        t.knn_prepare_ms += timings.knn_prepare_ms;
        t.knn_query_ms += timings.knn_query_ms;
        t.knn_row_read_ms += timings.knn_row_read_ms;
        if timings.knn_candidate_rows.is_some() {
            t.knn_candidate_rows = timings.knn_candidate_rows;
        }
        if timings.knn_filtered_candidate_rows.is_some() {
            t.knn_filtered_candidate_rows = timings.knn_filtered_candidate_rows;
        }
        if let Some(ms) = timings.knn_diagnostics_ms {
            *t.knn_diagnostics_ms.get_or_insert(0.0) += ms;
        }
        if timings.collection_rows.is_some() {
            t.collection_rows = timings.collection_rows;
        }
        if timings.knn_query_plan.is_some() {
            t.knn_query_plan.clone_from(&timings.knn_query_plan);
        }
        t.fts_ms += timings.fts_ms;
        t.exact_scan_ms += timings.exact_scan_ms;
        t.exact_scan |= timings.exact_scan;
        if t.exact_scan_reason.is_none() {
            t.exact_scan_reason = timings.exact_scan_reason;
        }
    });
}

/// Run an operation body with a fresh counter and report where its time went.
///
/// The returned `stages` is JSON ready for the column, or `None` when nothing was recorded — a
/// read or a delete never calls a model, and a breakdown that is entirely "other" says less than
/// the total already does.
///
/// `other_ms` is what is left of this body's own wall clock after client calls and the
/// vector-search segments. It covers work such as uninstrumented vector-store writes and history
/// writes. It is clamped at zero because the pieces are measured on slightly different clocks and
/// rounding can make the sum exceed the whole by a fraction of a millisecond.
pub async fn measure<F, T>(body: F) -> (T, Option<Value>)
where
    F: Future<Output = T>,
{
    let timers = Arc::new(Mutex::new(StageTimers::default()));
    let started = Instant::now();
    let out = STAGES.scope(timers.clone(), body).await;
    let total_ms = millis(started);
    let stages = timers.lock().map(|t| t.clone()).unwrap_or_default();
    if stages.llm_ms == 0.0
        && stages.embed_ms == 0.0
        && stages.classify_ms == 0.0
        && stages.lock_wait_ms == 0.0
        && stages.knn_ms == 0.0
        && stages.knn_prepare_ms == 0.0
        && stages.knn_query_ms == 0.0
        && stages.knn_row_read_ms == 0.0
        && stages.knn_candidate_rows.is_none()
        && stages.knn_filtered_candidate_rows.is_none()
        && stages.knn_diagnostics_ms.is_none()
        && stages.collection_rows.is_none()
        && stages.knn_query_plan.is_none()
        && stages.fts_ms == 0.0
        && stages.exact_scan_ms == 0.0
        && !stages.exact_scan
        && stages.exact_scan_reason.is_none()
    {
        return (out, None);
    }
    let other_ms = other_ms(total_ms, &stages);
    (
        out,
        Some(json!({
            "llm_ms": round(stages.llm_ms),
            "embed_ms": round(stages.embed_ms),
            "classify_ms": round(stages.classify_ms),
            "lock_wait_ms": round(stages.lock_wait_ms),
            "knn_ms": round(stages.knn_ms),
            "knn_prepare_ms": round(stages.knn_prepare_ms),
            "knn_query_ms": round(stages.knn_query_ms),
            "knn_row_read_ms": round(stages.knn_row_read_ms),
            "knn_candidate_rows": stages.knn_candidate_rows,
            "knn_filtered_candidate_rows": stages.knn_filtered_candidate_rows,
            "knn_diagnostics_ms": stages.knn_diagnostics_ms.map(round),
            "collection_rows": stages.collection_rows,
            "knn_query_plan": stages.knn_query_plan,
            "fts_ms": round(stages.fts_ms),
            "exact_scan_ms": round(stages.exact_scan_ms),
            "exact_scan": stages.exact_scan,
            "exact_scan_reason": stages.exact_scan_reason,
            "other_ms": round(other_ms),
        })),
    )
}

fn other_ms(total_ms: f64, stages: &StageTimers) -> f64 {
    (total_ms
        - stages.llm_ms
        - stages.embed_ms
        - stages.classify_ms
        - stages.lock_wait_ms
        - stages.knn_ms
        - stages.fts_ms
        - stages.exact_scan_ms
        - stages.knn_diagnostics_ms.unwrap_or(0.0))
    .max(0.0)
}

/// One decimal: milliseconds with more precision than that are noise from the clock, and the
/// column is read by a person.
fn round(ms: f64) -> f64 {
    (ms * 10.0).round() / 10.0
}

/// A model client that notes how long each call took.
pub struct TimingLlm {
    inner: Box<dyn Llm>,
}

impl TimingLlm {
    pub fn new(inner: Box<dyn Llm>) -> Self {
        Self { inner }
    }
}

#[async_trait::async_trait]
impl Llm for TimingLlm {
    async fn generate(&self, messages: &[Message], options: &GenerateOptions) -> Result<String> {
        let started = Instant::now();
        let out = self.inner.generate(messages, options).await;
        // Counted whether it worked or not: time spent on a call that then failed is still time
        // the operator waited.
        add_llm_ms(millis(started));
        out
    }
}

/// An embedder that notes how long each call took.
pub struct TimingEmbedder {
    inner: Box<dyn Embedder>,
}

impl TimingEmbedder {
    pub fn new(inner: Box<dyn Embedder>) -> Self {
        Self { inner }
    }
}

#[async_trait::async_trait]
impl Embedder for TimingEmbedder {
    async fn embed(&self, text: &str, action: MemoryAction) -> Result<Vec<f32>> {
        let started = Instant::now();
        let out = self.inner.embed(text, action).await;
        add_embed_ms(millis(started));
        out
    }

    /// Forwarded, not inherited: the trait's default loops over [`Embedder::embed`], which would
    /// turn one batched request back into one request per entry (see `pooled::PooledEmbedder`,
    /// which overrides it for the same reason).
    async fn embed_batch(&self, texts: &[String], action: MemoryAction) -> Result<Vec<Vec<f32>>> {
        let started = Instant::now();
        let out = self.inner.embed_batch(texts, action).await;
        add_embed_ms(millis(started));
        out
    }

    fn dims(&self) -> usize {
        self.inner.dims()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Stands in for a slow provider without needing a server.
    fn sleep_ms(ms: u64) -> impl Future<Output = ()> {
        tokio::time::sleep(std::time::Duration::from_millis(ms))
    }

    #[tokio::test]
    async fn a_measured_body_reports_the_stage_it_spent_time_in() {
        let (_, stages) = measure(async {
            let started = Instant::now();
            sleep_ms(60).await;
            add_llm_ms(millis(started));
            let started = Instant::now();
            sleep_ms(30).await;
            add_embed_ms(millis(started));
        })
        .await;
        let stages = stages.expect("two stages were recorded");
        assert!(stages["llm_ms"].as_f64().unwrap() >= 55.0, "{stages}");
        assert!(stages["embed_ms"].as_f64().unwrap() >= 25.0, "{stages}");
        assert_eq!(stages["classify_ms"], 0.0);
        assert!(stages["other_ms"].as_f64().unwrap() >= 0.0, "{stages}");
    }

    #[tokio::test]
    async fn search_snapshots_accumulate_without_leaking_into_the_next_operation() {
        let vector = SearchTimings {
            lock_wait_ms: 1.0,
            knn_ms: 2.0,
            knn_prepare_ms: 0.5,
            knn_query_ms: 1.0,
            knn_row_read_ms: 0.5,
            knn_candidate_rows: Some(10),
            knn_filtered_candidate_rows: Some(2),
            knn_diagnostics_ms: Some(0.25),
            collection_rows: Some(100),
            knn_query_plan: Some("SEARCH memories".into()),
            exact_scan_ms: 1.0,
            exact_scan: true,
            exact_scan_reason: Some(vector_sqlitevec::EXACT_SCAN_KNN_PAGE_SHORT),
            ..SearchTimings::default()
        };
        let keyword = SearchTimings {
            lock_wait_ms: 0.5,
            fts_ms: 1.5,
            ..SearchTimings::default()
        };
        let (_, stages) = measure(async {
            sleep_ms(30).await;
            add_search_timings(&vector);
            add_search_timings(&keyword);
        })
        .await;
        let stages = stages.expect("search stages were recorded");
        assert_eq!(stages["lock_wait_ms"], 1.5);
        assert_eq!(stages["knn_ms"], 2.0);
        assert_eq!(stages["knn_prepare_ms"], 0.5);
        assert_eq!(stages["knn_query_ms"], 1.0);
        assert_eq!(stages["knn_row_read_ms"], 0.5);
        assert_eq!(stages["knn_candidate_rows"], 10);
        assert_eq!(stages["knn_filtered_candidate_rows"], 2);
        assert_eq!(stages["knn_diagnostics_ms"], 0.3);
        assert_eq!(stages["collection_rows"], 100);
        assert_eq!(stages["knn_query_plan"], "SEARCH memories");
        assert_eq!(stages["fts_ms"], 1.5);
        assert_eq!(stages["exact_scan_ms"], 1.0);
        assert_eq!(stages["exact_scan"], true);
        assert_eq!(
            stages["exact_scan_reason"].as_str(),
            Some(vector_sqlitevec::EXACT_SCAN_KNN_PAGE_SHORT)
        );
        assert!(stages["other_ms"].as_f64().unwrap() > 0.0);
        let serialized = stages.to_string();
        for sensitive in [
            "sensitive-filter-value",
            "sensitive-payload-value",
            "sensitive query text",
        ] {
            assert!(!serialized.contains(sensitive));
        }

        let (_, next) = measure(async {}).await;
        assert!(next.is_none(), "a fresh operation must start at zero");
    }

    #[test]
    fn other_time_subtracts_every_search_stage_once() {
        let stages = StageTimers {
            llm_ms: 10.0,
            embed_ms: 5.0,
            classify_ms: 1.0,
            lock_wait_ms: 2.0,
            knn_ms: 3.0,
            knn_prepare_ms: 1.0,
            knn_query_ms: 1.0,
            knn_row_read_ms: 1.0,
            knn_candidate_rows: Some(10),
            knn_filtered_candidate_rows: Some(3),
            knn_diagnostics_ms: Some(2.0),
            collection_rows: None,
            knn_query_plan: None,
            fts_ms: 4.0,
            exact_scan_ms: 5.0,
            exact_scan: true,
            exact_scan_reason: Some(vector_sqlitevec::EXACT_SCAN_KNN_PAGE_SHORT),
        };
        assert_eq!(other_ms(50.0, &stages), 18.0);
        assert_eq!(other_ms(1.0, &stages), 0.0);
    }

    #[tokio::test]
    async fn a_body_that_never_calls_a_model_reports_nothing() {
        let (out, stages) = measure(async {
            sleep_ms(5).await;
            7
        })
        .await;
        assert_eq!(out, 7);
        assert!(
            stages.is_none(),
            "a breakdown of all-other says less than the total already does"
        );
    }

    #[tokio::test]
    async fn recording_outside_a_measured_body_is_silently_dropped() {
        // No panic, no counter: the failed-add retry loop and the background classification
        // worker call the same wrapped clients with nothing measuring them.
        add_llm_ms(100.0);
        add_embed_ms(100.0);
        add_search_timings(&SearchTimings {
            lock_wait_ms: 100.0,
            ..SearchTimings::default()
        });
    }

    #[tokio::test]
    async fn two_operations_on_two_tasks_do_not_share_a_counter() {
        // The whole point of a task-local: both bodies sleep the same amount, and each must
        // report its own time rather than the sum of the two.
        let calls = Arc::new(AtomicUsize::new(0));
        let one = {
            let calls = calls.clone();
            tokio::spawn(async move {
                measure(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let started = Instant::now();
                    sleep_ms(50).await;
                    add_llm_ms(millis(started));
                })
                .await
                .1
            })
        };
        let two = {
            let calls = calls.clone();
            tokio::spawn(async move {
                measure(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let started = Instant::now();
                    sleep_ms(50).await;
                    add_llm_ms(millis(started));
                })
                .await
                .1
            })
        };
        let (a, b) = (one.await.unwrap().unwrap(), two.await.unwrap().unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        for stages in [&a, &b] {
            let llm = stages["llm_ms"].as_f64().unwrap();
            assert!(llm >= 45.0, "{stages}");
            assert!(
                llm < 100.0,
                "each operation must report only its own call, not both: {stages}"
            );
        }
    }
}
