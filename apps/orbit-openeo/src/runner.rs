//! Job runner — drives a persisted job through its lifecycle.
//!
//! Today the runner is a thin wrapper around
//! `state.executor.run_sync(graph)` plus status writes + event publishes.
//! Atom-C of the integration plan extracts it from `routes::jobs` so the
//! cross-cutting concerns (status transitions, event emission, error
//! mapping) live in one place and can be unit-tested without an HTTP
//! request.
//!
//! Future versions of this module add:
//! - Granular progress ticks (parse → download → compute → save)
//! - Result asset persistence via `state.files`
//! - Cancellation through an `AtomicBool` checked between phases
//! - Retry / back-off for transient compute failures

use std::sync::Arc;

use serde_json::Value;

use crate::event_bus::{EventBus, JobEvent, JobEventKind};
use crate::executor::{ExecError, ProcessGraphExecutor};
use crate::file_store::{FileKey, FileStore};
use crate::job_store::{JobAsset, JobError, JobStatus, JobStore};

/// Lifecycle outcome of a single job run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    /// Job completed successfully.
    Finished,
    /// Executor returned an error (invalid graph / unknown process / backend fault).
    Failed(String),
    /// Backing store rejected one of the lifecycle writes.
    StoreError(String),
}

/// Run one job to completion.
///
/// On entry the job is expected to be in any state other than `Finished`.
/// On exit it will be `Finished` or `Error`. Each transition publishes a
/// matching [`JobEvent`] onto the bus.
pub async fn run_job(
    job_id: &str,
    user_id: &str,
    body: Value,
    store: Arc<dyn JobStore>,
    executor: Arc<dyn ProcessGraphExecutor>,
    bus: Arc<dyn EventBus>,
    files: Arc<dyn FileStore>,
    metrics: Arc<dyn orbit_observability::Recorder>,
) -> RunOutcome {
    let t0 = std::time::Instant::now();
    let record_terminal = |outcome: &str| {
        let labels = orbit_observability::labels(&[("outcome", outcome)]);
        metrics.counter_inc(orbit_observability::MetricName::EtlJobsTotal, &labels, 1);
        let elapsed = t0.elapsed().as_secs_f64();
        metrics.histogram_observe(
            orbit_observability::MetricName::EtlJobDurationSeconds,
            &labels,
            elapsed,
        );
    };
    // queued
    if let Err(e) = store.set_status(job_id, JobStatus::Queued).await {
        return RunOutcome::StoreError(e.to_string());
    }
    bus.publish(JobEvent {
        user_id: user_id.to_string(),
        job_id: job_id.to_string(),
        kind: JobEventKind::Started,
    });

    // running — phase 1: enter compute
    if let Err(e) = store.set_status(job_id, JobStatus::Running).await {
        return RunOutcome::StoreError(e.to_string());
    }
    // Capture lifecycle log entries for `GET /jobs/{id}/logs` (best-effort —
    // a log-write failure must never fail the job).
    let _ = store.append_log(job_id, "info", "job started").await;
    let _ = store.set_progress(job_id, 10.0).await;
    bus.publish(JobEvent {
        user_id: user_id.to_string(),
        job_id: job_id.to_string(),
        kind: JobEventKind::Progress,
    });

    // compute (download + transform + write)
    //
    // **Job timeout (2026-05-25, ported from JonaAI jobs.py poll-loop)**:
    // bound the executor wall-clock so a hung download / pathological graph
    // can't pin a worker forever. Default 600 s; override via
    // `ORBIT_JOB_TIMEOUT_SECS`. On timeout the job transitions to `error`
    // (NOT a panic) and the timed-out future is dropped. Note: a
    // spawn_blocking GDAL call already in flight finishes in the
    // background (tokio can't preempt it) but its result is discarded —
    // the job is already marked failed, matching JonaAI's behaviour.
    let timeout_secs: u64 = std::env::var("ORBIT_JOB_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(600);
    let result = match tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        executor.run_sync(&body),
    )
    .await
    {
        Ok(r) => r,
        Err(_elapsed) => {
            tracing::error!(
                job_id = %job_id, timeout_secs,
                "job exceeded ORBIT_JOB_TIMEOUT_SECS — marking error"
            );
            let _ = store
                .append_log(job_id, "error", &format!("job timed out after {timeout_secs}s"))
                .await;
            let _ = store.set_status(job_id, JobStatus::Error).await;
            bus.publish(JobEvent {
                user_id: user_id.to_string(),
                job_id: job_id.to_string(),
                kind: JobEventKind::Failed,
            });
            record_terminal("timeout");
            return RunOutcome::Failed(format!("job timed out after {timeout_secs}s"));
        }
    };

    // phase 2: compute done — start persisting
    let _ = store.set_progress(job_id, 80.0).await;
    bus.publish(JobEvent {
        user_id: user_id.to_string(),
        job_id: job_id.to_string(),
        kind: JobEventKind::Progress,
    });

    match result {
        Ok(sync_result) => {
            let asset_name = default_asset_name(&sync_result.content_type);
            let key = FileKey::new(job_id, &asset_name);
            let size = sync_result.body.len() as u64;
            if let Err(e) = files.put(&key, sync_result.body).await {
                let _ = store.set_status(job_id, JobStatus::Error).await;
                bus.publish(JobEvent {
                    user_id: user_id.to_string(),
                    job_id: job_id.to_string(),
                    kind: JobEventKind::Failed,
                });
                return RunOutcome::Failed(format!("file_store: {e}"));
            }
            // audit-fix (2026-06-03): do NOT swallow an add_asset failure —
            // if the asset metadata write fails the job must not be reported
            // Finished, otherwise GET /jobs/{id}/results returns an empty
            // manifest for a "successful" job. Bytes are already persisted
            // (files.put above), so this only guards the metadata record.
            if let Err(e) = store
                .add_asset(
                    job_id,
                    JobAsset {
                        name: asset_name,
                        media_type: sync_result.content_type,
                        size,
                    },
                )
                .await
            {
                let _ = store.set_status(job_id, JobStatus::Error).await;
                bus.publish(JobEvent {
                    user_id: user_id.to_string(),
                    job_id: job_id.to_string(),
                    kind: JobEventKind::Failed,
                });
                return RunOutcome::StoreError(format!("add_asset: {e}"));
            }
            // phase 3: persistence done — finalise.
            let _ = store.set_progress(job_id, 95.0).await;
            bus.publish(JobEvent {
                user_id: user_id.to_string(),
                job_id: job_id.to_string(),
                kind: JobEventKind::Progress,
            });
            if let Err(e) = store.set_status(job_id, JobStatus::Finished).await {
                return RunOutcome::StoreError(e.to_string());
            }
            let _ = store.append_log(job_id, "info", "job finished").await;
            let _ = store.set_progress(job_id, 100.0).await;
            bus.publish(JobEvent {
                user_id: user_id.to_string(),
                job_id: job_id.to_string(),
                kind: JobEventKind::Completed,
            });
            record_terminal("finished");
            RunOutcome::Finished
        }
        Err(e) => {
            // Map the execution error into a status + event.
            let detail = format_exec_error(&e);
            tracing::error!(job_id = %job_id, error = %detail, "executor failed");
            let _ = store.append_log(job_id, "error", &format!("executor failed: {detail}")).await;
            let _ = store.set_status(job_id, JobStatus::Error).await;
            bus.publish(JobEvent {
                user_id: user_id.to_string(),
                job_id: job_id.to_string(),
                kind: JobEventKind::Failed,
            });
            record_terminal("error");
            RunOutcome::Failed(detail)
        }
    }
}

