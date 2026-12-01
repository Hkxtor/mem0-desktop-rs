//! `SqliteVecStore`: mem0-rs `VectorStore` over a sqlite-vec `vec0` virtual table.
//!
//! One row per memory: `memory_id` (primary key), `embedding` (fixed-width cosine
//! vector), `payload` (full mem0 payload as JSON text). Filters compile to
//! `json_extract(payload, '$.key')` predicates in `filters_sql`, so a filtered search
//! is an exact SQL scan — no ANN index can drop matches.

use async_trait::async_trait;
use mem0_core::error::{Mem0Error, Result};
use mem0_core::traits::VectorStore;
use mem0_core::types::{JsonMap, SearchHit, VectorRecord};
use rusqlite::{params, Connection, OptionalExtension};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;
use zerocopy::AsBytes;

use crate::filters_sql::compile_filters_v2;
use crate::search_timing::{SearchObserver, SearchTimings, EXACT_SCAN_KNN_PAGE_SHORT};

pub struct SqliteVecStore {
    conn: Mutex<Connection>,
    table: String,
    dims: usize,
    observer: Option<SearchObserver>,
}

/// How listings come back: newest first, id as the tiebreaker.
///
/// `created_at` is inside the JSON payload, and it is ISO-8601 with a `+00:00` offset, so a
/// lexicographic descending sort is a chronological one. Sorting on the id alone (what export
/// used to do) is stable but meaningless to a person looking for what they just added.
const NEWEST_FIRST: &str = "json_extract(payload, '$.created_at') DESC, memory_id";
const KNN_DIAGNOSTIC_THRESHOLD_MS: f64 = 1000.0;

impl SqliteVecStore {
    /// Install a synchronous observer for vector and keyword search timing snapshots.
    pub fn with_search_observer(
        mut self,
        observer: impl Fn(&SearchTimings) + Send + Sync + 'static,
    ) -> Self {
        self.observer = Some(Arc::new(observer));
        self
    }

    /// Test-only access to the shared connection (e.g. counting FTS rows).
    #[cfg(test)]
    pub(crate) fn conn_for_test(&self) -> &Mutex<Connection> {
        &self.conn
    }
}

