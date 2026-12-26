use crate::runner::{current_time_ms, Runner};
use crate::types::{
    decode_base64_field, find_language, supported_languages, BatchCreateRequest,
    CreateSubmissionRequest, DecodedTestCase, Status, SubmissionJob, SubmissionRecord,
};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct ApiConfig {
    pub max_queue_size: usize,
    pub max_result_bytes: usize,
    pub max_stored_submissions: usize,
    pub max_batch_size: usize,
    pub authn_header: String,
    pub authn_token: Option<String>,
    pub default_cpu_time_limit: f64,
    pub max_cpu_time_limit: f64,
    pub default_cpu_extra_time: f64,
    pub max_cpu_extra_time: f64,
    pub default_wall_time_limit: f64,
    pub max_wall_time_limit: f64,
    pub default_memory_limit: u64,
    pub max_memory_limit: u64,
    pub default_stack_limit: u64,
    pub max_stack_limit: u64,
    pub default_max_procs: u32,
    pub max_max_procs: u32,
    pub default_max_file_size: u64,
    pub max_max_file_size: u64,
    pub max_number_of_runs: u32,
}

#[derive(Default)]
struct StoreState {
    map: HashMap<String, SubmissionRecord>,
    completed: VecDeque<String>,
    result_bytes: usize,
    in_flight: usize,
}

fn output_bytes(rec: &SubmissionRecord) -> usize {
    [&rec.stdout, &rec.stderr, &rec.compile_output, &rec.message]
        .into_iter()
        .flatten()
        .map(Vec::capacity)
        .sum()
}

impl StoreState {
    // Only completion enqueues a token. A long-running job cannot obstruct
    // eviction of later results, and pending work remains available to poll.
    fn complete(&mut self, rec: SubmissionRecord, max_records: usize, max_bytes: usize) {
        self.result_bytes += output_bytes(&rec);
        self.completed.push_back(rec.token.clone());
        self.map.insert(rec.token.clone(), rec);
        while self.completed.len() > max_records || self.result_bytes > max_bytes {
            let Some(oldest) = self.completed.pop_front() else { break };
            if let Some(evicted) = self.map.remove(&oldest) {
                self.result_bytes -= output_bytes(&evicted);
            }
        }
    }
}

pub struct AppState {
    pub runner: Arc<Runner>,
    pub config: ApiConfig,
    store: Mutex<StoreState>,
}

impl AppState {
    pub fn new(runner: Arc<Runner>, config: ApiConfig) -> Arc<Self> {
        Arc::new(Self {
            runner,
            config,
            store: Mutex::new(StoreState::default()),
        })
    }

    fn reserve_slot(&self, count: usize) -> bool {
        let mut st = self.store.lock().unwrap();
        if st.in_flight + count > self.config.max_queue_size {
            return false;
        }
        st.in_flight += count;
        true
    }

    fn release_slot(&self) {
        let mut st = self.store.lock().unwrap();
        st.in_flight = st.in_flight.saturating_sub(1);
    }

    fn insert_pending(&self, rec: SubmissionRecord) {
        self.store.lock().unwrap().map.insert(rec.token.clone(), rec);
    }

    fn complete(&self, rec: SubmissionRecord) {
        self.store.lock().unwrap().complete(
            rec,
            self.config.max_stored_submissions,
            self.config.max_result_bytes,
        );
    }

    fn get_record(&self, token: &str) -> Option<SubmissionRecord> {
        self.store.lock().unwrap().map.get(token).cloned()
    }
}

#[cfg(test)]
mod store_tests {
    use super::*;

    #[test]
    fn keeps_pending_work_and_bounds_completed_output() {
        let mut store = StoreState::default();
        let pending = SubmissionRecord::pending("active".into(), find_language(54).unwrap(), 0);
        store.map.insert(pending.token.clone(), pending.clone());
        let result = |name: &str| {
            let mut rec = pending.clone();
            rec.token = name.into();
            rec.status = Status::Accepted;
            rec.stdout = Some(vec![0; 4]);
            rec.stderr = Some(vec![0; 2]);
            rec.compile_output = Some(vec![0; 1]);
            rec.message = Some(vec![0; 1]);
            rec
        };
        store.complete(result("one"), 10, 12);
        store.complete(result("two"), 10, 12);
        assert_eq!(store.result_bytes, 8);
        assert!(!store.map.contains_key("one"));
        store.complete(result("three"), 1, 64);
        assert!(!store.map.contains_key("two"));
        assert!(store.map.contains_key("three"));
        assert!(store.map.contains_key("active"));
        assert_eq!(store.map.len(), 2);
    }
}