/// Pick a sensible default asset name from a media type. `application/json`
/// → `result.json`, `image/tiff` → `result.tif`, anything else →
/// `result.bin`.
fn default_asset_name(content_type: &str) -> String {
    let ext = match content_type.split(';').next().unwrap_or("").trim() {
        "application/json" => "json",
        "image/tiff" | "image/geotiff" => "tif",
        "image/png" => "png",
        "application/x-netcdf" => "nc",
        _ => "bin",
    };
    format!("result.{ext}")
}

fn format_exec_error(e: &ExecError) -> String {
    match e {
        ExecError::InvalidGraph(m) => format!("invalid_graph: {m}"),
        ExecError::UnknownProcess(p) => format!("unknown_process: {p}"),
        ExecError::Backend(m) => format!("backend: {m}"),
        ExecError::PerPixelComputation(m) => format!("per_pixel_computation: {m}"),
    }
}

/// Helper trait so the runner can be invoked from a `tokio::spawn` block.
///
/// This trait is **convenience-only**: callers can also just `tokio::spawn(run_job(...))`
/// directly. The trait exists so tests that want to drop-in a fake
/// executor can express intent without re-implementing `JobStore`.
#[allow(dead_code)]
pub trait JobRunner: Send + Sync {
    /// Spawn the job runner. Returns the join handle for awaitable tests.
    fn spawn(
        &self,
        job_id: String,
        user_id: String,
        body: Value,
    ) -> tokio::task::JoinHandle<RunOutcome>;
}

