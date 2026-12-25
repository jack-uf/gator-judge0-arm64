use crate::cache::{
    canonicalize_cpp_source, hash_additional_files_canonical, select_gcc_zygote_plan,
    toolchain_fingerprint, CacheEntry, CompilationCache, LookupResult, PchSelection, PchSet,
};
use crate::sandbox::{
    compile_cpp_direct_sandboxed, run_command_sandboxed, stage_cached_binary, DirectCppToolchain,
    DirectPchArg, FastBoxPool, FastSandboxBox, SandboxLimits, SandboxResult,
};
use crate::types::{DecodedTestCase, Status, SubmissionJob, SubmissionRecord};
use crate::zygote::{GccZygoteKey, GccZygotePool};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;

const MAX_OUTPUT_BYTES: usize = 1024 * 1024; // 1 MiB cap per stream to protect RSS
const MAX_EXTRACT_BYTES: u64 = 10 * 1024 * 1024; // 10 MiB ZIP extraction cap
const MAX_EXTRACT_FILES: usize = 256;
const COMPILE_MAX_OPEN_FILES: u64 = 256;
const RUN_MAX_OPEN_FILES: u64 = 64;

struct BoxGuard {
    pool: Arc<FastBoxPool>,
    sb: Option<FastSandboxBox>,
}

impl BoxGuard {
    fn new(pool: Arc<FastBoxPool>, sb: FastSandboxBox) -> Self {
        Self { pool, sb: Some(sb) }
    }

    fn as_ref(&self) -> &FastSandboxBox {
        self.sb.as_ref().expect("box already taken")
    }

    fn take(&mut self) -> FastSandboxBox {
        self.sb.take().expect("box already taken")
    }
}

impl Drop for BoxGuard {
    fn drop(&mut self) {
        if let Some(sb) = self.sb.take() {
            self.pool.release_async(sb);
        }
    }
}

struct OwnedClaimGuard {
    cache: Arc<CompilationCache>,
    key: String,
    active: bool,
}