impl SqliteVecStore {
    fn lock_conn(&self, timings: &mut SearchTimings) -> Result<MutexGuard<'_, Connection>> {
        let started = Instant::now();
        let guard = self.conn.lock().map_err(poisoned);
        timings.lock_wait_ms += millis(started);
        guard
    }

    fn emit_search_timings(&self, timings: &SearchTimings) {
        if let Some(observer) = &self.observer {
            observer(timings);
        }
    }

    async fn search_inner(
        &self,
        query: &str,
        vector: &[f32],
        top_k: usize,
        filters: &JsonMap,
        timings: &mut SearchTimings,
    ) -> Result<Vec<SearchHit>> {
        let (hits, needs_fallback) = self.search_sync(query, vector, top_k, filters, timings)?;
        if needs_fallback {
            timings.exact_scan = true;
            timings.exact_scan_reason = Some(EXACT_SCAN_KNN_PAGE_SHORT);
            self.exact_scan_search(vector, top_k, filters, timings)
                .await
        } else {
            Ok(hits)
        }
    }

    fn maybe_collect_knn_diagnostics(
        &self,
        conn: &Connection,
        sql: &str,
        params: &[Box<dyn rusqlite::types::ToSql>],
        knn_ms: f64,
        threshold_ms: f64,
        timings: &mut SearchTimings,
    ) {
        if knn_ms < threshold_ms {
            return;
        }
        let diagnostics_started = Instant::now();
        timings.collection_rows = conn
            .query_row(&format!("SELECT COUNT(*) FROM {}", self.table), [], |row| {
                row.get::<_, i64>(0)
            })
            .ok()
            .and_then(|count| u64::try_from(count).ok());
        timings.knn_query_plan = (|| {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).ok()?;
            let mut rows = stmt
                .query(rusqlite::params_from_iter(
                    params.iter().map(|b| b.as_ref()),
                ))
                .ok()?;
            let mut details = Vec::new();
            loop {
                match rows.next() {
                    Ok(Some(row)) => {
                        let detail = row.get::<_, String>(3).ok()?;
                        details.push(detail);
                    }
                    Ok(None) => break,
                    Err(_) => return None,
                }
            }
            if details.is_empty() {
                None
            } else {
                Some(details.join("\n"))
            }
        })();
        timings.knn_diagnostics_ms = Some(millis(diagnostics_started));
    }

    fn search_sync(
        &self,
        query: &str,
        vector: &[f32],
        top_k: usize,
        filters: &JsonMap,
        timings: &mut SearchTimings,
    ) -> Result<(Vec<SearchHit>, bool)> {
        self.search_sync_with_diagnostics_threshold(
            query,
            vector,
            top_k,
            filters,
            timings,
            KNN_DIAGNOSTIC_THRESHOLD_MS,
        )
    }

    fn search_sync_with_diagnostics_threshold(
        &self,
        _query: &str,
        vector: &[f32],
        top_k: usize,
        filters: &JsonMap,
        timings: &mut SearchTimings,
        diagnostics_threshold_ms: f64,
    ) -> Result<(Vec<SearchHit>, bool)> {
        self.check_dims(vector)?;
        let conn = self.lock_conn(timings)?;
        let out = (|| -> Result<(Vec<SearchHit>, bool)> {
            let prepare_started = Instant::now();
            let compiled = match compile_filters_v2(filters) {
                Ok(compiled) => compiled,
                Err(error) => {
                    timings.knn_prepare_ms += millis(prepare_started);
                    return Err(error);
                }
            };

            // Exact two-stage plan:
            //  1. KNN subquery bounded by k = expand_k (>= top_k), pre-filtered by the
            //     scope-column ops vec0 supports natively inside KNN.
            //  2. Outer query applies the remaining (payload-JSON) filters to the KNN page,
            //     then LIMIT top_k. If the outer filter removed too many rows (page came up
            //     short), fall back to a full exact scan so we never under-return.
            let expand_k = (top_k * 10).max(top_k) as i64;
            let knn_where = if compiled.knn_where.is_empty() {
                String::new()
            } else {
                format!(" AND ({})", compiled.knn_where)
            };
            let outer_where = if compiled.outer_where.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", compiled.outer_where)
            };

            // Parameter order: ?1 vector blob, then knn bind values, then k, then outer values.
            let _k_idx = 2 + compiled
                .bind_values
                .iter()
                .filter(|_| compiled.knn_where.contains('?'))
                .count();
            // Simpler and robust: use named-style positional binding via a single params vec
            // in textual order. Build SQL so placeholders appear in this order:
            //   ?1 = vector, ?2.. = knn filter values, ?N = k, then outer filter values.
            let knn_vals: Vec<&String> = {
                // values pushed while compiling knn_where come first in bind_values
                // (compile_filters_v2 pushes knn-safe values before outer ones only when
                // try_knn_safe ran first; to be safe we re-split by counting '?' in knn_where)
                let n = compiled.knn_where.matches('?').count();
                compiled.bind_values.iter().take(n).collect()
            };
            let outer_vals: Vec<&String> =
                compiled.bind_values.iter().skip(knn_vals.len()).collect();
            let k_idx = 2 + knn_vals.len();
            let outer_start = k_idx + 1;

            // `payload` is a metadata column of the same vec0 row, so the page already carries
            // it: joining the table back to itself would run one `memory_id` lookup per
            // candidate, and on vec0 that lookup costs ~2.6 ms at 4096 dims (it does not
            // resolve as a point read). Measured: 600 candidates took 1611 ms with the join and
            // 54 ms without it, with identical ids, order, distances and payloads.
            //
            // MATERIALIZED is required: without it SQLite pushes the outer LIMIT into the vec0
            // scan, which vec0 rejects ("Only LIMIT or 'k =?' can be provided, not both").
            let sql = format!(
                "WITH knn AS MATERIALIZED (\
           SELECT memory_id, distance, payload, COUNT(*) OVER () AS candidate_rows FROM {table} \
           WHERE embedding MATCH ?1{knn_where} AND k = ?{k_idx} \
         )\
         SELECT memory_id, distance, payload, candidate_rows FROM knn\
         {outer_where_with_idx} ORDER BY distance LIMIT ?{limit_idx}",
                table = self.table,
                outer_where_with_idx = if outer_where.is_empty() {
                    String::new()
                } else {
                    // shift outer placeholders to start at outer_start
                    let w = outer_where.clone();
                    // replace each '?' in order with ?{outer_start}, ?{outer_start+1}, ...
                    let mut idx = outer_start;
                    let mut out = String::new();
                    for ch in w.chars() {
                        if ch == '?' {
                            out.push_str(&format!("?{idx}"));
                            idx += 1;
                        } else {
                            out.push(ch);
                        }
                    }
                    out
                },
                limit_idx = outer_start + outer_vals.len(),
            );

            let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            params.push(Box::new(vector.as_bytes().to_vec()));
            for v in &knn_vals {
                params.push(Box::new((*v).clone()));
            }
            params.push(Box::new(expand_k));
            for v in &outer_vals {
                params.push(Box::new((*v).clone()));
            }
            params.push(Box::new(top_k as i64));

            let prepared = conn
                .prepare(&sql)
                .map_err(|e| Mem0Error::vector_store(format!("prepare search: {e}")));
            timings.knn_prepare_ms += millis(prepare_started);
            let mut stmt = prepared?;
            let query_started = Instant::now();
            let queried = stmt.query(rusqlite::params_from_iter(
                params.iter().map(|b| b.as_ref()),
            ));
            timings.knn_query_ms += millis(query_started);
            let mut rows = queried.map_err(|e| Mem0Error::vector_store(format!("search: {e}")))?;
            let mut hits = Vec::new();
            loop {
                let next_started = Instant::now();
                let next = rows.next();
                timings.knn_query_ms += millis(next_started);
                let row = next.map_err(|e| Mem0Error::vector_store(format!("search row: {e}")))?;
                let Some(row) = row else {
                    break;
                };
                let read_started = Instant::now();
                let read = (|| {
                    let id = row
                        .get::<_, String>(0)
                        .map_err(|e| Mem0Error::vector_store(format!("search row: {e}")))?;
                    let dist = row
                        .get::<_, f64>(1)
                        .map_err(|e| Mem0Error::vector_store(format!("search row: {e}")))?;
                    let payload = row
                        .get::<_, String>(2)
                        .map_err(|e| Mem0Error::vector_store(format!("search row: {e}")))?;
                    let candidate_rows = row
                        .get::<_, i64>(3)
                        .map_err(|e| Mem0Error::vector_store(format!("search row: {e}")))?;
                    let candidate_rows = u64::try_from(candidate_rows)
                        .map_err(|e| Mem0Error::vector_store(format!("search row: {e}")))?;
                    if timings.knn_candidate_rows.is_none() {
                        timings.knn_candidate_rows = Some(candidate_rows);
                    }
                    row_to_hit(id, dist, payload)
                })();
                timings.knn_row_read_ms += millis(read_started);
                hits.push(read?);
            }
            drop(rows);
            drop(stmt);
            timings.knn_filtered_candidate_rows = Some(hits.len() as u64);
            let knn_ms = timings.knn_prepare_ms + timings.knn_query_ms + timings.knn_row_read_ms;
            self.maybe_collect_knn_diagnostics(
                &conn,
                &sql,
                &params,
                knn_ms,
                diagnostics_threshold_ms,
                timings,
            );
            Ok((hits, !compiled.outer_where.is_empty()))
        })();
        timings.knn_ms += timings.knn_prepare_ms + timings.knn_query_ms + timings.knn_row_read_ms;
        drop(conn);
        let (hits, has_outer_filters) = out?;
        let short = has_outer_filters && hits.len() < top_k;
        Ok((hits, short))
    }

    /// Wrap an open connection and ensure the collection table exists at `dims` width.
    ///
    /// An existing table whose width differs from `dims` is an error when it holds rows
    /// (those vectors cannot be reinterpreted at a new width); an empty table is simply
    /// recreated at the new width, matching the Python DuckDB provider's behaviour.
    pub fn new(conn: Connection, collection: &str, dims: usize) -> Result<Self> {
        let table = sanitize_ident(collection);
        let store = Self {
            conn: Mutex::new(conn),
            table,
            dims,
            observer: None,
        };
        store.ensure_table()?;
        Ok(store)
    }

    fn ensure_table(&self) -> Result<()> {
        let conn = self.conn.lock().map_err(poisoned)?;
        // mem0's primary filter keys are the scope columns (user_id / agent_id / run_id /
        // session_id). Declaring them as vec0 *metadata columns* makes `=`/`!=`/`<`/`>`
        // constraints usable inside a KNN query (vec0 only supports those operators on
        // metadata columns); everything else stays in the JSON payload and is filtered
        // post-KNN inside the CTE, which is exact.
        let expected = format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS {} USING vec0(
                memory_id TEXT PRIMARY KEY,
                embedding float[{}] distance_metric=cosine,
                user_id TEXT,
                agent_id TEXT,
                run_id TEXT,
                session_id TEXT,
                payload TEXT
            )",
            self.table, self.dims
        );
        // vec0 tables cannot be altered; if the existing table has a different width and
        // holds rows, refuse rather than silently misreading old vectors.
        if let Some(width) = existing_width(&conn, &self.table)? {
            if width != self.dims {
                let rows: i64 = conn
                    .query_row(&format!("SELECT count(*) FROM {}", self.table), [], |r| {
                        r.get(0)
                    })
                    .unwrap_or(0);
                if rows > 0 {
                    return Err(Mem0Error::vector_store(format!(
                        "collection '{}' holds {rows} vectors at width {width} but config says {}; \
                         export and re-import to change dimensions",
                        self.table, self.dims
                    )));
                }
                conn.execute_batch(&format!("DROP TABLE IF EXISTS {}", self.table))
                    .map_err(|e| Mem0Error::vector_store(format!("drop old table: {e}")))?;
            }
        }
        conn.execute_batch(&expected)
            .map_err(|e| Mem0Error::vector_store(format!("create vec0 table: {e}")))?;
        // FTS5 keyword-search twin (M5/R8). vec0 exposes no rowid, so the FTS table
        // is independent and keyed by memory_id; backfill covers pre-M5 databases.
        crate::fts::ensure_fts(&conn, &self.table)?;
        crate::fts::backfill_fts(&conn, &self.table)?;
        Ok(())
    }

    fn check_dims(&self, vector: &[f32]) -> Result<()> {
        if vector.len() != self.dims {
            return Err(Mem0Error::vector_store(format!(
                "dimension mismatch: got {}, expected {}",
                vector.len(),
                self.dims
            )));
        }
        Ok(())
    }
}

/// Table names come from config, so quote defensively: allow only [A-Za-z0-9_] and
/// reject anything else rather than interpolating raw input into SQL.
fn sanitize_ident(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        "memories".to_string()
    } else {
        clean
    }
}