/// Default runner that pulls dependencies off an [`AppState`-style] tuple.
pub struct DefaultRunner {
    /// Job store.
    pub store: Arc<dyn JobStore>,
    /// Executor.
    pub executor: Arc<dyn ProcessGraphExecutor>,
    /// Event bus.
    pub bus: Arc<dyn EventBus>,
    /// File store where output bytes are persisted.
    pub files: Arc<dyn FileStore>,
    /// Metrics recorder.
    pub metrics: Arc<dyn orbit_observability::Recorder>,
}

impl JobRunner for DefaultRunner {
    fn spawn(
        &self,
        job_id: String,
        user_id: String,
        body: Value,
    ) -> tokio::task::JoinHandle<RunOutcome> {
        let store = self.store.clone();
        let executor = self.executor.clone();
        let bus = self.bus.clone();
        let files = self.files.clone();
        let metrics = self.metrics.clone();
        tokio::spawn(async move {
            run_job(&job_id, &user_id, body, store, executor, bus, files, metrics).await
        })
    }
}

/// Convenience: map a `JobStore::get` `NotFound` into the runner's "no
/// such job" outcome. Routers can use this to skip the spawn when the
/// caller asks `POST /jobs/{id}/results` for a non-existent job.
pub fn map_not_found(err: JobError) -> RunOutcome {
    RunOutcome::StoreError(err.to_string())
}

/// Returned by [`start_supervised`] when the job-concurrency cap is
/// exhausted; the HTTP caller maps this to `503 QueueFull`.
#[derive(Debug)]
pub struct QueueFull;