impl OwnedClaimGuard {
    fn new(cache: Arc<CompilationCache>, key: String) -> Self {
        Self {
            cache,
            key,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for OwnedClaimGuard {
    fn drop(&mut self) {
        if self.active {
            self.cache.release_claim(&self.key);
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunnerConfig {
    pub compile_cpu_limit: f64,
    pub compile_wall_limit: f64,
    pub compile_memory_limit_kb: u64,
    pub compile_stack_limit_kb: u64,
    pub compile_max_procs: u32,
    pub compile_max_file_size_kb: u64,
    pub runtime_version: String,
    pub use_mold: bool,
}

pub struct Runner {
    pub box_pool: Arc<FastBoxPool>,
    pub cache: Arc<CompilationCache>,
    pub pch: Arc<PchSet>,
    pub direct_cpp: Option<Arc<DirectCppToolchain>>,
    pub zygote: Option<Arc<GccZygotePool>>,
    pub config: RunnerConfig,
    compile_sem: Arc<Semaphore>,
    run_sem: Arc<Semaphore>,
    compiler_fingerprints: HashMap<u32, String>,
}

impl Runner {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        box_pool: Arc<FastBoxPool>,
        cache: Arc<CompilationCache>,
        pch: Arc<PchSet>,
        direct_cpp: Option<Arc<DirectCppToolchain>>,
        zygote: Option<Arc<GccZygotePool>>,
        config: RunnerConfig,
        compile_concurrency: usize,
        run_concurrency: usize,
    ) -> Result<Arc<Self>, String> {
        let mut compiler_fingerprints = HashMap::new();
        compiler_fingerprints.insert(50, toolchain_fingerprint("/usr/bin/gcc"));
        compiler_fingerprints.insert(54, toolchain_fingerprint("/usr/bin/g++"));

        Ok(Arc::new(Self {
            box_pool,
            cache,
            pch,
            direct_cpp,
            zygote,
            config,
            compile_sem: Arc::new(Semaphore::new(compile_concurrency)),
            run_sem: Arc::new(Semaphore::new(run_concurrency)),
            compiler_fingerprints,
        }))
    }

    pub async fn execute(&self, job: SubmissionJob) -> SubmissionRecord {
        let now_ms = current_time_ms();
        let mut rec = SubmissionRecord::pending(job.token.clone(), job.language, now_ms);
        rec.status = Status::Processing;

        // Fast path for non-project compiled languages: check compilation cache BEFORE
        // acquiring a box or writing main.cpp so warm cache hits do zero source-file I/O
        // and execute + reply + clean on ONE single blocking thread.
        if !job.language.is_project()
            && job.language.compile_cmd.is_some()
            && job.tests.is_none()
            && job.number_of_runs <= 1
        {
            if let Some(record) = self.try_execute_fast_compiled(&job, rec.clone()).await {
                return record;
            }
        }

        let sb = match self.box_pool.acquire().await {
            Ok(b) => BoxGuard::new(Arc::clone(&self.box_pool), b),
            Err(e) => {
                rec.status = Status::InternalError;
                rec.message = Some(e.into_bytes());
                rec._finished_at_ms = Some(current_time_ms());
                return rec;
            }
        };

        self.execute_in_box(&job, sb.as_ref(), rec).await
    }

    async fn try_execute_fast_compiled(
        &self,
        job: &SubmissionJob,
        mut rec: SubmissionRecord,
    ) -> Option<SubmissionRecord> {
        let compile_cmd_template = job.language.compile_cmd?;
        let user_opts = match sanitize_and_validate_compiler_opts(job.compiler_options.as_deref()) {
            Ok(o) => o,
            Err(msg) => {
                set_compile_error(&mut rec, Some(msg.into_bytes()));
                rec._finished_at_ms = Some(current_time_ms());
                return Some(rec);
            }
        };
        let zygote_plan = if job.language.is_cpp() && self.zygote.is_some() {
            select_gcc_zygote_plan(&user_opts, &job.source_code)
        } else {
            None
        };
        let pch_selection = if job.language.is_cpp() {
            self.pch.select_for_submission(&user_opts, &job.source_code)
        } else {
            PchSelection::None
        };
        let use_gator_stl = matches!(pch_selection, PchSelection::ForcedBundle(_))
            && self
                .direct_cpp
                .as_ref()
                .map(|t| t.has_gator_stl)
                .unwrap_or(false);
        let direct_std = if job.language.is_cpp() && self.direct_cpp.is_some() {
            detect_direct_cpp_std(&user_opts)
        } else {
            None
        };
        let effective_opts =
            self.build_effective_compiler_opts(job, &user_opts, &pch_selection, use_gator_stl);
        let backend_tag = if zygote_plan.is_some() {
            "gcc_zygote_v1"
        } else if direct_std.is_some() {
            "direct_v2"
        } else {
            "driver_v2"
        };
        let raw_key = self.compute_cache_key(job, &effective_opts, backend_tag, false);
        let cache_key = if job.language.is_cpp() || job.language.id == 50 {
            self.compute_cache_key(job, &effective_opts, backend_tag, true)
        } else {
            raw_key.clone()
        };

        // Fast-path exact-source lookup (hits exact binaries AND exact compile errors
        // with exact column carets). Otherwise coalesce on canonical binary key.
        let cached_entry = if let Some(exact) = self.cache.lookup_only(&raw_key) {
            Some(exact)
        } else {
            loop {
                match self.cache.lookup_or_claim(&cache_key) {
                    LookupResult::Hit(entry) => break Some(entry),
                    LookupResult::Wait(mut rx) => {
                        let _ = rx.wait_for(|&done| done).await;
                        if let Some(entry) = self.cache.lookup_only(&cache_key) {
                            break Some(entry);
                        }
                    }
                    LookupResult::Miss => break None,
                }
            }
        };

        // RAII guard ensures the singleflight claim is always released if this future
        // is cancelled or returns early before storing into the cache.
        let mut claim_guard = if cached_entry.is_none() {
            Some(OwnedClaimGuard::new(Arc::clone(&self.cache), cache_key.clone()))
        } else {
            None
        };

        // Fast-return cached compile errors with ZERO box acquisition or syscalls!
        if let Some(CacheEntry::CompileError { compile_output, .. }) = &cached_entry {
            set_compile_error(&mut rec, non_empty(compile_output.clone()));
            rec._finished_at_ms = Some(current_time_ms());
            return Some(rec);
        }

        // Acquire box wrapped in RAII BoxGuard so future cancellation cannot leak it.
        let mut sb_guard = match self.box_pool.acquire().await {
            Ok(b) => BoxGuard::new(Arc::clone(&self.box_pool), b),
            Err(e) => return Some(internal_error(rec, e)),
        };

        let compile_permit = if cached_entry.is_none() {
            match self.compile_sem.clone().acquire_owned().await {
                Ok(p) => Some(p),
                Err(_) => return Some(internal_error(rec, "compile semaphore closed".to_string())),
            }
        } else {
            None
        };

        let run_permit = match self.run_sem.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => return Some(internal_error(rec, "run semaphore closed".to_string())),
        };

        // Transfer ownership of box and singleflight claim to the blocking worker.
        let sb = sb_guard.take();
        let mut worker_claim = claim_guard.take();

        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let box_pool = Arc::clone(&self.box_pool);
        let cache = Arc::clone(&self.cache);
        let direct_cpp = self.direct_cpp.clone();
        let zygote = self.zygote.clone();
        let config = self.config.clone();
        let job_owned = job.clone();
        let pch_owned = match &pch_selection {
            PchSelection::None => None,
            PchSelection::IncludeDir(d) => Some((false, d.clone())),
            PchSelection::ForcedBundle(f) => Some((true, f.clone())),
        };
        let direct_std_owned = direct_std.map(|s| s.to_string());

        tokio::task::spawn_blocking(move || {
            let result = (|| -> SubmissionRecord {
                let mut rec = rec;

                if let Some(CacheEntry::Binary {
                    path,
                    binary_name,
                    compile_output,
                    ..
                }) = cached_entry
                {
                    // Warm cache hit: skip writing main.cpp completely!
                    if let Some(zip_bytes) = &job_owned.additional_files {
                        if let Err(e) = extract_zip_safely(zip_bytes, &sb.boxdir) {
                            return internal_error(rec, format!("extract additional_files failed: {e}"));
                        }
                    }
                    let target = sb.boxdir.join(&binary_name);
                    if let Err(e) = stage_cached_binary(&path, &target) {
                        return internal_error(rec, e);
                    }
                    rec.compile_output = compile_output;
                } else {
                    // Cold compile miss: write source, extract files, compile, release compile_permit, store cache.
                    if let Some(src_name) = job_owned.language.source_file {
                        if let Err(e) = fs::write(sb.boxdir.join(src_name), &job_owned.source_code) {
                            return internal_error(rec, format!("write source failed: {e}"));
                        }
                    }
                    if let Some(zip_bytes) = &job_owned.additional_files {
                        if let Err(e) = extract_zip_safely(zip_bytes, &sb.boxdir) {
                            return internal_error(rec, format!("extract additional_files failed: {e}"));
                        }
                    }

                    let compile_limits = SandboxLimits {
                        cpu_time_limit: config.compile_cpu_limit,
                        cpu_extra_time: 0.0,
                        wall_time_limit: config.compile_wall_limit,
                        memory_limit_kb: config.compile_memory_limit_kb,
                        stack_limit_kb: config.compile_stack_limit_kb,
                        max_procs: config.compile_max_procs,
                        max_file_size_kb: config.compile_max_file_size_kb,
                        max_open_files: COMPILE_MAX_OPEN_FILES,
                        enable_network: false,
                        redirect_stderr_to_stdout: true,
                        apply_seccomp: false,
                    };

                    let compile_res = if let (Some((std_id, pch_id, z_gator_stl)), Some(zyg)) =
                        (zygote_plan, zygote.as_ref())
                    {
                        zyg.compile_cpp(
                            &sb,
                            GccZygoteKey { std_id, pch_id },
                            z_gator_stl,
                            &compile_limits,
                            MAX_OUTPUT_BYTES,
                        )
                    } else if let (Some(std_flag), Some(tc)) =
                        (direct_std_owned.as_deref(), direct_cpp.as_ref())
                    {
                        let pch_arg = match &pch_owned {
                            None => DirectPchArg::None,
                            Some((false, d)) => DirectPchArg::IncludeDir(d),
                            Some((true, f)) => DirectPchArg::ForcedInclude(f),
                        };
                        compile_cpp_direct_sandboxed(
                            &sb,
                            tc,
                            std_flag,
                            pch_arg,
                            use_gator_stl,
                            &compile_limits,
                            MAX_OUTPUT_BYTES,
                        )
                    } else {
                        match build_compile_argv(compile_cmd_template, &effective_opts, use_gator_stl) {
                            Ok(argv) => run_command_sandboxed(
                                &sb,
                                &argv,
                                &compile_env(),
                                &[],
                                &compile_limits,
                                MAX_OUTPUT_BYTES,
                            ),
                            Err(e) => Err(e),
                        }
                    };

                    // Free compile slot immediately so the next compile can start while we run ./a.out.
                    drop(compile_permit);

                    let res = match compile_res {
                        Ok(r) => r,
                        Err(e) => return internal_error(rec, e),
                    };

                    if res.status_code != "OK" {
                        if res.status_code == "TO" {
                            set_compile_error(&mut rec, Some(b"Compilation time limit exceeded.".to_vec()));
                        } else {
                            if res.status_code == "RE" && is_cacheable_compile_error(&res.stdout) {
                                // Store compile errors under the exact raw key only so column carets
                                // and snippets always match the student's verbatim source code.
                                cache.store_failure(&raw_key, res.stdout.clone());
                            }
                            set_compile_error(&mut rec, non_empty(res.stdout));
                        }
                        rec._finished_at_ms = Some(current_time_ms());
                        return rec;
                    }

                    let produced = sb.boxdir.join("a.out");
                    let out_opt = non_empty(res.stdout);
                    if is_regular_file_nofollow(&produced) {
                        cache.store_binary(&cache_key, &produced, "a.out", out_opt.clone());
                        if let Some(g) = worker_claim.as_mut() {
                            g.disarm();
                        }
                    }
                    rec.compile_output = out_opt;
                }

                // Run phase right on the same thread!
                let argv = match build_run_argv(&job_owned, &sb) {
                    Ok(a) => a,
                    Err(e) => return internal_error(rec, e),
                };
                let run_limits = SandboxLimits {
                    cpu_time_limit: job_owned.cpu_time_limit,
                    cpu_extra_time: job_owned.cpu_extra_time,
                    wall_time_limit: job_owned.wall_time_limit,
                    memory_limit_kb: job_owned.memory_limit,
                    stack_limit_kb: job_owned.stack_limit,
                    max_procs: job_owned.max_processes_and_or_threads,
                    max_file_size_kb: job_owned.max_file_size,
                    max_open_files: RUN_MAX_OPEN_FILES,
                    enable_network: job_owned.enable_network,
                    redirect_stderr_to_stdout: job_owned.redirect_stderr_to_stdout,
                    apply_seccomp: true,
                };
                let run_res = match run_command_sandboxed(
                    &sb,
                    &argv,
                    &run_env(),
                    &job_owned.stdin,
                    &run_limits,
                    MAX_OUTPUT_BYTES,
                ) {
                    Ok(r) => r,
                    Err(e) => return internal_error(rec, e),
                };

                apply_run_result(&mut rec, run_res, job_owned.expected_output.as_deref());
                rec._finished_at_ms = Some(current_time_ms());
                rec
            })();

            drop(worker_claim);
            // Send HTTP response IMMEDIATELY before cleaning box!
            let _ = reply_tx.send(result);
            drop(run_permit);
            // Clean box and return to pool on this same thread (~15us, zero extra thread hop).
            box_pool.release_from_blocking(sb);
        });

        reply_rx.await.ok()
    }

    async fn execute_in_box(
        &self,
        job: &SubmissionJob,
        sb: &FastSandboxBox,
        mut rec: SubmissionRecord,
    ) -> SubmissionRecord {
        // 1. Write source file (if not a multi-file project).
        if !job.language.is_project() {
            if let Some(src_name) = job.language.source_file {
                if let Err(e) = fs::write(sb.boxdir.join(src_name), &job.source_code) {
                    return internal_error(rec, format!("write source failed: {e}"));
                }
            }
        }

        // 2. Safely extract additional_files ZIP archive directly in Rust (no unzip fork).
        if let Some(zip_bytes) = &job.additional_files {
            if let Err(e) = extract_zip_safely(zip_bytes, &sb.boxdir) {
                return internal_error(rec, format!("extract additional_files failed: {e}"));
            }
        }

        // 3. Compile phase (with cache + singleflight deduplication + direct cc1plus|as+mold).
        match self.compile_phase(job, sb, &mut rec).await {
            Ok(true) => {}
            Ok(false) => {
                rec._finished_at_ms = Some(current_time_ms());
                return rec;
            }
            Err(e) => {
                return internal_error(rec, e);
            }
        }

        // 4. Execution phase (single run, number_of_runs, or multi-test).
        let _run_permit = match self.run_sem.acquire().await {
            Ok(p) => p,
            Err(_) => return internal_error(rec, "run semaphore closed".to_string()),
        };

        if let Some(tests) = &job.tests {
            let mut times = Vec::with_capacity(tests.len());
            let mut mems = Vec::with_capacity(tests.len());
            let mut results = Vec::with_capacity(tests.len());

            for (idx, tc) in tests.iter().enumerate() {
                if let Err(e) = self.run_once(job, sb, &tc.stdin, Some(tc), &mut rec).await {
                    return internal_error(rec, e);
                }
                times.push(
                    rec.time
                        .as_deref()
                        .and_then(|t| t.parse::<f64>().ok())
                        .unwrap_or(0.0),
                );
                mems.push(rec.memory.unwrap_or(0));

                results.push(json!({
                    "test_index": idx + 1,
                    "status": rec.status.description(),
                    "status_id": rec.status.id(),
                    "time": rec.time,
                    "memory": rec.memory,
                    "stdout": rec.stdout.as_deref().map(|b| String::from_utf8_lossy(b).into_owned()),
                    "stderr": rec.stderr.as_deref().map(|b| String::from_utf8_lossy(b).into_owned()),
                }));

                if rec.status != Status::Accepted {
                    break;
                }
            }

            if !times.is_empty() {
                let avg_t = times.iter().sum::<f64>() / times.len() as f64;
                rec.time = Some(format!("{avg_t:.3}"));
            }
            if !mems.is_empty() {
                let avg_m = (mems.iter().sum::<u64>() as f64 / mems.len() as f64).round() as u64;
                rec.memory = Some(avg_m);
            }
            if !results.is_empty() {
                let summary = json!({
                    "tests_total": tests.len(),
                    "tests_run": results.len(),
                    "all_passed": rec.status == Status::Accepted,
                    "results": results,
                });
                rec.message = Some(summary.to_string().into_bytes());
            }
        } else {
            let runs = job.number_of_runs.max(1);
            let mut times = Vec::with_capacity(runs as usize);
            let mut mems = Vec::with_capacity(runs as usize);

            for _ in 0..runs {
                if let Err(e) = self.run_once(job, sb, &job.stdin, None, &mut rec).await {
                    return internal_error(rec, e);
                }
                times.push(
                    rec.time
                        .as_deref()
                        .and_then(|t| t.parse::<f64>().ok())
                        .unwrap_or(0.0),
                );
                mems.push(rec.memory.unwrap_or(0));
                if rec.status != Status::Accepted {
                    break;
                }
            }

            if runs > 1 && !times.is_empty() {
                let avg_t = times.iter().sum::<f64>() / times.len() as f64;
                rec.time = Some(format!("{avg_t:.3}"));
                let avg_m = (mems.iter().sum::<u64>() as f64 / mems.len() as f64).round() as u64;
                rec.memory = Some(avg_m);
            }
        }

        rec._finished_at_ms = Some(current_time_ms());
        rec
    }

    async fn compile_phase(
        &self,
        job: &SubmissionJob,
        sb: &FastSandboxBox,
        rec: &mut SubmissionRecord,
    ) -> Result<bool, String> {
        let compile_limits = SandboxLimits {
            cpu_time_limit: self.config.compile_cpu_limit,
            cpu_extra_time: 0.0,
            wall_time_limit: self.config.compile_wall_limit,
            memory_limit_kb: self.config.compile_memory_limit_kb,
            stack_limit_kb: self.config.compile_stack_limit_kb,
            max_procs: self.config.compile_max_procs,
            max_file_size_kb: self.config.compile_max_file_size_kb,
            max_open_files: COMPILE_MAX_OPEN_FILES,
            enable_network: false,
            redirect_stderr_to_stdout: true,
            apply_seccomp: false,
        };

        if job.language.is_project() {
            let script = if sb.boxdir.join("compile.sh").is_file() {
                "compile.sh"
            } else if sb.boxdir.join("compile").is_file() {
                "compile"
            } else {
                return Ok(true);
            };
            let _permit = self
                .compile_sem
                .acquire()
                .await
                .map_err(|_| "compile semaphore closed".to_string())?;
            let argv = vec!["/bin/bash".to_string(), script.to_string()];
            let res = self.run_sandbox_blocking(sb, argv, compile_env(), Vec::new(), compile_limits).await?;
            if res.status_code == "OK" {
                rec.compile_output = non_empty(res.stdout);
                return Ok(true);
            }
            let msg = if res.status_code == "TO" {
                b"Compilation time limit exceeded.".to_vec()
            } else {
                res.stdout
            };
            set_compile_error(rec, non_empty(msg));
            return Ok(false);
        }

        let Some(compile_cmd_template) = job.language.compile_cmd else {
            return Ok(true);
        };

        let user_opts = match sanitize_and_validate_compiler_opts(job.compiler_options.as_deref()) {
            Ok(o) => o,
            Err(msg) => {
                set_compile_error(rec, Some(msg.into_bytes()));
                return Ok(false);
            }
        };
        let zygote_plan = if job.language.is_cpp() && self.zygote.is_some() {
            select_gcc_zygote_plan(&user_opts, &job.source_code)
        } else {
            None
        };
        let pch_selection = if job.language.is_cpp() {
            self.pch.select_for_submission(&user_opts, &job.source_code)
        } else {
            PchSelection::None
        };
        let use_gator_stl = matches!(pch_selection, PchSelection::ForcedBundle(_))
            && self
                .direct_cpp
                .as_ref()
                .map(|t| t.has_gator_stl)
                .unwrap_or(false);

        let direct_std = if job.language.is_cpp() && self.direct_cpp.is_some() {
            detect_direct_cpp_std(&user_opts)
        } else {
            None
        };

        let (effective_opts, cache_key) = {
            let opts = self.build_effective_compiler_opts(
                job,
                &user_opts,
                &pch_selection,
                use_gator_stl,
            );
            let backend_tag = if zygote_plan.is_some() {
                "zygote_v1"
            } else if direct_std.is_some() {
                "direct_v2"
            } else {
                "driver_v2"
            };
            let key = self.compute_cache_key(job, &opts, backend_tag, false);
            (opts, key)
        };
        let binary_name = "a.out";

        // Singleflight lookup: coalesce identical concurrent cold compiles.
        loop {
            match self.cache.lookup_or_claim(&cache_key) {
                LookupResult::Hit(entry) => {
                    return self.apply_cache_entry(entry, sb, rec);
                }
                LookupResult::Wait(mut rx) => {
                    let _ = rx.wait_for(|&done| done).await;
                    if let Some(entry) = self.cache.lookup_only(&cache_key) {
                        return self.apply_cache_entry(entry, sb, rec);
                    }
                }
                LookupResult::Miss => break,
            }
        }

        struct ClaimGuard<'a> {
            cache: &'a CompilationCache,
            key: String,
            released: bool,
        }
        impl Drop for ClaimGuard<'_> {
            fn drop(&mut self) {
                if !self.released {
                    self.cache.release_claim(&self.key);
                }
            }
        }
        let mut guard = ClaimGuard {
            cache: &self.cache,
            key: cache_key.clone(),
            released: false,
        };

        let _permit = self
            .compile_sem
            .acquire()
            .await
            .map_err(|_| "compile semaphore closed".to_string())?;

        let res = if let (Some((std_id, pch_id, z_gator_stl)), Some(zyg)) =
            (zygote_plan, self.zygote.as_ref())
        {
            let sb_clone = sb.clone();
            let zyg_clone = Arc::clone(zyg);
            tokio::task::spawn_blocking(move || {
                zyg_clone.compile_cpp(
                    &sb_clone,
                    GccZygoteKey { std_id, pch_id },
                    z_gator_stl,
                    &compile_limits,
                    MAX_OUTPUT_BYTES,
                )
            })
            .await
            .map_err(|e| format!("gcc-zygote compile task join: {e}"))??
        } else if let (Some(std_flag), Some(tc)) = (direct_std, self.direct_cpp.as_ref()) {
            let sb_clone = sb.clone();
            let tc_clone = Arc::clone(tc);
            let std_owned = std_flag.to_string();
            let pch_owned = match &pch_selection {
                PchSelection::None => None,
                PchSelection::IncludeDir(d) => Some((false, d.clone())),
                PchSelection::ForcedBundle(f) => Some((true, f.clone())),
            };
            tokio::task::spawn_blocking(move || {
                let pch_arg = match &pch_owned {
                    None => DirectPchArg::None,
                    Some((false, d)) => DirectPchArg::IncludeDir(d),
                    Some((true, f)) => DirectPchArg::ForcedInclude(f),
                };
                compile_cpp_direct_sandboxed(
                    &sb_clone,
                    &tc_clone,
                    &std_owned,
                    pch_arg,
                    use_gator_stl,
                    &compile_limits,
                    MAX_OUTPUT_BYTES,
                )
            })
            .await
            .map_err(|e| format!("compile task join: {e}"))??
        } else {
            let argv = build_compile_argv(compile_cmd_template, &effective_opts, use_gator_stl)?;
            self.run_sandbox_blocking(sb, argv, compile_env(), Vec::new(), compile_limits)
                .await?
        };

        if res.status_code == "OK" {
            let produced = sb.boxdir.join(binary_name);
            let out_opt = non_empty(res.stdout);
            if is_regular_file_nofollow(&produced) {
                self.cache
                    .store_binary(&cache_key, &produced, binary_name, out_opt.clone());
                guard.released = true;
            }
            rec.compile_output = out_opt;
            return Ok(true);
        }

        if res.status_code == "TO" {
            set_compile_error(rec, Some(b"Compilation time limit exceeded.".to_vec()));
            return Ok(false);
        }

        if res.status_code == "RE" && is_cacheable_compile_error(&res.stdout) {
            self.cache.store_failure(&cache_key, res.stdout.clone());
            guard.released = true;
        }

        set_compile_error(rec, non_empty(res.stdout));
        Ok(false)
    }

    fn apply_cache_entry(
        &self,
        entry: CacheEntry,
        sb: &FastSandboxBox,
        rec: &mut SubmissionRecord,
    ) -> Result<bool, String> {
        match entry {
            CacheEntry::CompileError { compile_output, .. } => {
                set_compile_error(rec, non_empty(compile_output));
                Ok(false)
            }
            CacheEntry::Binary {
                path,
                binary_name,
                compile_output,
                ..
            } => {
                let target = sb.boxdir.join(&binary_name);
                stage_cached_binary(&path, &target)?;
                rec.compile_output = compile_output;
                Ok(true)
            }
        }
    }

    fn build_effective_compiler_opts(
        &self,
        job: &SubmissionJob,
        user_opts: &[String],
        pch_selection: &PchSelection,
        _use_gator_stl: bool,
    ) -> Vec<String> {
        let mut opts: Vec<String> = user_opts.to_vec();
        if job.language.is_cpp() || job.language.is_c() {
            let has_opt_level = opts.iter().any(|o| o.starts_with("-O"));
            if !has_opt_level {
                opts.push("-O0".to_string());
            }
            if !opts.iter().any(|o| o == "-pipe") {
                opts.push("-pipe".to_string());
            }
            let has_fast_conflict = opts.iter().any(|o| {
                o.starts_with("-fpie")
                    || o.starts_with("-fPIE")
                    || o == "-pie"
                    || o.starts_with("-fstack-protector")
                    || o == "-g"
                    || o.starts_with("-g")
            });
            if !has_fast_conflict {
                opts.extend([
                    "-g0".to_string(),
                    "-fno-ident".to_string(),
                    "-fno-stack-protector".to_string(),
                    "-fno-stack-clash-protection".to_string(),
                    "-fno-pie".to_string(),
                    "-no-pie".to_string(),
                    "-fno-use-linker-plugin".to_string(),
                    "-ftrack-macro-expansion=0".to_string(),
                    "-fno-canonical-system-headers".to_string(),
                ]);
            }
            let has_linker = opts.iter().any(|o| o.starts_with("-fuse-ld="));
            if self.config.use_mold && !has_linker {
                opts.push("-fuse-ld=mold".to_string());
                opts.push("-Wl,--no-fork,--threads=1,--build-id=none,-s,-z,norelro,--no-rosegment".to_string());
            }
        }
        if job.language.is_cpp() {
            match pch_selection {
                PchSelection::None => {}
                PchSelection::IncludeDir(dir) => {
                    opts.push(format!("-I{}", dir.display()));
                }
                PchSelection::ForcedBundle(hdr) => {
                    opts.push("-include".to_string());
                    opts.push(hdr.display().to_string());
                }
            }
        }
        opts
    }

    fn compute_cache_key(
        &self,
        job: &SubmissionJob,
        effective_opts: &[String],
        backend_tag: &str,
        canonical: bool,
    ) -> String {
        let mut hasher = Sha256::new();
        hasher.update(if canonical {
            &b"canon_v1::"[..]
        } else {
            &b"raw_v1::"[..]
        });
        if canonical {
            hasher.update(&canonicalize_cpp_source(&job.source_code));
        } else {
            hasher.update(&job.source_code);
        }
        hasher.update(b"::");
        hasher.update(std::env::consts::ARCH.as_bytes());
        hasher.update(b"::");
        hasher.update(job.language.id.to_string().as_bytes());
        hasher.update(b"::");
        hasher.update(backend_tag.as_bytes());
        hasher.update(b"::");
        hasher.update(job.language.compile_cmd.unwrap_or("").as_bytes());
        hasher.update(b"::");
        hasher.update(effective_opts.join("\0").as_bytes());
        hasher.update(b"::");
        if let Some(add) = &job.additional_files {
            if canonical {
                hasher.update(hash_additional_files_canonical(add));
            } else {
                hasher.update(Sha256::digest(add));
            }
        }
        hasher.update(b"::");
        hasher.update(self.config.runtime_version.as_bytes());
        hasher.update(b"::");
        if let Some(fp) = self.compiler_fingerprints.get(&job.language.id) {
            hasher.update(fp.as_bytes());
        }
        hasher.update(b"::");
        hasher.update(self.pch.fingerprint.as_bytes());
        hex::encode(hasher.finalize())
    }

    async fn run_once(
        &self,
        job: &SubmissionJob,
        sb: &FastSandboxBox,
        stdin_bytes: &[u8],
        test_case: Option<&DecodedTestCase>,
        rec: &mut SubmissionRecord,
    ) -> Result<(), String> {
        let argv = build_run_argv(job, sb)?;
        let limits = SandboxLimits {
            cpu_time_limit: job.cpu_time_limit,
            cpu_extra_time: job.cpu_extra_time,
            wall_time_limit: job.wall_time_limit,
            memory_limit_kb: job.memory_limit,
            stack_limit_kb: job.stack_limit,
            max_procs: job.max_processes_and_or_threads,
            max_file_size_kb: job.max_file_size,
            max_open_files: RUN_MAX_OPEN_FILES,
            enable_network: job.enable_network,
            redirect_stderr_to_stdout: job.redirect_stderr_to_stdout,
            apply_seccomp: true,
        };

        let res = self
            .run_sandbox_blocking(sb, argv, run_env(), stdin_bytes.to_vec(), limits)
            .await?;

        let expected = match test_case {
            Some(tc) => tc.expected_output.as_deref(),
            None => job.expected_output.as_deref(),
        };
        apply_run_result(rec, res, expected);
        Ok(())
    }

    async fn run_sandbox_blocking(
        &self,
        sb: &FastSandboxBox,
        argv: Vec<String>,
        env: Vec<String>,
        stdin_bytes: Vec<u8>,
        limits: SandboxLimits,
    ) -> Result<SandboxResult, String> {
        let sb_clone = sb.clone();
        tokio::task::spawn_blocking(move || {
            run_command_sandboxed(
                &sb_clone,
                &argv,
                &env,
                &stdin_bytes,
                &limits,
                MAX_OUTPUT_BYTES,
            )
        })
        .await
        .map_err(|e| format!("sandbox task join: {e}"))?
    }
}

fn apply_run_result(rec: &mut SubmissionRecord, res: SandboxResult, expected: Option<&[u8]>) {
    rec.time = Some(format!("{:.3}", res.cpu_secs));
    rec.wall_time = Some(format!("{:.3}", res.wall_secs));
    rec.memory = Some(res.max_rss_kb);
    rec.exit_code = res.exit_code;
    rec.exit_signal = res.exit_signal;
    rec.message = res.message.as_ref().map(|s| s.as_bytes().to_vec());
    rec.stdout = non_empty(res.stdout);
    rec.stderr = non_empty(res.stderr);

    let mut status = determine_status(
        Some(res.status_code),
        rec.exit_signal,
        expected,
        rec.stdout.as_deref(),
    );

    if status == Status::InternalError {
        if let Some(msg) = &res.message {
            if msg.starts_with("execve(")
                && (msg.ends_with("Exec format error")
                    || msg.ends_with("No such file or directory")
                    || msg.ends_with("Permission denied"))
            {
                status = Status::ExecFormatError;
            }
        }
    }
    rec.status = status;
}

/// Returns `Some("-std=...")` when `user_opts` contains only standard flags
/// compatible with the direct `cc1plus | as && mold` fast-path. Any extra `.cpp`
/// files, custom `-I`/`-D`/`-l`, or `-O1`/`-O2`/`-O3` falls back to `/usr/bin/g++`.
fn detect_direct_cpp_std(user_opts: &[String]) -> Option<&'static str> {
    let mut std_flag = "-std=gnu++17";
    for opt in user_opts {
        match opt.as_str() {
            "-O0" | "-pipe" | "-g0" | "-fno-ident" => {}
            "-std=c++17" | "-std=c++1z" => std_flag = "-std=c++17",
            "-std=gnu++17" | "-std=gnu++1z" => std_flag = "-std=gnu++17",
            "-std=c++20" | "-std=c++2a" => std_flag = "-std=c++20",
            _ => return None,
        }
    }
    Some(std_flag)
}

fn compile_env() -> Vec<String> {
    vec![
        "HOME=/tmp".to_string(),
        "TMPDIR=/tmp".to_string(),
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        "LANG=C.UTF-8".to_string(),
    ]
}

fn run_env() -> Vec<String> {
    vec![
        "HOME=/tmp".to_string(),
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        "LANG=C.UTF-8".to_string(),
    ]
}

fn build_compile_argv(
    template: &str,
    opts: &[String],
    use_gator_stl: bool,
) -> Result<Vec<String>, String> {
    let mut parts = Vec::new();
    for token in template.split_whitespace() {
        if token == "%s" {
            parts.extend(opts.iter().cloned());
        } else {
            parts.push(token.to_string());
        }
    }
    if use_gator_stl {
        parts.push("-L/usr/local/lib".to_string());
        parts.push("-lgator_stl".to_string());
    }
    if parts.is_empty() {
        return Err("empty compile command".to_string());
    }
    Ok(parts)
}

fn build_run_argv(job: &SubmissionJob, sb: &FastSandboxBox) -> Result<Vec<String>, String> {
    if job.language.is_project() {
        let script = if sb.boxdir.join("run.sh").is_file() {
            "run.sh"
        } else if sb.boxdir.join("run").is_file() {
            "run"
        } else {
            "run.sh"
        };
        return Ok(vec!["/bin/bash".to_string(), script.to_string()]);
    }

    let run_cmd = job
        .language
        .run_cmd
        .ok_or_else(|| "language missing run_cmd".to_string())?;
    let mut argv: Vec<String> = run_cmd.split_whitespace().map(|s| s.to_string()).collect();

    if let Some(raw_args) = &job.command_line_arguments {
        let sanitized = sanitize_opts(raw_args);
        if !sanitized.is_empty() {
            if let Some(extra) = shlex::split(&sanitized) {
                argv.extend(extra);
            } else {
                argv.extend(sanitized.split_whitespace().map(|s| s.to_string()));
            }
        }
    }
    Ok(argv)
}

fn sanitize_opts(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|&c| !matches!(c, '$' | '&' | ';' | '<' | '>' | '|' | '`' | '\0'))
        .collect()
}