fn poisoned<T>(_: std::sync::PoisonError<T>) -> Mem0Error {
    Mem0Error::vector_store("connection mutex poisoned".to_string())
}

fn millis(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// Width of an existing vec0 table's embedding column, if the table exists.
fn existing_width(conn: &Connection, table: &str) -> Result<Option<usize>> {
    let sql = "SELECT sql FROM sqlite_master WHERE type IN ('table','shadow') AND name = ?1";
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| Mem0Error::vector_store(format!("introspect: {e}")))?;
    let row = stmt
        .query_row(params![table], |r| r.get::<_, String>(0))
        .optional()
        .map_err(|e| Mem0Error::vector_store(format!("introspect: {e}")))?;
    Ok(row.and_then(|ddl| {
        // embedding float[N] distance_metric=cosine
        let start = ddl.find("float[")? + "float[".len();
        let end = ddl[start..].find(']')? + start;
        ddl[start..end].parse::<usize>().ok()
    }))
}

/// Build a hit from a raw similarity score (no distance->similarity conversion).
/// Used by keyword_search where  is already a positive score.
pub(crate) fn row_to_hit_raw(id: String, score: f32, payload: String) -> Result<SearchHit> {
    let payload: JsonMap = serde_json::from_str(&payload)
        .map_err(|e| Mem0Error::vector_store(format!("payload is not valid JSON: {e}")))?;
    Ok(SearchHit { id, score, payload })
}

fn row_to_hit(id: String, distance: f64, payload: String) -> Result<SearchHit> {
    let payload: JsonMap = serde_json::from_str(&payload)
        .map_err(|e| Mem0Error::vector_store(format!("payload is not valid JSON: {e}")))?;
    Ok(SearchHit {
        id,
        // cosine distance in [0, 2] -> similarity in [-1, 1]; matches pgvector.rs' 1.0 - d
        score: (1.0 - distance) as f32,
        payload,
    })
}

#[async_trait]
impl VectorStore for SqliteVecStore {
    async fn insert(&self, records: Vec<VectorRecord>) -> Result<()> {
        let mut conn = self.conn.lock().map_err(poisoned)?;
        let tx = conn
            .transaction()
            .map_err(|e| Mem0Error::vector_store(format!("begin tx: {e}")))?;
        {
            let mut stmt = tx
                .prepare(&format!(
                    "INSERT OR REPLACE INTO {} (memory_id, embedding, user_id, agent_id, run_id, session_id, payload) VALUES (?, ?, ?, ?, ?, ?, ?)",
                    self.table
                ))
                .map_err(|e| Mem0Error::vector_store(format!("prepare insert: {e}")))?;
            for r in &records {
                self.check_dims(&r.vector)?;
                let payload = serde_json::to_string(&r.payload)
                    .map_err(|e| Mem0Error::vector_store(format!("serialize payload: {e}")))?;
                // Pull the scope columns out of the payload into their typed columns so
                // vec0 can use them in KNN WHERE; absent values bind as NULL.
                // vec0 rejects NULL for TEXT metadata columns, so absent scope values
                // bind as empty string (and "*" wildcard / != filters still behave:
                // "" IS NOT NULL is true, matching "key present" semantics closely enough
                // for the scope columns, which mem0 always sets when relevant).
                let scope = |k: &str| -> String {
                    r.payload
                        .get(k)
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                };
                stmt.execute(params![
                    r.id,
                    r.vector.as_bytes(),
                    scope("user_id"),
                    scope("agent_id"),
                    scope("run_id"),
                    scope("session_id"),
                    payload,
                ])
                .map_err(|e| Mem0Error::vector_store(format!("insert {}: {e}", r.id)))?;
                // Keep the FTS twin in sync (M5/R8): index the lemmatized text the
                // orchestrator stores in the payload.
                let lemm = r.payload.get("text_lemmatized").and_then(|v| v.as_str());
                crate::fts::fts_upsert(&tx, &self.table, &r.id, lemm)?;
            }
        }
        tx.commit()
            .map_err(|e| Mem0Error::vector_store(format!("commit tx: {e}")))?;
        Ok(())
    }

    async fn search(
        &self,
        query: &str,
        vector: &[f32],
        top_k: usize,
        filters: &JsonMap,
    ) -> Result<Vec<SearchHit>> {
        let mut timings = SearchTimings::default();
        // Do all SQLite work synchronously (the guard is !Send, so it must not live
        // across an await), then only await the fallback if needed.
        let out = self
            .search_inner(query, vector, top_k, filters, &mut timings)
            .await;
        self.emit_search_timings(&timings);
        out
    }

    async fn keyword_search(
        &self,
        query: &str,
        top_k: usize,
        filters: &JsonMap,
    ) -> Result<Option<Vec<SearchHit>>> {
        let mut timings = SearchTimings::default();
        let out = (|| -> Result<Option<Vec<SearchHit>>> {
            // FTS5 is always available (bundled with rusqlite), so we always answer
            // Some. The orchestrator fuses these BM25 scores with semantic scores.
            let conn = self.lock_conn(&mut timings)?;
            let fts_started = Instant::now();
            let hits = crate::fts::keyword_search(&conn, &self.table, query, top_k, filters);
            timings.fts_ms += millis(fts_started);
            Ok(Some(hits?))
        })();
        self.emit_search_timings(&timings);
        out
    }