/// Launch a job under supervision (extracted from `routes::jobs`).
///
/// **P0-5 / P1-9 (audit-fix 2026-06-03)**: acquires a permit before
/// spawning so concurrent requests can't fork-bomb the runtime. We use
/// `try_acquire_owned` (non-blocking) so that when `job_sem` is exhausted
/// the caller gets an immediate [`QueueFull`] (→ `503`) instead of an
/// unbounded queue of waiters. The permit is moved INTO the supervisor
/// task below and is released only when `run_job` actually completes —
/// previously it was bound to the handler's stack and dropped on return
/// (microseconds), so the cap was never enforced (the spawned job outlived
/// the permit).
pub fn start_supervised(
    state: &crate::AppState,
    job_id: String,
    user_id: String,
    body: Value,
) -> Result<(), QueueFull> {
    let sem = state.job_sem.clone();
    let permit = match sem.try_acquire_owned() {
        Ok(p) => p,
        Err(_) => return Err(QueueFull),
    };
    let runner = DefaultRunner {
        store: state.jobs.clone(),
        executor: state.executor.clone(),
        bus: state.events.clone(),
        files: state.files.clone(),
        metrics: state.metrics.clone(),
    };
    // Supervisor task: owns the permit for the job's FULL lifetime (it awaits
    // the inner run_job handle), races it against a cancel signal, and converts
    // a panic into a clean `Error` transition + log. Registered in the job
    // registry so `DELETE /results` can cancel it and graceful shutdown can
    // drain it. (audit-fix 2026-06-03 — permit lifetime, panic supervision,
    // cooperative cancellation, drain.)
    let store_for_super = state.jobs.clone();
    let registry = state.job_registry.clone();
    let cancel = Arc::new(tokio::sync::Notify::new());
    let cancel_for_task = cancel.clone();
    let jid = job_id.clone();
    let handle = tokio::spawn(async move {
        let _permit = permit; // released only when the job completes or cancels
        let mut inner = runner.spawn(jid.clone(), user_id, body);
        tokio::select! {
            // Cooperative cancellation via DELETE /jobs/{id}/results. Aborts
            // the inner run_job at its next await point (a spawn_blocking GDAL
            // call already in flight finishes detached, its result discarded).
            _ = cancel_for_task.notified() => {
                inner.abort();
                tracing::info!(job_id = %jid, "job cancelled via DELETE /results");
                if let Ok(rec) = store_for_super.get(&jid).await {
                    if !matches!(
                        rec.status,
                        JobStatus::Finished | JobStatus::Error | JobStatus::Canceled
                    ) {
                        let _ = store_for_super.set_status(&jid, JobStatus::Canceled).await;
                    }
                }
            }
            joined = &mut inner => {
                if let Err(join_err) = joined {
                    if !join_err.is_cancelled() {
                        tracing::error!(job_id = %jid, error = %join_err, "run_job task panicked; marking job Error");
                        if let Ok(rec) = store_for_super.get(&jid).await {
                            if !matches!(
                                rec.status,
                                JobStatus::Finished | JobStatus::Error | JobStatus::Canceled
                            ) {
                                let _ = store_for_super.set_status(&jid, JobStatus::Error).await;
                            }
                        }
                    }
                }
            }
        }
        registry.deregister(&jid);
    });
    // Register synchronously (no await between spawn and here) so the
    // supervisor — not polled until the spawner yields — cannot deregister
    // before this insert.
    state.job_registry.register(job_id, cancel, handle);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_bus::InMemoryEventBus;
    use crate::executor::{EchoExecutor, LocalExecutor};
    use crate::file_store::InMemoryFileStore;
    use crate::job_store::InMemoryJobStore;

    async fn fixture(body: Value) -> (
        Arc<dyn JobStore>,
        Arc<dyn ProcessGraphExecutor>,
        Arc<dyn EventBus>,
        Arc<dyn FileStore>,
        Arc<dyn orbit_observability::Recorder>,
        String,
        String,
    ) {
        let store: Arc<dyn JobStore> = Arc::new(InMemoryJobStore::new());
        let executor: Arc<dyn ProcessGraphExecutor> = Arc::new(LocalExecutor::new());
        let bus: Arc<dyn EventBus> = Arc::new(InMemoryEventBus::new(32));
        let files: Arc<dyn FileStore> = Arc::new(InMemoryFileStore::new());
        let metrics: Arc<dyn orbit_observability::Recorder> =
            Arc::new(orbit_observability::InMemoryRecorder::new());
        let rec = store
            .create("alice", None, None, body)
            .await
            .unwrap();
        (store, executor, bus, files, metrics, rec.id, "alice".into())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_job_finishes_a_valid_graph() {
        let body = serde_json::json!({
            "process": { "process_graph": {
                "a": { "process_id": "add", "arguments": { "x": 4, "y": 5 }, "result": true }
            }}
        });
        let (store, exe, bus, files, metrics, id, user) = fixture(body.clone()).await;
        let mut sub = bus.subscribe();
        let outcome = run_job(&id, &user, body, store.clone(), exe, bus, files, metrics).await;
        assert_eq!(outcome, RunOutcome::Finished);
        let rec = store.get(&id).await.unwrap();
        assert_eq!(rec.status, JobStatus::Finished);
        assert_eq!(rec.progress, Some(100.0));
        // Lifecycle: Started → Progress → Progress → Progress → Completed.
        let mut kinds = Vec::new();
        for _ in 0..5 {
            kinds.push(sub.recv().await.unwrap().kind);
        }
        assert_eq!(kinds.first().copied(), Some(JobEventKind::Started));
        assert_eq!(kinds.last().copied(), Some(JobEventKind::Completed));
        let progress_count = kinds.iter().filter(|k| **k == JobEventKind::Progress).count();
        assert!(progress_count >= 2, "expected ≥2 Progress events, got {progress_count}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_job_writes_result_bytes_into_files_and_attaches_asset() {
        let body = serde_json::json!({
            "process": { "process_graph": {
                "a": { "process_id": "add", "arguments": { "x": 40, "y": 2 }, "result": true }
            }}
        });
        let (store, exe, bus, files, metrics, id, user) = fixture(body.clone()).await;
        let outcome = run_job(&id, &user, body, store.clone(), exe, bus, files.clone(), metrics).await;
        assert_eq!(outcome, RunOutcome::Finished);

        let rec = store.get(&id).await.unwrap();
        assert_eq!(rec.assets.len(), 1);
        assert_eq!(rec.assets[0].name, "result.json");
        assert_eq!(rec.assets[0].media_type, "application/json");

        let key = FileKey::new(&id, "result.json");
        let bytes = files.get(&key).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v.as_f64().unwrap(), 42.0);
        assert_eq!(rec.assets[0].size, bytes.len() as u64);
    }

    /// Executor that sleeps longer than the configured timeout, to drive
    /// the timeout path. Returns a trivial result if it ever completes.
    struct SlowExecutor {
        sleep: std::time::Duration,
    }
    #[async_trait::async_trait]
    impl ProcessGraphExecutor for SlowExecutor {
        async fn run_sync(&self, _body: &Value) -> Result<crate::executor::SyncResult, crate::executor::ExecError> {
            tokio::time::sleep(self.sleep).await;
            Ok(crate::executor::SyncResult::json(&serde_json::json!(1)))
        }
        async fn enqueue(&self, _body: &Value) -> Result<String, crate::executor::ExecError> {
            Ok("job-slow".into())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_job_times_out_and_marks_error() {
        // SAFETY: env mutation in a test. The only reader is run_job; the
        // value (1s) is harmless for the millisecond-fast sibling tests.
        unsafe { std::env::set_var("ORBIT_JOB_TIMEOUT_SECS", "1"); }
        let body = serde_json::json!({"process": {"process_graph": {
            "a": {"process_id": "add", "arguments": {"x": 1, "y": 1}, "result": true}
        }}});
        let (store, _exe, bus, files, metrics, id, user) = fixture(body.clone()).await;
        // Swap in a SlowExecutor that sleeps 5s vs the 1s timeout.
        let slow: Arc<dyn ProcessGraphExecutor> = Arc::new(SlowExecutor {
            sleep: std::time::Duration::from_secs(5),
        });
        let outcome = run_job(&id, &user, body, store.clone(), slow, bus, files, metrics).await;
        unsafe { std::env::remove_var("ORBIT_JOB_TIMEOUT_SECS"); }
        assert!(matches!(outcome, RunOutcome::Failed(ref m) if m.contains("timed out")),
                "expected timeout Failed, got {outcome:?}");
        assert_eq!(store.get(&id).await.unwrap().status, JobStatus::Error);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_job_marks_failed_on_unknown_process() {
        let body = serde_json::json!({
            "process": { "process_graph": {
                "x": { "process_id": "totally_made_up", "result": true }
            }}
        });
        let (store, exe, bus, files, metrics, id, user) = fixture(body.clone()).await;
        let mut sub = bus.subscribe();
        let outcome = run_job(&id, &user, body, store.clone(), exe, bus, files.clone(), metrics).await;
        assert!(matches!(outcome, RunOutcome::Failed(_)));
        let rec = store.get(&id).await.unwrap();
        assert_eq!(rec.status, JobStatus::Error);
        // No bytes should have been written for an erroring graph.
        let key = FileKey::new(&id, "result.json");
        assert!(matches!(files.get(&key).await, Err(crate::file_store::FileError::NotFound)));
        // Error lifecycle: Started → Progress (entered compute) → Progress
        // (compute returned, started persisting) → Failed.
        let mut kinds = Vec::new();
        for _ in 0..4 {
            kinds.push(sub.recv().await.unwrap().kind);
        }
        assert_eq!(kinds.first().copied(), Some(JobEventKind::Started));
        assert_eq!(kinds.last().copied(), Some(JobEventKind::Failed));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn default_runner_spawn_joins() {
        let body = serde_json::json!({
            "process": { "process_graph": {
                "a": { "process_id": "add", "arguments": { "x": 1, "y": 2 }, "result": true }
            }}
        });
        let (store, exe, bus, files, metrics, id, user) = fixture(body.clone()).await;
        let runner = DefaultRunner {
            store: store.clone(),
            executor: exe,
            bus,
            files,
            metrics,
        };
        let h = runner.spawn(id.clone(), user, body);
        let outcome = h.await.unwrap();
        assert_eq!(outcome, RunOutcome::Finished);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn echo_executor_also_finishes_via_runner() {
        let body = serde_json::json!({
            "process": { "process_graph": {
                "x": { "process_id": "anything", "result": true }
            }}
        });
        let store: Arc<dyn JobStore> = Arc::new(InMemoryJobStore::new());
        let exe: Arc<dyn ProcessGraphExecutor> = Arc::new(EchoExecutor);
        let bus: Arc<dyn EventBus> = Arc::new(InMemoryEventBus::new(8));
        let files: Arc<dyn FileStore> = Arc::new(InMemoryFileStore::new());
        let metrics: Arc<dyn orbit_observability::Recorder> =
            Arc::new(orbit_observability::InMemoryRecorder::new());
        let rec = store.create("u", None, None, body.clone()).await.unwrap();
        let outcome = run_job(&rec.id, "u", body, store.clone(), exe, bus, files, metrics).await;
        assert_eq!(outcome, RunOutcome::Finished);
        assert_eq!(store.get(&rec.id).await.unwrap().status, JobStatus::Finished);
    }

    // ---------- P3b — Progress events at phase granularity ----------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn happy_path_emits_progress_events_at_three_phases() {
        let body = serde_json::json!({
            "process": { "process_graph": {
                "a": { "process_id": "add", "arguments": { "x": 1, "y": 2 }, "result": true }
            }}
        });
        let (store, exe, bus, files, metrics, id, user) = fixture(body.clone()).await;
        let mut sub = bus.subscribe();
        let outcome = run_job(&id, &user, body, store.clone(), exe, bus, files, metrics).await;
        assert_eq!(outcome, RunOutcome::Finished);

        // Drain all events; expect:
        // 1. Started
        // 2. Progress (entered running, 10%)
        // 3. Progress (compute done, 80%)
        // 4. Progress (persisted, 95%)
        // 5. Completed (100%)
        let mut events = Vec::new();
        for _ in 0..5 {
            events.push(sub.recv().await.unwrap());
        }
        assert_eq!(events[0].kind, JobEventKind::Started);
        for i in 1..=3 {
            assert_eq!(events[i].kind, JobEventKind::Progress, "event[{i}] must be Progress");
        }
        assert_eq!(events[4].kind, JobEventKind::Completed);
        // Job record's progress should be 100 at the end.
        assert_eq!(store.get(&id).await.unwrap().progress, Some(100.0));
    }

    #[test]
    fn default_asset_name_picks_extension_by_content_type() {
        assert_eq!(default_asset_name("application/json"), "result.json");
        assert_eq!(default_asset_name("image/tiff"), "result.tif");
        assert_eq!(default_asset_name("image/png"), "result.png");
        assert_eq!(default_asset_name("application/x-netcdf"), "result.nc");
        assert_eq!(default_asset_name("application/octet-stream"), "result.bin");
        // content-type parameters (`; charset=utf-8`) should not bleed in.
        assert_eq!(default_asset_name("application/json; charset=utf-8"), "result.json");
    }

    // ---- audit-fix QW2: semaphore permit is held for the job's lifetime ----
    // HTTP-level tests for `start_supervised`, driven through the jobs routes
    // (moved here from `routes::jobs` along with the supervisor machinery).

    use axum::body::Body;
    use tower::ServiceExt;

    /// Executor that blocks inside `run_sync` until a gate is released, so a
    /// started job stays in-flight (and its permit held) while the test fires
    /// a second start request.
    struct GatedExecutor {
        gate: Arc<tokio::sync::Notify>,
    }
    #[async_trait::async_trait]
    impl ProcessGraphExecutor for GatedExecutor {
        async fn run_sync(
            &self,
            _body: &Value,
        ) -> Result<crate::executor::SyncResult, crate::executor::ExecError> {
            self.gate.notified().await;
            Ok(crate::executor::SyncResult::json(&serde_json::json!({"ok": true})))
        }
        async fn enqueue(&self, _body: &Value) -> Result<String, crate::executor::ExecError> {
            Ok("noop".into())
        }
    }

    fn graph_body() -> &'static str {
        r#"{
            "process": {
                "process_graph": {
                    "load1": {
                        "process_id": "load_collection",
                        "arguments": { "id": "SENTINEL2_L2A" }
                    },
                    "save": {
                        "process_id": "save_result",
                        "arguments": { "data": { "from_node": "load1" } },
                        "result": true
                    }
                }
            },
            "title": "test job",
            "description": "smoke test"
        }"#
    }

    fn jobs_app(state: &crate::AppState) -> axum::Router {
        axum::Router::new()
            .merge(crate::routes::jobs::router())
            .with_state(state.clone())
    }

    async fn create_job(app: &axum::Router) -> String {
        let created = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/jobs")
                    .header("content-type", "application/json")
                    .body(Body::from(graph_body()))
                    .unwrap(),
            )
            .await
            .unwrap();
        created
            .headers()
            .get("openeo-identifier")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    }

    async fn start_job(app: &axum::Router, id: &str) -> axum::http::StatusCode {
        app.clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!("/jobs/{id}/results"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_processing_holds_permit_until_job_finishes() {
        // concurrency = 1: once one job is running, the next start must 503.
        let gate = Arc::new(tokio::sync::Notify::new());
        let exec = Arc::new(GatedExecutor { gate: gate.clone() })
            as Arc<dyn ProcessGraphExecutor>;
        let state = crate::AppStateBuilder::new()
            .with_executor(exec)
            .with_job_concurrency(1)
            .build();
        let app = jobs_app(&state);

        let j1 = create_job(&app).await;
        let j2 = create_job(&app).await;

        // Start j1 — acquires the only permit synchronously, then blocks in run_sync.
        assert_eq!(start_job(&app, &j1).await, 202);
        // Start j2 — permit is still held by j1's supervisor task → QueueFull.
        assert_eq!(
            start_job(&app, &j2).await,
            503,
            "second start must 503 while the only permit is held by the running job"
        );

        // Release j1: `Notify::notify_waiters()` does NOT buffer, so signal
        // repeatedly until j1's run_sync has actually parked and woken and the
        // job reaches a terminal state (proving its permit was returned).
        let mut j1_done = false;
        for _ in 0..100 {
            gate.notify_waiters();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if let Ok(r) = state.jobs.get(&j1).await {
                if matches!(r.status, JobStatus::Finished | JobStatus::Error) {
                    j1_done = true;
                    break;
                }
            }
        }
        assert!(j1_done, "j1 should reach a terminal state once the gate is released");

        // Permit is now free → j2 can start.
        assert_eq!(
            start_job(&app, &j2).await,
            202,
            "permit must be released after the first job completes"
        );
        gate.notify_waiters(); // let j2 drain
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delete_results_cancels_running_job() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let exec = Arc::new(GatedExecutor { gate: gate.clone() })
            as Arc<dyn ProcessGraphExecutor>;
        let state = crate::AppStateBuilder::new()
            .with_executor(exec)
            .with_job_concurrency(4)
            .build();
        let app = jobs_app(&state);

        let j = create_job(&app).await;
        assert_eq!(start_job(&app, &j).await, 202);
        // Wait until it is running (blocked in run_sync) and registered.
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if state.job_registry.in_flight() >= 1 {
                break;
            }
        }

        // DELETE /jobs/{id}/results = cancel.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("DELETE")
                    .uri(format!("/jobs/{j}/results"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);

        // The job transitions to Canceled.
        let mut canceled = false;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if let Ok(r) = state.jobs.get(&j).await {
                if r.status == JobStatus::Canceled {
                    canceled = true;
                    break;
                }
            }
        }
        gate.notify_waiters();
        assert!(canceled, "DELETE /results must transition the job to Canceled");
    }
}