fn is_regular_file_nofollow(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
}

fn is_cacheable_compile_error(stdout: &[u8]) -> bool {
    if stdout.is_empty() {
        return false;
    }
    let text = String::from_utf8_lossy(stdout);
    let infra_patterns = [
        "fatal error: Killed",
        "Cannot allocate memory",
        "No space left on device",
        "Resource temporarily unavailable",
        "internal compiler error",
    ];
    !infra_patterns.iter().any(|pat| text.contains(pat))
}

fn sanitize_and_validate_compiler_opts(raw: Option<&str>) -> Result<Vec<String>, String> {
    let Some(s) = raw else { return Ok(Vec::new()) };
    let cleaned = sanitize_opts(s);
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    let tokens = shlex::split(&cleaned)
        .unwrap_or_else(|| cleaned.split_whitespace().map(|t| t.to_string()).collect());
    for tok in &tokens {
        let disallowed_exact = matches!(
            tok.as_str(),
            "-wrapper" | "-B" | "-o" | "-specs" | "-include" | "-imacros" | "--sysroot" | "-isysroot" | "-save-temps"
        );
        let disallowed_prefix = tok.starts_with('@')
            || tok.starts_with("-B")
            || tok.starts_with("-o")
            || tok.starts_with("-fplugin")
            || tok.starts_with("-specs=")
            || tok.starts_with("--sysroot=")
            || tok.starts_with("-isysroot")
            || tok.starts_with("-Wl,-plugin")
            || tok.starts_with("-Wl,--plugin")
            || tok.starts_with("-Wl,--dynamic-linker")
            || tok.starts_with("-Wl,-rpath")
            || tok.starts_with("-wrapper=")
            || tok.starts_with("-save-temps=")
            || tok.starts_with('/');
        if disallowed_exact || disallowed_prefix || tok.contains("..") {
            return Err(format!("Disallowed compiler option: {tok}"));
        }
    }
    Ok(tokens)
}