    async fn get(&self, id: &str) -> Result<Option<SearchHit>> {
        let conn = self.conn.lock().map_err(poisoned)?;
        let payload: Option<String> = conn
            .query_row(
                &format!("SELECT payload FROM {} WHERE memory_id = ?1", self.table),
                params![id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| Mem0Error::vector_store(format!("get {id}: {e}")))?;
        Ok(payload
            .map(|p| row_to_hit(id.to_string(), 0.0, p))
            .transpose()?)
    }

    async fn update(
        &self,
        id: &str,
        vector: Option<Vec<f32>>,
        payload: Option<JsonMap>,
    ) -> Result<()> {
        let conn = self.conn.lock().map_err(poisoned)?;
        if let Some(v) = &vector {
            self.check_dims(v)?;
            conn.execute(
                &format!(
                    "UPDATE {} SET embedding = ?1 WHERE memory_id = ?2",
                    self.table
                ),
                params![v.as_bytes(), id],
            )
            .map_err(|e| Mem0Error::vector_store(format!("update vector {id}: {e}")))?;
        }
        if let Some(p) = &payload {
            let text = serde_json::to_string(p)
                .map_err(|e| Mem0Error::vector_store(format!("serialize payload: {e}")))?;
            conn.execute(
                &format!(
                    "UPDATE {} SET payload = ?1 WHERE memory_id = ?2",
                    self.table
                ),
                params![text, id],
            )
            .map_err(|e| Mem0Error::vector_store(format!("update payload {id}: {e}")))?;
            // Re-sync the FTS twin with the new payload's lemmatized text.
            let lemm = p.get("text_lemmatized").and_then(|v| v.as_str());
            crate::fts::fts_upsert(&conn, &self.table, id, lemm)?;
        }
        Ok(())
    }

    async fn delete(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().map_err(poisoned)?;
        conn.execute(
            &format!("DELETE FROM {} WHERE memory_id = ?1", self.table),
            params![id],
        )
        .map_err(|e| Mem0Error::vector_store(format!("delete {id}: {e}")))?;
        crate::fts::fts_delete(&conn, &self.table, id)?;
        Ok(())
    }

    async fn list(&self, filters: &JsonMap, limit: Option<usize>) -> Result<Vec<SearchHit>> {
        let conn = self.conn.lock().map_err(poisoned)?;
        let compiled = compile_filters_v2(filters)?;
        let where_sql = {
            let mut w = compiled.knn_where.clone();
            if !compiled.outer_where.is_empty() {
                if !w.is_empty() {
                    w.push_str(" AND ");
                }
                w.push_str(&compiled.outer_where);
            }
            w
        };
        let bind_values = compiled.bind_values;
        let where_clause = if where_sql.is_empty() {
            String::new()
        } else {
            format!("WHERE {where_sql}")
        };
        let limit = limit.unwrap_or(10_000) as i64;
        // Newest first, with the id as a tiebreaker. Without an order the caller gets an
        // arbitrary slice of the collection: `LIMIT 1000` over 4825 rows returned whichever
        // rows the virtual table happened to scan, so a memory added a minute ago could be
        // missing from the list while `/requests` said it was stored. The tiebreaker keeps
        // paged reads from repeating or dropping rows when two memories share a timestamp.
        let sql = format!(
            "SELECT memory_id, payload FROM {} {where_clause} ORDER BY {} LIMIT ?",
            self.table, NEWEST_FIRST
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| Mem0Error::vector_store(format!("prepare list: {e}")))?;
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        for v in &bind_values {
            params.push(Box::new(v.clone()));
        }
        params.push(Box::new(limit));
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(params.iter().map(|b| b.as_ref())),
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(|e| Mem0Error::vector_store(format!("list: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            let (id, payload) =
                row.map_err(|e| Mem0Error::vector_store(format!("list row: {e}")))?;
            // No distance was computed, so there is no similarity to report. Going through
            // `row_to_hit(id, 0.0, …)` turned that into score 1.0 and leaked a fabricated
            // `score` field into listings Python never emits.
            out.push(row_to_hit_raw(id, 0.0, payload)?);
        }
        Ok(out)
    }

    async fn category_counts(&self) -> Result<(std::collections::BTreeMap<String, u64>, u64)> {
        self.category_counts_sql()
    }

    async fn list_page(
        &self,
        filters: &JsonMap,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<SearchHit>, u64)> {
        self.list_page_sql(filters, offset, limit)
    }

    async fn delete_col(&self) -> Result<()> {
        let conn = self.conn.lock().map_err(poisoned)?;
        conn.execute(&format!("DELETE FROM {}", self.table), [])
            .map_err(|e| Mem0Error::vector_store(format!("delete_col: {e}")))?;
        conn.execute(
            &format!("DELETE FROM {}", crate::fts::fts_table(&self.table)),
            [],
        )
        .map_err(|e| Mem0Error::vector_store(format!("delete_col fts: {e}")))?;
        Ok(())
    }

    async fn reset(&self) -> Result<()> {
        let conn = self.conn.lock().map_err(poisoned)?;
        conn.execute_batch(&format!("DROP TABLE IF EXISTS {}", self.table))
            .map_err(|e| Mem0Error::vector_store(format!("drop: {e}")))?;
        conn.execute_batch(&format!(
            "DROP TABLE IF EXISTS {}",
            crate::fts::fts_table(&self.table)
        ))
        .map_err(|e| Mem0Error::vector_store(format!("drop fts: {e}")))?;
        drop(conn);
        self.ensure_table()
    }
}

impl SqliteVecStore {
    /// One page of a collection-wide listing, ordered by id so pages cannot overlap.
    ///
    /// Export walks the collection a page at a time. The plain listing has no `ORDER BY`, so
    /// paging over it would repeat and drop rows the moment SQLite chose a different scan order
    /// between two calls; `memory_id` is a UUID primary key and therefore stable across calls.
    /// The total comes from a separate `COUNT(*)` so a caller can tell "the whole collection"
    /// from "the first page of more".
    ///
    /// The SQL implementation of [`VectorStore::list_page`].
    fn list_page_sql(
        &self,
        filters: &JsonMap,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<SearchHit>, u64)> {
        let conn = self.conn.lock().map_err(poisoned)?;
        let compiled = compile_filters_v2(filters)?;
        let where_sql = {
            let mut w = compiled.knn_where.clone();
            if !compiled.outer_where.is_empty() {
                if !w.is_empty() {
                    w.push_str(" AND ");
                }
                w.push_str(&compiled.outer_where);
            }
            w
        };
        let where_clause = if where_sql.is_empty() {
            String::new()
        } else {
            format!("WHERE {where_sql}")
        };

        // The count uses the same filters, so "total" means the same thing as the page.
        let count_sql = format!("SELECT COUNT(*) FROM {} {where_clause}", self.table);
        let mut count_stmt = conn
            .prepare(&count_sql)
            .map_err(|e| Mem0Error::vector_store(format!("prepare list_page count: {e}")))?;
        let count_binds: Vec<Box<dyn rusqlite::types::ToSql>> = compiled
            .bind_values
            .iter()
            .map(|v| Box::new(v.clone()) as Box<dyn rusqlite::types::ToSql>)
            .collect();
        let total: i64 = count_stmt
            .query_row(
                rusqlite::params_from_iter(count_binds.iter().map(|b| b.as_ref())),
                |r| r.get(0),
            )
            .map_err(|e| Mem0Error::vector_store(format!("list_page count: {e}")))?;

        let sql = format!(
            "SELECT memory_id, payload FROM {} {where_clause} ORDER BY {} LIMIT ? OFFSET ?",
            self.table, NEWEST_FIRST
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| Mem0Error::vector_store(format!("prepare list_page: {e}")))?;
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        for v in &compiled.bind_values {
            params.push(Box::new(v.clone()));
        }
        params.push(Box::new(limit as i64));
        params.push(Box::new(offset as i64));
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(params.iter().map(|b| b.as_ref())),
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(|e| Mem0Error::vector_store(format!("list_page: {e}")))?;

        let mut out = Vec::new();
        for row in rows {
            let (id, payload) =
                row.map_err(|e| Mem0Error::vector_store(format!("list_page row: {e}")))?;
            out.push(row_to_hit_raw(id, 0.0, payload)?);
        }
        Ok((out, total as u64))
    }

    /// Count memories by category, without reading any of them out.
    ///
    /// The Categories page needs a histogram, and the old implementation listed the whole table
    /// (vectors included) to count in Rust — ten thousand rows to produce a dozen numbers. SQLite
    /// does the grouping, and only the payload column is touched.
    ///
    /// The SQL implementation of [`VectorStore::category_counts`].
    fn category_counts_sql(&self) -> Result<(std::collections::BTreeMap<String, u64>, u64)> {
        let conn = self.conn.lock().map_err(poisoned)?;
        // `json_each` turns the payload's array into one row per category. A payload without the
        // key contributes no rows, which is exactly what the histogram wants.
        let mut stmt = conn
            .prepare(&format!(
                "SELECT je.value AS category, COUNT(*) AS n                  FROM {table}, json_each(json_extract(payload, '$.categories')) je                  WHERE json_valid(payload) GROUP BY category",
                table = self.table
            ))
            .map_err(|e| Mem0Error::vector_store(format!("prepare category counts: {e}")))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(|e| Mem0Error::vector_store(format!("category counts: {e}")))?;
        let mut counts = std::collections::BTreeMap::new();
        for row in rows {
            let (name, n) =
                row.map_err(|e| Mem0Error::vector_store(format!("read category count: {e}")))?;
            counts.insert(name, n as u64);
        }

        // Unclassified = no categories key, or an empty array. Counted separately because those
        // rows never appear in the grouped query above.
        let mut unclassified = 0u64;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT payload FROM {table}                  WHERE json_valid(payload)                  AND (json_extract(payload, '$.categories') IS NULL                       OR json_array_length(json_extract(payload, '$.categories')) = 0)",
                table = self.table
            ))
            .map_err(|e| Mem0Error::vector_store(format!("prepare unclassified: {e}")))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| Mem0Error::vector_store(format!("unclassified: {e}")))?;
        for row in rows {
            let payload =
                row.map_err(|e| Mem0Error::vector_store(format!("read unclassified: {e}")))?;
            // Same rule as `Memory::list_all`: expired rows are invisible, so they are not
            // something the operator would spend a classification on.
            if crate::expiry::payload_is_expired(&payload) {
                continue;
            }
            unclassified += 1;
        }
        Ok((counts, unclassified))
    }

