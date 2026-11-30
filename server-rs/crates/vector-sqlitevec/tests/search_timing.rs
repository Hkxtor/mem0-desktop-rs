//! Release-only reproductions for the SEARCH timing breakdown.
//!
//! These tests intentionally use a larger fixture than the default Store tests. They are
//! ignored in normal test runs; invoke them with `--release -- --ignored --nocapture`.

use mem0_core::traits::VectorStore;
use mem0_core::types::{JsonMap, VectorRecord};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use vector_sqlitevec::{open_db, SearchTimings, SqliteVecStore, EXACT_SCAN_KNN_PAGE_SHORT};

const DIMS: usize = 8;

fn vec(seed: u64) -> Vec<f32> {
    let mut x = seed;
    (0..DIMS)
        .map(|_| {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((x >> 33) as f32 / u32::MAX as f32) * 2.0 - 1.0
        })
        .collect()
}

fn record(id: &str, seed: u64, payload: JsonMap) -> VectorRecord {
    VectorRecord {
        id: id.to_string(),
        vector: vec(seed),
        payload,
    }
}

fn payload(index: u64) -> JsonMap {
    let mut payload = JsonMap::new();
    payload.insert(
        "user_id".into(),
        Value::String(if index < 7 { "rare" } else { "common" }.into()),
    );
    payload.insert("data".into(), Value::String(format!("coffee fact {index}")));
    payload.insert(
        "text_lemmatized".into(),
        Value::String("coffee fact".into()),
    );
    if index < 7 {
        payload.insert("tag".into(), Value::String("rare-tag".into()));
    }
    payload
}

fn observed_store(path: &Path) -> (SqliteVecStore, Arc<Mutex<Vec<SearchTimings>>>) {
    let store = SqliteVecStore::new(open_db(path).expect("open store"), "memories", DIMS)
        .expect("new store");
    let timings = Arc::new(Mutex::new(Vec::new()));
    let observed = timings.clone();
    let store = store.with_search_observer(move |timing| {
        observed.lock().expect("timing snapshots").push(timing.clone());
    });
    (store, timings)
}

fn millis(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn assert_well_formed(timing: &SearchTimings, elapsed_ms: f64) {
    for value in [
        timing.lock_wait_ms,
        timing.knn_ms,
        timing.knn_prepare_ms,
        timing.knn_query_ms,
        timing.knn_row_read_ms,
        timing.fts_ms,
        timing.exact_scan_ms,
    ] {
        assert!(value.is_finite() && value >= 0.0, "bad timing: {timing:?}");
    }
    assert!(
        !(timing.knn_ms > 0.0 && timing.fts_ms > 0.0),
        "vector and FTS execution must be separate: {timing:?}"
    );
    let knn_parts = timing.knn_prepare_ms + timing.knn_query_ms + timing.knn_row_read_ms;
    assert!(
        (timing.knn_ms - knn_parts).abs() < 1e-6,
        "KNN total must be the sum of its parts: {timing:?}"
    );
    assert_eq!(timing.exact_scan_ms > 0.0, timing.exact_scan);
    if timing.exact_scan {
        assert!(timing.exact_scan_reason.is_some());
    } else {
        assert_eq!(timing.exact_scan_reason, None);
    }
    if let Some(ms) = timing.knn_diagnostics_ms {
        assert!(ms.is_finite() && ms >= 0.0, "{timing:?}");
    }
    if let (Some(raw), Some(filtered)) = (
        timing.knn_candidate_rows,
        timing.knn_filtered_candidate_rows,
    ) {
        assert!(filtered <= raw, "{timing:?}");
    }
    let accounted = timing.lock_wait_ms
        + timing.knn_ms
        + timing.fts_ms
        + timing.exact_scan_ms
        + timing.knn_diagnostics_ms.unwrap_or(0.0);
    assert!(
        accounted <= elapsed_ms + 1.0,
        "snapshot {timing:?} exceeds the outer operation {elapsed_ms:.3}ms"
    );
}

fn latest(timings: &Arc<Mutex<Vec<SearchTimings>>>) -> SearchTimings {
    timings
        .lock()
        .expect("timing snapshots")
        .last()
        .cloned()
        .expect("one timing snapshot")
}

#[tokio::test]
#[ignore]
async fn slow_search_reproduction_reports_distinct_stages() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("slow.db");
    let (store, timings) = observed_store(&path);
    let records = (0..3_000)
        .map(|i| record(&format!("m{i}"), i + 1, payload(i)))
        .collect();
    store.insert(records).await.expect("insert fixture");

    let started = Instant::now();
    let ordinary = store
        .search(
            "q",
            &vec(42),
            50,
            &json!({"user_id": "rare"}).as_object().unwrap().clone(),
        )
        .await
        .expect("ordinary search");
    let ordinary_elapsed = millis(started);
    assert_eq!(ordinary.len(), 7);
    let ordinary_timing = latest(&timings);
    assert!(ordinary_timing.knn_ms > 0.0);
    assert_eq!(ordinary_timing.exact_scan_ms, 0.0);
    assert!(!ordinary_timing.exact_scan);
    assert_well_formed(&ordinary_timing, ordinary_elapsed);
    println!("ordinary SEARCH: {ordinary_timing:?}");

    let started = Instant::now();
    let fallback = store
        .search(
            "q",
            &vec(42),
            50,
            &json!({"tag": "rare-tag"}).as_object().unwrap().clone(),
        )
        .await
        .expect("fallback search");
    let fallback_elapsed = millis(started);
    assert_eq!(fallback.len(), 7);
    let fallback_timing = latest(&timings);
    assert!(fallback_timing.knn_ms > 0.0);
    assert!(fallback_timing.exact_scan_ms > 0.0);
    assert!(fallback_timing.exact_scan_ms >= fallback_timing.knn_ms);
    assert!(fallback_timing.exact_scan);
    assert_eq!(
        fallback_timing.exact_scan_reason,
        Some(EXACT_SCAN_KNN_PAGE_SHORT)
    );
    assert_well_formed(&fallback_timing, fallback_elapsed);
    println!("fallback SEARCH: {fallback_timing:?}");

    let started = Instant::now();
    let fts = store
        .keyword_search("coffee", 10, &JsonMap::new())
        .await
        .expect("FTS search")
        .expect("FTS support");
    let fts_elapsed = millis(started);
    assert_eq!(fts.len(), 10);
    let fts_timing = latest(&timings);
    assert_eq!(fts_timing.knn_ms, 0.0);
    assert!(fts_timing.fts_ms > 0.0);
    assert_well_formed(&fts_timing, fts_elapsed);
    println!("FTS SEARCH: {fts_timing:?}");
}

#[tokio::test]
#[ignore]
async fn wal_writer_does_not_block_reader() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wal.db");
    let (store, timings) = observed_store(&path);
    store
        .insert(vec![record("m0", 1, payload(0))])
        .await
        .expect("insert fixture");

    let writer = open_db(&path).expect("open writer");
    writer
        .execute_batch("BEGIN IMMEDIATE")
        .expect("begin external writer");
    let result = store.search("q", &vec(42), 1, &JsonMap::new()).await;
    writer.execute_batch("ROLLBACK").expect("rollback writer");
    let hits = result.expect("WAL reader must finish while writer is open");
    assert_eq!(hits.len(), 1);

    let snapshots = timings.lock().expect("timing snapshots");
    assert_eq!(snapshots.len(), 1);
    let timing = &snapshots[0];
    assert!(timing.knn_ms > 0.0);
    assert!(!timing.exact_scan);
}