fn determine_status(
    isolate_status: Option<&str>,
    exit_signal: Option<i32>,
    expected: Option<&[u8]>,
    actual: Option<&[u8]>,
) -> Status {
    match isolate_status {
        Some("TO") => Status::TimeLimitExceeded,
        Some("SG") => Status::from_signal(exit_signal),
        Some("RE") => Status::Nzec,
        Some("XX") => Status::InternalError,
        _ => match expected {
            None => Status::Accepted,
            Some(exp) => {
                let act = actual.unwrap_or(&[]);
                if strip_trailing_ws(exp) == strip_trailing_ws(act) {
                    Status::Accepted
                } else {
                    Status::WrongAnswer
                }
            }
        },
    }
}

fn strip_trailing_ws(bytes: &[u8]) -> Vec<u8> {
    let mut lines: Vec<&[u8]> = bytes.split(|&b| b == b'\n').collect();
    for line in &mut lines {
        while let Some(&last) = line.last() {
            if matches!(last, b' ' | b'\t' | b'\r' | 0x0b | 0x0c) {
                *line = &line[..line.len() - 1];
            } else {
                break;
            }
        }
    }
    while let Some(last) = lines.last() {
        if last.is_empty() {
            lines.pop();
        } else {
            break;
        }
    }
    let mut out = Vec::with_capacity(bytes.len());
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(line);
    }
    out
}