#[derive(Debug, Deserialize)]
pub struct SubmissionQuery {
    pub wait: Option<String>,
    pub wait_ms: Option<u64>,
    pub base64_encoded: Option<String>,
    pub fields: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct BatchShowQuery {
    pub tokens: Option<String>,
    pub base64_encoded: Option<String>,
    pub fields: Option<String>,
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn check_auth(state: &AppState, headers: &HeaderMap) -> Option<Response> {
    let Some(expected) = state.config.authn_token.as_deref() else {
        return None;
    };
    if expected.is_empty() {
        return None;
    }
    let provided = headers
        .get(&state.config.authn_header)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        return Some((StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))).into_response());
    }
    None
}

fn parse_fields(raw: Option<&str>) -> Option<HashSet<String>> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    Some(
        s.split(',')
            .map(|f| f.trim().to_string())
            .filter(|f| !f.is_empty())
            .collect(),
    )
}

fn build_job(
    cfg: &ApiConfig,
    req: CreateSubmissionRequest,
    base64_encoded: bool,
) -> Result<SubmissionJob, Value> {
    if req.enable_network == Some(true) {
        return Err(json!({ "enable_network": ["network access is disabled for submissions"] }));
    }
    let Some(lang_id) = req.language_id else {
        return Err(json!({ "language_id": ["can't be blank"] }));
    };
    let Some(language) = find_language(lang_id) else {
        return Err(json!({ "language_id": [format!("language with id {lang_id} doesn't exist")] }));
    };

    let decode_opt = |opt: Option<String>| -> Result<Option<Vec<u8>>, Value> {
        match opt {
            None => Ok(None),
            Some(v) => {
                if base64_encoded {
                    decode_base64_field(&v)
                        .map(Some)
                        .map_err(|e| json!({ "error": e }))
                } else {
                    Ok(Some(v.into_bytes()))
                }
            }
        }
    };

    let source_code = decode_opt(req.source_code)?;
    if !language.is_project() && source_code.as_ref().map(|b| b.is_empty()).unwrap_or(true) {
        return Err(json!({ "source_code": ["can't be blank"] }));
    }

    let additional_files = match req.additional_files {
        None => None,
        Some(v) if v.trim().is_empty() => None,
        Some(v) => Some(decode_base64_field(&v).map_err(|e| json!({ "additional_files": [e] }))?),
    };
    if language.is_project() && additional_files.is_none() {
        return Err(json!({ "additional_files": ["can't be blank"] }));
    }

    let stdin = decode_opt(req.stdin)?.unwrap_or_default();
    let expected_output = decode_opt(req.expected_output)?;

    let tests = match req.tests {
        None => None,
        Some(list) => {
            let mut decoded = Vec::with_capacity(list.len());
            for t in list {
                let t_in = decode_opt(t.stdin)?.unwrap_or_default();
                let t_exp = decode_opt(t.expected_output)?;
                decoded.push(DecodedTestCase {
                    stdin: t_in,
                    expected_output: t_exp,
                });
            }
            Some(decoded)
        }
    };

    let cpu_time_limit = req
        .cpu_time_limit
        .unwrap_or(cfg.default_cpu_time_limit)
        .clamp(0.0, cfg.max_cpu_time_limit);
    let cpu_extra_time = req
        .cpu_extra_time
        .unwrap_or(cfg.default_cpu_extra_time)
        .clamp(0.0, cfg.max_cpu_extra_time);
    let wall_time_limit = req
        .wall_time_limit
        .unwrap_or(cfg.default_wall_time_limit)
        .clamp(1.0, cfg.max_wall_time_limit);
    let memory_limit = req
        .memory_limit
        .unwrap_or(cfg.default_memory_limit)
        .clamp(2048, cfg.max_memory_limit);
    let stack_limit = req
        .stack_limit
        .unwrap_or(cfg.default_stack_limit)
        .clamp(64, cfg.max_stack_limit.max(64));
    let max_processes_and_or_threads = req
        .max_processes_and_or_threads
        .unwrap_or(cfg.default_max_procs)
        .clamp(1, cfg.max_max_procs);
    let max_file_size = req
        .max_file_size
        .unwrap_or(cfg.default_max_file_size)
        .clamp(64, cfg.max_max_file_size.max(64));
    let number_of_runs = req
        .number_of_runs
        .unwrap_or(1)
        .clamp(1, cfg.max_number_of_runs);

    Ok(SubmissionJob {
        token: uuid::Uuid::new_v4().to_string(),
        language,
        source_code: source_code.unwrap_or_default(),
        stdin,
        expected_output,
        additional_files,
        compiler_options: req.compiler_options,
        command_line_arguments: req.command_line_arguments,
        number_of_runs,
        cpu_time_limit,
        cpu_extra_time,
        wall_time_limit,
        memory_limit,
        stack_limit,
        max_processes_and_or_threads,
        _enable_per_process_and_thread_time_limit: req
            .enable_per_process_and_thread_time_limit
            .unwrap_or(false),
        _enable_per_process_and_thread_memory_limit: req
            .enable_per_process_and_thread_memory_limit
            .unwrap_or(false),
        max_file_size,
        redirect_stderr_to_stdout: req.redirect_stderr_to_stdout.unwrap_or(false),
        enable_network: false,
        tests,
    })
}