    /// Full exact scan: no KNN, just filter + ORDER BY distance over all rows.
    /// Used as the fallback when the KNN page came up short after outer filtering,
    /// guaranteeing search is never approximate.
    async fn exact_scan_search(
        &self,
        vector: &[f32],
        top_k: usize,
        filters: &JsonMap,
        timings: &mut SearchTimings,
    ) -> Result<Vec<SearchHit>> {
        let conn = self.lock_conn(timings)?;
        let exact_scan_started = Instant::now();
        let out = (|| -> Result<Vec<SearchHit>> {
            let compiled = compile_filters_v2(filters)?;
            let all_where = {
                let mut w = compiled.knn_where.clone();
                if !compiled.outer_where.is_empty() {
                    if !w.is_empty() {
                        w.push_str(" AND ");
                    }
                    w.push_str(&compiled.outer_where);
                }
                w
            };
            let where_clause = if all_where.is_empty() {
                String::new()
            } else {
                format!("WHERE {all_where}")
            };
            // Plain scan: compute cosine distance with vec_distance_cosine. Parameter indices:
            // ?1 = query vector, then the filter placeholders (knn+outer merged), then LIMIT.
            let n_filter = compiled.bind_values.len();
            let limit_idx = 2 + n_filter;
            let sql = format!(
        "SELECT memory_id, vec_distance_cosine(embedding, ?1) AS distance, payload FROM {table} {where_clause} ORDER BY distance LIMIT ?{limit_idx}",
        table = self.table,
    );
            let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            params.push(Box::new(vector.as_bytes().to_vec()));
            for v in &compiled.bind_values {
                params.push(Box::new(v.clone()));
            }
            params.push(Box::new(top_k as i64));
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| Mem0Error::vector_store(format!("prepare exact scan: {e}")))?;
            let rows = stmt
                .query_map(
                    rusqlite::params_from_iter(params.iter().map(|b| b.as_ref())),
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, f64>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .map_err(|e| Mem0Error::vector_store(format!("exact scan: {e}")))?;
            let mut hits = Vec::new();
            for row in rows {
                let (id, dist, payload) =
                    row.map_err(|e| Mem0Error::vector_store(format!("exact scan row: {e}")))?;
                hits.push(row_to_hit(id, dist, payload)?);
            }
            Ok(hits)
        })();
        timings.exact_scan_ms += millis(exact_scan_started);
        out
    }
}

