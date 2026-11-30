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
    observed_store_at(path, DIMS)
}

/// Same observer wiring at an arbitrary width: the product-dimension reproduction cannot use the
/// 8-dimension default fixture.
fn observed_store_at(path: &Path, dims: usize) -> (SqliteVecStore, Arc<Mutex<Vec<SearchTimings>>>) {
    let store = SqliteVecStore::new(open_db(path).expect("open store"), "memories", dims)
        .expect("new store");
    let timings = Arc::new(Mutex::new(Vec::new()));
    let observed = timings.clone();
    let store = store.with_search_observer(move |timing| {
        observed
            .lock()
            .expect("timing snapshots")
            .push(timing.clone());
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

/// Deterministic product-shaped vector (same generator as `bin/perf.rs`) at the dimensions the
/// desktop build actually runs, so a reproduction is not an 8-dimension toy.
fn wide_vec_for(id: u64, dims: usize) -> Vec<f32> {
    (0..dims)
        .map(|i| {
            let x = (id.wrapping_mul(2654435761) ^ (i as u64).wrapping_mul(40503)) % 2000;
            (x as f32 - 1000.0) / 1000.0
        })
        .collect()
}

fn bounded_env(name: &str, default: usize, low: usize, high: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(low, high)
}

fn percentile(mut samples: Vec<f64>, fraction: f64) -> f64 {
    samples.sort_by(|a, b| a.partial_cmp(b).expect("no NaN samples"));
    let index = ((samples.len() as f64 * fraction).ceil() as usize)
        .saturating_sub(1)
        .min(samples.len() - 1);
    samples[index]
}

fn report_json(label: &str, timing: &SearchTimings, elapsed_ms: f64) -> String {
    json!({
        "case": label,
        "elapsed_ms": elapsed_ms,
        "lock_wait_ms": timing.lock_wait_ms,
        "knn_ms": timing.knn_ms,
        "knn_prepare_ms": timing.knn_prepare_ms,
        "knn_query_ms": timing.knn_query_ms,
        "knn_row_read_ms": timing.knn_row_read_ms,
        "knn_candidate_rows": timing.knn_candidate_rows,
        "knn_filtered_candidate_rows": timing.knn_filtered_candidate_rows,
        "knn_diagnostics_ms": timing.knn_diagnostics_ms,
        "collection_rows": timing.collection_rows,
        "knn_query_plan": timing.knn_query_plan,
        "exact_scan": timing.exact_scan,
        "exact_scan_ms": timing.exact_scan_ms,
        "exact_scan_reason": timing.exact_scan_reason,
    })
    .to_string()
}

/// Product-dimension reproduction. The point is to observe real numbers on this machine, not to
/// prove a latency floor: whether the 1000 ms diagnostics threshold is naturally reached is
/// reported, never asserted.
#[tokio::test]
#[ignore = "release-only reproduction at product dimensions"]
async fn real_dimensional_search_reports_full_snapshot() {
    let dims = bounded_env("KNN_TEST_DIMS", 1536, 8, 4096);
    let rows = bounded_env("KNN_TEST_ROWS", 10_000, 100, 200_000);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("wide.db");
    let (store, timings) = observed_store_at(&path, dims);

    for chunk in (0..rows).collect::<Vec<_>>().chunks(2_000) {
        let records: Vec<VectorRecord> = chunk
            .iter()
            .map(|&id| {
                let mut document = JsonMap::new();
                document.insert(
                    "user_id".into(),
                    json!(if id % 10 == 0 { "target" } else { "u" }),
                );
                document.insert("data".into(), json!(format!("memory number {id}")));
                document.insert(
                    "text_lemmatized".into(),
                    json!(format!("memory number {id}")),
                );
                VectorRecord {
                    id: format!("m{id}"),
                    vector: wide_vec_for(id as u64, dims),
                    payload: document,
                }
            })
            .collect();
        store.insert(records).await.expect("insert fixture");
    }

    let query = wide_vec_for(999_999, dims);
    let all = JsonMap::new();
    let scope_ok = json!({"user_id": "target"}).as_object().unwrap().clone();
    // Few matching rows behind a payload-only filter: the KNN page cannot satisfy the limit,
    // so the exact-scan fallback takes over.
    let narrow = json!({"data": "memory number 7"})
        .as_object()
        .unwrap()
        .clone();

    println!("reproduction: rows={rows} dims={dims}");
    let mut natural_threshold_reached = false;
    for (label, filters) in [
        ("ordinary", &all),
        ("scope filter", &scope_ok),
        ("payload fallback", &narrow),
    ] {
        let started = Instant::now();
        let hits = store
            .search("q", &query, 50, filters)
            .await
            .expect("reproduction search");
        let elapsed = millis(started);
        let timing = latest(&timings);
        assert_well_formed(&timing, elapsed);
        if timing.knn_ms >= 1000.0 {
            natural_threshold_reached = true;
            assert!(
                timing.knn_diagnostics_ms.is_some(),
                "{label}: a threshold-crossing KNN must be diagnosed: {timing:?}"
            );
            assert!(timing.collection_rows.is_some(), "{label}");
            assert!(timing.knn_query_plan.is_some(), "{label}");
        }
        println!(
            "{} hits={}",
            report_json(label, &timing, elapsed),
            hits.len()
        );
    }
    println!("natural_threshold_reached={natural_threshold_reached}");
    println!(
        "note: the reported 4015 ms request is {}reproduced by this synthetic fixture",
        if natural_threshold_reached {
            ""
        } else {
            "NOT "
        }
    );
}

/// Observer-side cost only: same fixture, three Stores differing solely in whether they have no
/// observer, a no-op observer, or a snapshot-collecting observer. This is not the cost of the M1
/// instrumentation as a whole — the timing work happens either way.
#[tokio::test]
#[ignore = "release-only observer cost measurement"]
async fn observer_callback_cost_is_isolated() {
    let dims = bounded_env("KNN_TEST_DIMS", 1536, 8, 4096);
    let rows = bounded_env("KNN_OBSERVER_ROWS", 2_000, 100, 50_000);
    let iterations = bounded_env("KNN_OBSERVER_ITERATIONS", 20, 5, 200);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("observer-cost.db");

    let writer = SqliteVecStore::new(open_db(&path).expect("open writer"), "memories", dims)
        .expect("new writer");
    for chunk in (0..rows).collect::<Vec<_>>().chunks(2_000) {
        let records: Vec<VectorRecord> = chunk
            .iter()
            .map(|&id| {
                let mut document = JsonMap::new();
                document.insert(
                    "user_id".into(),
                    json!(if id % 10 == 0 { "target" } else { "u" }),
                );
                document.insert("data".into(), json!(format!("memory number {id}")));
                VectorRecord {
                    id: format!("m{id}"),
                    vector: wide_vec_for(id as u64, dims),
                    payload: document,
                }
            })
            .collect();
        writer.insert(records).await.expect("insert fixture");
    }
    drop(writer);

    let plain = SqliteVecStore::new(open_db(&path).expect("open plain"), "memories", dims)
        .expect("new plain");
    let noop = SqliteVecStore::new(open_db(&path).expect("open noop"), "memories", dims)
        .expect("new noop")
        .with_search_observer(|_| {});
    let (collecting, timings) = observed_store_at(&path, dims);

    let query = wide_vec_for(123_456, dims);
    let filters = JsonMap::new();
    // Warmup: the first query on each connection pays page-cache cost.
    for store in [&plain, &noop, &collecting] {
        let _ = store
            .search("q", &query, 50, &filters)
            .await
            .expect("warmup");
    }

    let mut plain_samples = Vec::with_capacity(iterations);
    let mut noop_samples = Vec::with_capacity(iterations);
    let mut collect_samples = Vec::with_capacity(iterations);
    for round in 0..iterations {
        // Rotate the order so a monotonic machine drift cannot favour one group.
        let order: [&SqliteVecStore; 3] = match round % 3 {
            0 => [&plain, &noop, &collecting],
            1 => [&noop, &collecting, &plain],
            _ => [&collecting, &plain, &noop],
        };
        let mut expected: Option<Vec<String>> = None;
        for store in order {
            let started = Instant::now();
            let hits = store
                .search("q", &query, 50, &filters)
                .await
                .expect("search");
            let elapsed = millis(started);
            let ids: Vec<String> = hits.iter().map(|hit| hit.id.clone()).collect();
            match &expected {
                Some(expected) => assert_eq!(*expected, ids, "observer changed the result page"),
                None => expected = Some(ids),
            }
            if std::ptr::eq(store, &plain) {
                plain_samples.push(elapsed);
            } else if std::ptr::eq(store, &noop) {
                noop_samples.push(elapsed);
            } else {
                collect_samples.push(elapsed);
            }
        }
    }

    println!("observer cost: rows={rows} dims={dims} iterations={iterations}");
    for (label, samples) in [
        ("no_observer", plain_samples),
        ("noop_observer", noop_samples),
        ("collecting_observer", collect_samples),
    ] {
        println!(
            "{}",
            json!({
                "case": label,
                "p50_ms": percentile(samples.clone(), 0.50),
                "p95_ms": percentile(samples.clone(), 0.95),
                "samples": samples.len(),
            })
        );
    }
    let snapshots = timings.lock().expect("timing snapshots").len();
    println!(
        "{}",
        json!({"case": "snapshot_count", "snapshots": snapshots})
    );
    assert!(
        snapshots >= iterations,
        "every collecting search must notify"
    );
}