pub async fn create_submission(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<SubmissionQuery>,
    Json(payload): Json<CreateSubmissionRequest>,
) -> Response {
    if let Some(resp) = check_auth(&state, &headers) {
        return resp;
    }

    let wait = query.wait.as_deref() == Some("true");
    let base64_encoded = query.base64_encoded.as_deref() == Some("true");
    let fields = parse_fields(query.fields.as_deref());

    let job = match build_job(&state.config, payload, base64_encoded) {
        Ok(j) => j,
        Err(err) => return (StatusCode::UNPROCESSABLE_ENTITY, Json(err)).into_response(),
    };

    if !state.reserve_slot(1) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "queue is full" })),
        )
            .into_response();
    }

    let token = job.token.clone();
    let pending = SubmissionRecord::pending(token.clone(), job.language, current_time_ms());
    state.insert_pending(pending);

    struct SlotGuard {
        state: Arc<AppState>,
    }
    impl Drop for SlotGuard {
        fn drop(&mut self) {
            self.state.release_slot();
        }
    }

    if wait {
        // Run inside a detached task so HTTP client disconnects cannot drop the
        // handler future mid-execution and leak queue slots, claims, or boxes.
        let (tx, rx) = tokio::sync::oneshot::channel();
        let st_clone = Arc::clone(&state);
        tokio::spawn(async move {
            let _slot = SlotGuard {
                state: Arc::clone(&st_clone),
            };
            let rec = st_clone.runner.execute(job).await;
            st_clone.complete(rec.clone());
            let _ = tx.send(rec);
        });

        // The detached job owns the queue slot. A client can stop waiting
        // without cancelling execution or submitting the program again.
        let received = if let Some(ms) = query.wait_ms {
            let budget = std::time::Duration::from_millis(ms.min(60_000));
            match tokio::time::timeout(budget, rx).await {
                Ok(result) => result,
                Err(_) => return (StatusCode::ACCEPTED, Json(json!({ "token": token }))).into_response(),
            }
        } else {
            rx.await
        };
        let rec = match received {
            Ok(r) => r,
            Err(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "execution task aborted" })),
                )
                    .into_response();
            }
        };
        match rec.to_json(base64_encoded, fields.as_ref()) {
            Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
            Err(_) => (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "token": token,
                    "error": "some attributes for this submission cannot be converted to UTF-8, use base64_encoded=true query parameter"
                })),
            )
                .into_response(),
        }
    } else {
        let st_clone = Arc::clone(&state);
        tokio::spawn(async move {
            let _slot = SlotGuard {
                state: Arc::clone(&st_clone),
            };
            let rec = st_clone.runner.execute(job).await;
            st_clone.complete(rec);
        });
        (StatusCode::CREATED, Json(json!({ "token": token }))).into_response()
    }
}