#[cfg(test)]
mod search_timing_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn observed_store(
        tag: &str,
    ) -> (
        tempfile::TempDir,
        Arc<SqliteVecStore>,
        Arc<Mutex<Vec<SearchTimings>>>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let timings = Arc::new(Mutex::new(Vec::new()));
        let observed = timings.clone();
        let store = crate::build(dir.path(), tag, 4)
            .expect("build store")
            .with_search_observer(move |timing| {
                observed
                    .lock()
                    .expect("timing snapshots")
                    .push(timing.clone());
            });
        (dir, Arc::new(store), timings)
    }

    fn assert_well_formed(timing: &SearchTimings) {
        for (name, value) in [
            ("lock_wait_ms", timing.lock_wait_ms),
            ("knn_ms", timing.knn_ms),
            ("knn_prepare_ms", timing.knn_prepare_ms),
            ("knn_query_ms", timing.knn_query_ms),
            ("knn_row_read_ms", timing.knn_row_read_ms),
            ("fts_ms", timing.fts_ms),
            ("exact_scan_ms", timing.exact_scan_ms),
        ] {
            assert!(
                value.is_finite() && value >= 0.0,
                "{name} must be finite and non-negative: {timing:?}"
            );
        }
        assert!(
            !(timing.knn_ms > 0.0 && timing.fts_ms > 0.0),
            "one snapshot must not mix vector and FTS execution: {timing:?}"
        );
        let knn_parts = timing.knn_prepare_ms + timing.knn_query_ms + timing.knn_row_read_ms;
        assert!(
            (timing.knn_ms - knn_parts).abs() < 1e-6,
            "KNN total must be the sum of its parts: {timing:?}"
        );
        if timing.exact_scan {
            assert!(
                timing.exact_scan_reason.is_some(),
                "a fallback must carry its reason: {timing:?}"
            );
        } else {
            assert_eq!(timing.exact_scan_ms, 0.0, "{timing:?}");
            assert_eq!(timing.exact_scan_reason, None, "{timing:?}");
        }
        assert!(
            timing.exact_scan_ms == 0.0 || timing.exact_scan,
            "fallback time requires fallback state: {timing:?}"
        );
        if let Some(ms) = timing.knn_diagnostics_ms {
            assert!(ms.is_finite() && ms >= 0.0, "{timing:?}");
        }
        if let (Some(raw), Some(filtered)) = (
            timing.knn_candidate_rows,
            timing.knn_filtered_candidate_rows,
        ) {
            assert!(filtered <= raw, "{timing:?}");
        }
    }

    #[test]
    fn knn_diagnostics_respect_threshold_and_redact_values() {
        let (_dir, store, _observer) = observed_store("knn_diagnostics");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let mut document = JsonMap::new();
        document.insert(
            "user_id".into(),
            serde_json::json!("sensitive-filter-value"),
        );
        document.insert("data".into(), serde_json::json!("sensitive-payload-value"));
        runtime
            .block_on(store.insert(vec![VectorRecord {
                id: "m1".into(),
                vector: vec![0.1; 4],
                payload: document,
            }]))
            .expect("insert");
        let filters = serde_json::json!({"user_id": "sensitive-filter-value"})
            .as_object()
            .expect("filters")
            .clone();

        let mut slow = SearchTimings::default();
        let (hits, fallback) = store
            .search_sync_with_diagnostics_threshold(
                "sensitive query text",
                &[0.1; 4],
                1,
                &filters,
                &mut slow,
                0.0,
            )
            .expect("search with forced diagnostics");
        assert_eq!(hits.len(), 1);
        assert!(!fallback);
        assert_eq!(slow.collection_rows, Some(1));
        assert_eq!(slow.knn_candidate_rows, Some(1));
        assert_eq!(slow.knn_filtered_candidate_rows, Some(1));
        let diagnostics = slow.knn_diagnostics_ms.expect("diagnostics ran");
        assert!(diagnostics.is_finite() && diagnostics >= 0.0);
        let plan = slow.knn_query_plan.as_deref().expect("query plan");
        assert!(!plan.is_empty());
        for sensitive in [
            "sensitive-filter-value",
            "sensitive-payload-value",
            "sensitive query text",
            "EXPLAIN QUERY PLAN",
        ] {
            assert!(!plan.contains(sensitive), "plan leaked {sensitive}: {plan}");
        }

        let mut fast = SearchTimings::default();
        let (fast_hits, _) = store
            .search_sync_with_diagnostics_threshold(
                "sensitive query text",
                &[0.1; 4],
                1,
                &filters,
                &mut fast,
                f64::INFINITY,
            )
            .expect("search without diagnostics");
        assert_eq!(fast_hits[0].id, hits[0].id);
        assert_eq!(fast.knn_diagnostics_ms, None);
        assert_eq!(fast.collection_rows, None);
        assert_eq!(fast.knn_query_plan, None);

        let mut failed = SearchTimings::default();
        store.maybe_collect_knn_diagnostics(
            &store.conn_for_test().lock().expect("connection"),
            "SELECT * FROM missing_table",
            &[],
            1000.0,
            0.0,
            &mut failed,
        );
        assert_eq!(failed.collection_rows, Some(1));
        assert_eq!(failed.knn_query_plan, None);
        assert!(failed.knn_diagnostics_ms.is_some());
        assert_eq!(hits.len(), 1, "diagnostic failure must not alter hits");
    }

    fn assert_same_page(expected: &[SearchHit], actual: &[SearchHit]) {
        assert_eq!(expected.len(), actual.len(), "KNN page length changed");
        for (expected, actual) in expected.iter().zip(actual) {
            assert_eq!(expected.id, actual.id, "KNN page order changed");
            assert!(
                (expected.score - actual.score).abs() < 1e-6,
                "score changed for {}: {} vs {}",
                expected.id,
                expected.score,
                actual.score
            );
            assert_eq!(expected.payload, actual.payload, "payload changed");
        }
    }

    #[test]
    fn diagnostics_switch_does_not_change_search_results() {
        let (_dir, store, _observer) = observed_store("diagnostics_equivalence");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let records = (0..60)
            .map(|i| {
                let mut payload = JsonMap::new();
                payload.insert("data".into(), serde_json::json!(format!("fact {i}")));
                if i < 7 {
                    payload.insert("tag".into(), serde_json::json!("rare-tag"));
                }
                VectorRecord {
                    id: format!("m{i}"),
                    vector: vec![(i + 1) as f32 / 100.0; 4],
                    payload,
                }
            })
            .collect();
        runtime.block_on(store.insert(records)).expect("insert");

        let cases: [(&str, JsonMap); 3] = [
            ("ordinary", JsonMap::new()),
            (
                "empty outer filter",
                serde_json::json!({"tag": "not-present"})
                    .as_object()
                    .expect("filters")
                    .clone(),
            ),
            (
                "fallback",
                serde_json::json!({"tag": "rare-tag"})
                    .as_object()
                    .expect("filters")
                    .clone(),
            ),
        ];

        for (label, filters) in cases {
            let mut off = SearchTimings::default();
            let (off_hits, off_fallback) = store
                .search_sync_with_diagnostics_threshold(
                    "q",
                    &[0.1; 4],
                    50,
                    &filters,
                    &mut off,
                    f64::INFINITY,
                )
                .unwrap_or_else(|error| panic!("{label}: diagnostics off failed: {error}"));
            let mut on = SearchTimings::default();
            let (on_hits, on_fallback) = store
                .search_sync_with_diagnostics_threshold("q", &[0.1; 4], 50, &filters, &mut on, 0.0)
                .unwrap_or_else(|error| panic!("{label}: diagnostics on failed: {error}"));

            assert_same_page(&off_hits, &on_hits);
            assert_eq!(
                off_fallback, on_fallback,
                "{label}: fallback decision changed"
            );
            assert_eq!(
                off.knn_diagnostics_ms, None,
                "{label}: off collected nothing"
            );
            assert_eq!(off.collection_rows, None, "{label}");
            assert_eq!(off.knn_query_plan, None, "{label}");
            let diagnostics = on
                .knn_diagnostics_ms
                .unwrap_or_else(|| panic!("{label}: on must record diagnostics"));
            assert!(diagnostics.is_finite() && diagnostics >= 0.0, "{label}");
            assert!(
                on.knn_query_plan.is_some(),
                "{label}: on must record a plan"
            );
            // Diagnostics are billed to their own field, never to the three KNN substages.
            assert!(
                (on.knn_ms - (on.knn_prepare_ms + on.knn_query_ms + on.knn_row_read_ms)).abs()
                    < 1e-6,
                "{label}"
            );
            assert_eq!(
                off.knn_candidate_rows, on.knn_candidate_rows,
                "{label}: the count is collected regardless of diagnostics"
            );

            if label == "empty outer filter" {
                assert_eq!(on.knn_candidate_rows, None, "no row carried a count");
                assert_eq!(on.knn_filtered_candidate_rows, Some(0));
                assert!(on_fallback, "an empty page still asks for the exact scan");
            }
        }
    }

    /// COUNT + EXPLAIN cost only. The two runs differ solely in the diagnostics threshold: the
    /// KNN statement, its parameters and the row loop are identical. Release-only because a debug
    /// build's timings say nothing useful about the overhead.
    #[test]
    #[ignore = "release-only diagnostics cost measurement"]
    fn diagnostics_cost_is_measured_separately() {
        let iterations: usize = std::env::var("KNN_DIAGNOSTICS_ITERATIONS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(20)
            .clamp(5, 200);
        let rows: usize = std::env::var("KNN_DIAGNOSTICS_ROWS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(5_000)
            .clamp(100, 200_000);
        let dims = 64;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = crate::build(dir.path(), "diagnostics_cost", dims).expect("build store");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        for chunk in (0..rows).collect::<Vec<_>>().chunks(2_000) {
            let records: Vec<VectorRecord> = chunk
                .iter()
                .map(|&id| {
                    let mut payload = JsonMap::new();
                    payload.insert("data".into(), serde_json::json!(format!("fact {id}")));
                    VectorRecord {
                        id: format!("m{id}"),
                        vector: (0..dims)
                            .map(|i| ((id * 31 + i * 17) % 200) as f32 / 200.0)
                            .collect(),
                        payload,
                    }
                })
                .collect();
            runtime.block_on(store.insert(records)).expect("insert");
        }

        let vector: Vec<f32> = (0..dims).map(|i| (i % 100) as f32 / 100.0).collect();
        let filters = JsonMap::new();
        let mut with = Vec::with_capacity(iterations);
        let mut without = Vec::with_capacity(iterations);
        let mut collected = Vec::with_capacity(iterations);

        for round in 0..iterations {
            // Alternate which side runs first so drift cannot be attributed to the diagnostics.
            let thresholds: [f64; 2] = if round % 2 == 0 {
                [0.0, f64::INFINITY]
            } else {
                [f64::INFINITY, 0.0]
            };
            let mut pages: Vec<(f64, Vec<SearchHit>, SearchTimings)> = Vec::new();
            for threshold in thresholds {
                let mut timings = SearchTimings::default();
                let started = Instant::now();
                let (hits, _) = store
                    .search_sync_with_diagnostics_threshold(
                        "q",
                        &vector,
                        50,
                        &filters,
                        &mut timings,
                        threshold,
                    )
                    .expect("search");
                let elapsed = Instant::now().duration_since(started).as_secs_f64() * 1000.0;
                if threshold == 0.0 {
                    with.push(elapsed);
                    if let Some(ms) = timings.knn_diagnostics_ms {
                        collected.push(ms);
                    }
                } else {
                    without.push(elapsed);
                }
                pages.push((threshold, hits, timings));
            }

            assert_eq!(pages.len(), 2);
            assert_same_page(&pages[0].1, &pages[1].1);
            let diagnostics: Vec<&SearchTimings> = pages
                .iter()
                .filter(|(threshold, _, _)| *threshold == 0.0)
                .map(|(_, _, timings)| timings)
                .collect();
            assert_eq!(diagnostics.len(), 1);
            let on = diagnostics[0];
            assert!(on.knn_diagnostics_ms.is_some_and(|ms| ms >= 0.0));
            assert!(on.knn_query_plan.is_some());
            assert_eq!(on.collection_rows, Some(rows as u64));
        }

        println!("diagnostics cost: rows={rows} dims={dims} iterations={iterations}");
        println!(
            "{}",
            serde_json::json!({
                "case": "diagnostics_off",
                "p50_ms": percentile_ms(without.clone(), 0.50),
                "p95_ms": percentile_ms(without.clone(), 0.95),
                "samples": without.len(),
            })
        );
        println!(
            "{}",
            serde_json::json!({
                "case": "diagnostics_on",
                "p50_ms": percentile_ms(with.clone(), 0.50),
                "p95_ms": percentile_ms(with.clone(), 0.95),
                "samples": with.len(),
            })
        );
        println!(
            "{}",
            serde_json::json!({
                "case": "diagnostics_field",
                "p50_ms": percentile_ms(collected.clone(), 0.50),
                "p95_ms": percentile_ms(collected.clone(), 0.95),
                "samples": collected.len(),
            })
        );
    }

    fn percentile_ms(mut samples: Vec<f64>, fraction: f64) -> f64 {
        samples.sort_by(|a, b| a.partial_cmp(b).expect("no NaN samples"));
        let index = ((samples.len() as f64 * fraction).ceil() as usize)
            .saturating_sub(1)
            .min(samples.len() - 1);
        samples[index]
    }

    #[test]
    fn lock_contention_is_reported_as_wait_time() {
        let (_dir, store, timings) = observed_store("lock_wait");
        let guard = store.conn_for_test().lock().expect("connection");
        let (tx, rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let worker_store = store.clone();
        let worker = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime");
            let _ = started_tx.send(());
            let result = runtime.block_on(async {
                worker_store
                    .search("q", &[0.1; 4], 1, &JsonMap::new())
                    .await
            });
            let _ = tx.send(result);
        });

        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("search worker must start");
        // Hold the lock with a hard time bound, yielding so the worker can reach lock() even
        // on a single-core runner. A bounded receive turns a regression into a test failure.
        let held = Instant::now();
        while held.elapsed() < Duration::from_millis(150) {
            std::thread::yield_now();
        }
        drop(guard);
        let result = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("search must finish after the guard is released");
        worker.join().expect("search worker");
        result.expect("search");

        let snapshots = timings.lock().expect("timing snapshots");
        assert_eq!(snapshots.len(), 1);
        assert!(
            snapshots[0].lock_wait_ms >= 100.0,
            "lock wait must include the held interval: {:?}",
            snapshots[0]
        );
        assert!(snapshots[0].knn_ms > 0.0);
        assert_well_formed(&snapshots[0]);
    }

    #[test]
    fn fts_lock_contention_is_separate_from_fts_execution() {
        let (_dir, store, timings) = observed_store("fts_lock_wait");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let mut document = JsonMap::new();
        document.insert("data".into(), serde_json::json!("likes coffee"));
        document.insert("text_lemmatized".into(), serde_json::json!("like coffee"));
        runtime
            .block_on(store.insert(vec![VectorRecord {
                id: "fts".into(),
                vector: vec![0.1; 4],
                payload: document,
            }]))
            .expect("insert");

        let guard = store.conn_for_test().lock().expect("connection");
        let (tx, rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let worker_store = store.clone();
        let worker = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime");
            let _ = started_tx.send(());
            let result = runtime.block_on(async {
                worker_store
                    .keyword_search("coffee", 1, &JsonMap::new())
                    .await
            });
            let _ = tx.send(result);
        });

        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("keyword worker must start");
        let held = Instant::now();
        while held.elapsed() < Duration::from_millis(150) {
            std::thread::yield_now();
        }
        drop(guard);
        let result = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("keyword search must finish after the guard is released");
        worker.join().expect("keyword worker");
        assert_eq!(
            result.expect("keyword search").expect("FTS support").len(),
            1
        );

        let snapshots = timings.lock().expect("timing snapshots");
        assert_eq!(snapshots.len(), 1);
        let timing = &snapshots[0];
        assert!(
            timing.lock_wait_ms >= 100.0,
            "FTS lock wait must include the held interval: {timing:?}"
        );
        assert!(timing.fts_ms > 0.0);
        assert_eq!(timing.knn_ms, 0.0);
        assert_eq!(timing.knn_candidate_rows, None);
        assert_eq!(timing.knn_filtered_candidate_rows, None);
        assert_eq!(timing.knn_diagnostics_ms, None);
        assert_eq!(timing.collection_rows, None);
        assert_eq!(timing.knn_query_plan, None);
        assert_eq!(timing.exact_scan_ms, 0.0);
        assert_well_formed(timing);
    }

    #[test]
    fn fallback_reports_wait_and_separate_exact_scan() {
        let (_dir, store, timings) = observed_store("fallback_lock_wait");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let records = (0..100)
            .map(|i| {
                let mut payload = JsonMap::new();
                payload.insert("data".into(), serde_json::json!(format!("fact {i}")));
                if i < 7 {
                    payload.insert("tag".into(), serde_json::json!("rare-tag"));
                }
                VectorRecord {
                    id: format!("m{i}"),
                    vector: vec![(i + 1) as f32 / 100.0; 4],
                    payload,
                }
            })
            .collect();
        runtime.block_on(store.insert(records)).expect("insert");

        let filters = serde_json::json!({"tag": "rare-tag"})
            .as_object()
            .expect("filters")
            .clone();
        let guard = store.conn_for_test().lock().expect("connection");
        let (tx, rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let worker_store = store.clone();
        let worker = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime");
            let _ = started_tx.send(());
            let result =
                runtime.block_on(async { worker_store.search("q", &[0.1; 4], 50, &filters).await });
            let _ = tx.send(result);
        });

        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("fallback worker must start");
        let held = Instant::now();
        while held.elapsed() < Duration::from_millis(150) {
            std::thread::yield_now();
        }
        drop(guard);
        let result = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("fallback search must finish after the guard is released");
        worker.join().expect("fallback worker");
        assert_eq!(result.expect("fallback search").len(), 7);

        let snapshots = timings.lock().expect("timing snapshots");
        assert_eq!(snapshots.len(), 1);
        let timing = &snapshots[0];
        assert!(
            timing.lock_wait_ms >= 100.0,
            "fallback must retain the connection wait: {timing:?}"
        );
        assert!(timing.knn_ms > 0.0);
        assert!(timing.exact_scan_ms > 0.0);
        assert!(timing.exact_scan);
        assert_eq!(timing.exact_scan_reason, Some(EXACT_SCAN_KNN_PAGE_SHORT));
        assert_eq!(timing.fts_ms, 0.0);
        assert_well_formed(timing);
    }

    #[test]
    fn poisoned_connection_still_emits_once_per_search_method() {
        let (_dir, store, timings) = observed_store("poisoned");
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = store.conn_for_test().lock().expect("connection");
            panic!("intentionally poison the test connection");
        }));
        assert!(poisoned.is_err());

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let search_error = runtime
            .block_on(store.search("q", &[0.1; 4], 1, &JsonMap::new()))
            .expect_err("poisoned vector search must fail");
        let keyword_error = runtime
            .block_on(store.keyword_search("q", 1, &JsonMap::new()))
            .expect_err("poisoned keyword search must fail");
        assert!(search_error
            .to_string()
            .contains("connection mutex poisoned"));
        assert!(keyword_error
            .to_string()
            .contains("connection mutex poisoned"));

        let snapshots = timings.lock().expect("timing snapshots");
        assert_eq!(snapshots.len(), 2, "failures must not skip observers");
        assert_eq!(snapshots[0].knn_ms, 0.0);
        assert_eq!(snapshots[1].fts_ms, 0.0);
    }

    #[test]
    fn row_failure_still_emits_measured_knn_time() {
        let (_dir, store, timings) = observed_store("row_failure");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            store
                .insert(vec![VectorRecord {
                    id: "bad".into(),
                    vector: vec![0.1; 4],
                    payload: JsonMap::new(),
                }])
                .await
                .expect("insert");
        });
        store
            .conn_for_test()
            .lock()
            .expect("connection")
            .execute(
                "UPDATE row_failure SET payload = ?1 WHERE memory_id = 'bad'",
                rusqlite::params!["not json"],
            )
            .expect("corrupt test payload");

        let error = runtime
            .block_on(store.search("q", &[0.1; 4], 1, &JsonMap::new()))
            .expect_err("invalid payload must fail");
        assert!(error.to_string().contains("payload is not valid JSON"));
        let snapshots = timings.lock().expect("timing snapshots");
        assert_eq!(snapshots.len(), 1);
        assert!(
            snapshots[0].knn_ms > 0.0,
            "execution before the row error must still be reported"
        );
        // The row never finished, so nothing downstream of it can claim to have been collected.
        assert_eq!(snapshots[0].knn_diagnostics_ms, None);
        assert_eq!(snapshots[0].collection_rows, None);
        assert_eq!(snapshots[0].knn_query_plan, None);
    }
}