fn extract_zip_safely(zip_bytes: &[u8], boxdir: &Path) -> Result<(), String> {
    let reader = Cursor::new(zip_bytes);
    let mut archive = zip::ZipArchive::new(reader).map_err(|e| format!("invalid zip: {e}"))?;
    if archive.len() > MAX_EXTRACT_FILES {
        return Err(format!("zip exceeds max file count ({MAX_EXTRACT_FILES})"));
    }

    let mut total_written: u64 = 0;
    let mut buf = [0u8; 8192];

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("zip entry {i}: {e}"))?;

        if let Some(mode) = entry.unix_mode() {
            if (mode & 0o170000) == 0o120000 {
                return Err("symlinks in additional_files are not allowed".to_string());
            }
        }

        let Some(rel_path) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
            return Err(format!("unsafe path in zip: {}", entry.name()));
        };

        for comp in rel_path.components() {
            match comp {
                Component::Normal(_) | Component::CurDir => {}
                _ => return Err(format!("unsafe path component in zip: {}", entry.name())),
            }
        }

        let dest = boxdir.join(&rel_path);
        if entry.is_dir() {
            fs::create_dir_all(&dest).map_err(|e| format!("mkdir {}: {e}", rel_path.display()))?;
            continue;
        }

        if dest.exists() {
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir parent {}: {e}", parent.display()))?;
        }

        let mut out_file =
            fs::File::create(&dest).map_err(|e| format!("create {}: {e}", rel_path.display()))?;
        loop {
            let n = entry
                .read(&mut buf)
                .map_err(|e| format!("read zip entry {}: {e}", rel_path.display()))?;
            if n == 0 {
                break;
            }
            total_written = total_written.saturating_add(n as u64);
            if total_written > MAX_EXTRACT_BYTES {
                return Err("additional_files exceeds max extract size".to_string());
            }
            std::io::Write::write_all(&mut out_file, &buf[..n])
                .map_err(|e| format!("write {}: {e}", rel_path.display()))?;
        }
    }
    Ok(())
}

fn non_empty(bytes: Vec<u8>) -> Option<Vec<u8>> {
    if bytes.is_empty() {
        None
    } else {
        Some(bytes)
    }
}

fn set_compile_error(rec: &mut SubmissionRecord, compile_output: Option<Vec<u8>>) {
    rec.status = Status::CompilationError;
    rec.compile_output = compile_output;
    rec.stdout = None;
    rec.stderr = None;
    rec.time = None;
    rec.wall_time = None;
    rec.memory = None;
    rec.exit_code = None;
    rec.exit_signal = None;
    rec.message = None;
}

fn internal_error(mut rec: SubmissionRecord, msg: String) -> SubmissionRecord {
    rec.status = Status::InternalError;
    rec.message = Some(msg.into_bytes());
    rec._finished_at_ms = Some(current_time_ms());
    rec
}

pub fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