pub async fn get_submission(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(token): Path<String>,
    Query(query): Query<SubmissionQuery>,
) -> Response {
    if let Some(resp) = check_auth(&state, &headers) {
        return resp;
    }
    let base64_encoded = query.base64_encoded.as_deref() == Some("true");
    let fields = parse_fields(query.fields.as_deref());

    let Some(rec) = state.get_record(&token) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "submission not found" }))).into_response();
    };
    match rec.to_json(base64_encoded, fields.as_ref()) {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(_) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "some attributes for this submission cannot be converted to UTF-8, use base64_encoded=true query parameter"
            })),
        )
            .into_response(),
    }
}

pub async fn batch_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<SubmissionQuery>,
    Json(payload): Json<BatchCreateRequest>,
) -> Response {
    if let Some(resp) = check_auth(&state, &headers) {
        return resp;
    }
    let count = payload.submissions.len();
    if count == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "there should be at least one submission in a batch" })),
        )
            .into_response();
    }
    if count > state.config.max_batch_size {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("number of submissions in a batch should be less than or equal to {}", state.config.max_batch_size) })),
        )
            .into_response();
    }
    if !state.reserve_slot(count) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "queue is full" })),
        )
            .into_response();
    }

    let base64_encoded = query.base64_encoded.as_deref() == Some("true");
    let mut responses = Vec::with_capacity(count);
    let mut any_valid = false;

    for req in payload.submissions {
        match build_job(&state.config, req, base64_encoded) {
            Ok(job) => {
                any_valid = true;
                let token = job.token.clone();
                let pending = SubmissionRecord::pending(token.clone(), job.language, current_time_ms());
                state.insert_pending(pending);
                let st_clone = Arc::clone(&state);
                tokio::spawn(async move {
                    let rec = st_clone.runner.execute(job).await;
                    st_clone.release_slot();
                    st_clone.complete(rec);
                });
                responses.push(json!({ "token": token }));
            }
            Err(err) => {
                state.release_slot();
                responses.push(err);
            }
        }
    }

    let status = if any_valid {
        StatusCode::CREATED
    } else {
        StatusCode::UNPROCESSABLE_ENTITY
    };
    (status, Json(Value::Array(responses))).into_response()
}

pub async fn batch_show(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<BatchShowQuery>,
) -> Response {
    if let Some(resp) = check_auth(&state, &headers) {
        return resp;
    }
    let raw_tokens = query
        .tokens
        .as_deref()
        .or_else(|| headers.get("tokens").and_then(|v| v.to_str().ok()))
        .unwrap_or("")
        .trim();
    let tokens: Vec<&str> = raw_tokens
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if tokens.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "there should be at least one submission in a batch" })),
        )
            .into_response();
    }
    if tokens.len() > state.config.max_batch_size {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("number of submissions in a batch should be less than or equal to {}", state.config.max_batch_size) })),
        )
            .into_response();
    }

    let base64_encoded = query.base64_encoded.as_deref() == Some("true");
    let fields = parse_fields(query.fields.as_deref());
    let mut out = Vec::with_capacity(tokens.len());

    for token in tokens {
        match state.get_record(token) {
            None => out.push(Value::Null),
            Some(rec) => match rec.to_json(base64_encoded, fields.as_ref()) {
                Ok(v) => out.push(v),
                Err(_) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": "some attributes for one or more submissions cannot be converted to UTF-8, use base64_encoded=true query parameter"
                        })),
                    )
                        .into_response();
                }
            },
        }
    }

    (StatusCode::OK, Json(json!({ "submissions": out }))).into_response()
}

pub async fn list_languages() -> Json<Value> {
    let items: Vec<Value> = supported_languages()
        .iter()
        .map(|l| json!({ "id": l.id, "name": l.name }))
        .collect();
    Json(Value::Array(items))
}

pub async fn get_language(Path(id): Path<u32>) -> Response {
    match find_language(id) {
        Some(lang) => (StatusCode::OK, Json(lang)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("language with id {id} doesn't exist") })),
        )
            .into_response(),
    }
}

pub async fn list_statuses() -> Json<Value> {
    let items: Vec<Value> = Status::all()
        .iter()
        .map(|s| json!({ "id": s.id(), "description": s.description() }))
        .collect();
    Json(Value::Array(items))
}

pub async fn about() -> Json<Value> {
    Json(json!({
        "version": "1.13.1-gator-rs",
        "homepage": "https://github.com/jack-uf/gator-judge0-arm64",
        "source_code": "https://github.com/jack-uf/gator-judge0-arm64",
        "maintainer": "Gator++",
        "arch": std::env::consts::ARCH
    }))
}