#[cfg(test)]
mod list_page_tests {
    use super::*;

    fn record(n: usize) -> VectorRecord {
        let mut payload = JsonMap::new();
        payload.insert("data".into(), serde_json::json!(format!("memory {n}")));
        VectorRecord {
            id: format!("id-{n:04}"),
            vector: vec![0.1; 4],
            payload,
        }
    }

    fn build_store(n: usize) -> (tempfile::TempDir, SqliteVecStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::build(dir.path(), "mem0", 4).unwrap();
        // Insert in descending order so insertion order is the opposite of the page order: a
        // page that leaned on insertion order would come back reversed.
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let mut records: Vec<VectorRecord> = (0..n).map(record).collect();
                records.reverse();
                store.insert(records).await.unwrap();
            });
        (dir, store)
    }

    fn page(
        rt: &tokio::runtime::Runtime,
        store: &SqliteVecStore,
        offset: usize,
        limit: usize,
    ) -> (Vec<String>, u64) {
        rt.block_on(async {
            let (hits, total) = store
                .list_page(&JsonMap::new(), offset, limit)
                .await
                .unwrap();
            (hits.into_iter().map(|h| h.id).collect(), total)
        })
    }

    #[test]
    fn pages_cover_the_collection_exactly_once() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (_dir, store) = build_store(250);

        // Pin the order itself, not just the coverage: rows were inserted in descending id
        // order, so a page that followed insertion order would come back reversed. Without an
        // explicit ORDER BY this assertion is what fails — a small table on one connection
        // happens to scan rowids in a fixed order, so coverage alone would still pass.
        let (first, _) = page(&rt, &store, 0, 3);
        assert_eq!(
            first,
            vec!["id-0000", "id-0001", "id-0002"],
            "pages must be id-ordered"
        );

        let mut seen = Vec::new();
        let mut offset = 0;
        loop {
            let (ids, total) = page(&rt, &store, offset, 100);
            assert_eq!(total, 250, "total is the whole collection, not the page");
            if ids.is_empty() {
                break;
            }
            offset += ids.len();
            seen.extend(ids);
        }
        assert_eq!(seen.len(), 250, "no row dropped");
        let mut unique = seen.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 250, "no row repeated");
    }

    #[test]
    fn a_row_inserted_mid_walk_does_not_shift_the_pages_already_read() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (_dir, store) = build_store(10);
        let (first, _) = page(&rt, &store, 0, 4);
        // Ids sort after the whole first page, so the walk continues without re-reading.
        rt.block_on(async { store.insert(vec![record(9_999)]).await.unwrap() });
        let (second, total) = page(&rt, &store, first.len(), 4);
        assert_eq!(total, 11, "the new row is counted");
        for id in &second {
            assert!(!first.contains(id), "page two repeated {id} from page one");
        }

        // And the new row is reachable at the end rather than duplicating one already read.
        let (last, _) = page(&rt, &store, 8, 10);
        assert!(last.contains(&"id-9999".to_string()), "{last:?}");
    }

    /// A record whose `created_at` says when it was added, in the ISO-8601 shape the payload
    /// carries, so the ordering tests exercise the real column rather than a missing one.
    fn dated_record(n: usize, created_at: &str) -> VectorRecord {
        let mut rec = record(n);
        rec.payload
            .insert("created_at".into(), serde_json::json!(created_at));
        rec
    }

    #[test]
    fn a_listing_comes_back_newest_first_and_a_capped_read_keeps_the_newest() {
        // The field symptom: a library bigger than the listing cap showed an arbitrary slice,
        // so a memory added a minute ago was missing while `/requests` said it was stored.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = crate::build(dir.path(), "mem0", 4).unwrap();
        // Inserted oldest-first, so the scan order is the opposite of the only order a person
        // would expect — that is what makes this test bite if the ORDER BY disappears.
        let dates = [
            "2026-01-01T00:00:00+00:00",
            "2026-03-01T00:00:00+00:00",
            "2026-05-01T00:00:00+00:00",
            "2026-07-01T00:00:00+00:00",
        ];
        rt.block_on(async {
            let records: Vec<VectorRecord> = dates
                .iter()
                .enumerate()
                .map(|(i, d)| dated_record(i, d))
                .collect();
            store.insert(records).await.unwrap();
        });

        let ids = rt.block_on(async {
            store
                .list(&JsonMap::new(), None)
                .await
                .unwrap()
                .into_iter()
                .map(|h| h.id)
                .collect::<Vec<_>>()
        });
        assert_eq!(
            ids,
            vec!["id-0003", "id-0002", "id-0001", "id-0000"],
            "a listing must be newest first"
        );

        // The cap has to keep the newest rows, not whichever ones the scan reached first.
        let capped = rt.block_on(async {
            store
                .list(&JsonMap::new(), Some(2))
                .await
                .unwrap()
                .into_iter()
                .map(|h| h.id)
                .collect::<Vec<_>>()
        });
        assert_eq!(
            capped,
            vec!["id-0003", "id-0002"],
            "the cap keeps the newest"
        );
    }

    #[test]
    fn an_offset_past_the_end_is_empty_and_an_empty_store_reports_zero() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (_dir, store) = build_store(3);
        let (ids, total) = page(&rt, &store, 50, 10);
        assert!(ids.is_empty());
        assert_eq!(total, 3);

        let (_dir, empty) = build_store(0);
        let (ids, total) = page(&rt, &empty, 0, 10);
        assert!(ids.is_empty());
        assert_eq!(total, 0);
    }
}
