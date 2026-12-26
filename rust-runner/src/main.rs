mod api;
mod boxd;
mod cache;
mod cgroup;
mod runner;
mod sandbox;
mod seccomp;
mod types;
mod zygote;

use api::{
    about, batch_create, batch_show, create_submission, get_language, get_submission,
    list_languages, list_statuses, ApiConfig, AppState,
};
use axum::routing::{get, post};
use axum::Router;
use cache::{CompilationCache, PchSet};
use cgroup::CgroupManager;
use runner::{Runner, RunnerConfig};
use sandbox::{DirectCppToolchain, FastBoxPool};
use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use zygote::GccZygotePool;

fn env_parse<T: std::str::FromStr>(key: &str, default: T) -> T {
    env::var(key)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| s.trim().parse::<T>().ok())
        .unwrap_or(default)
}

fn main() {
    let boot_start = Instant::now();
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let runtime_threads = env_parse::<usize>("TOKIO_WORKER_THREADS", cpus.min(4));
    let blocking_threads = env_parse::<usize>("TOKIO_MAX_BLOCKING_THREADS", (cpus * 4).clamp(32, 96));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(runtime_threads)
        .max_blocking_threads(blocking_threads)
        .thread_stack_size(1024 * 1024) // 1 MiB stack halves per-thread RSS
        .enable_all()
        .build()
        .expect("build tokio runtime");

    rt.block_on(async move {
        let port: u16 = env_parse("PORT", 2358);
        let pool_size: u32 = env_parse("ISOLATE_POOL_SIZE", ((cpus * 2).clamp(16, 32)) as u32);
        let compile_concurrency: usize = env_parse("COMPILE_CONCURRENCY", (cpus + 2).clamp(4, 24));
        let run_concurrency: usize = env_parse("RUN_CONCURRENCY", (cpus * 4).clamp(24, 64));
        let max_gcc_zygotes: usize = env_parse("MAX_GCC_ZYGOTES", 2);
        let gcc_zygote_idle_secs: u64 = env_parse("GCC_ZYGOTE_IDLE_SECS", 300);

        let cache_dir = PathBuf::from(
            env::var("COMPILATION_CACHE_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "/var/local/lib/isolate/.cache".to_string()),
        );
        let max_cache_mb: u64 = env_parse("MAX_CACHE_MB", 64);

        let pch_dir = PathBuf::from(
            env::var("PCH_BASE_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "/usr/local/pch/c++".to_string()),
        );

        let use_mold = PathBuf::from("/usr/bin/mold").is_file()
            && env_parse::<u8>("USE_MOLD", 1) != 0;
        let use_zygote = env_parse::<u8>("USE_GCC_ZYGOTE", 1) != 0;

        // Initialize cgroup v2 hierarchy BEFORE spawning worker threads/boxes so
        // PID 1 vacates the root cgroup and `+memory +pids` can be delegated cleanly.
        let cgroup_mgr = CgroupManager::init()
            .expect("writable cgroup v2 memory and pids controllers required for judging");
        assert!(seccomp::CompiledSeccompFilter::is_supported(), "seccomp filtering required for judging");

        // Run PCH verification, direct toolchain probe, and pre-mounted box setup in parallel.
        let (pch, direct_cpp, box_pool) = std::thread::scope(|s| {
            let h_pch = s.spawn(|| Arc::new(PchSet::load(&pch_dir)));
            let h_tc = s.spawn(|| {
                if use_mold {
                    DirectCppToolchain::probe().map(Arc::new)
                } else {
                    None
                }
            });
            let h_pool = s.spawn(|| FastBoxPool::new(pool_size, &cgroup_mgr));
            (
                h_pch.join().expect("pch load"),
                h_tc.join().expect("toolchain probe"),
                h_pool.join().expect("box pool").expect("init fast sandbox pool"),
            )
        });

        let zygote = if use_zygote {
            direct_cpp.as_ref().and_then(|tc| {
                GccZygotePool::new(
                    Arc::clone(tc),
                    pch_dir.clone(),
                    max_gcc_zygotes,
                    gcc_zygote_idle_secs,
                )
            })
        } else {
            None
        };

        let cache = CompilationCache::new(cache_dir, max_cache_mb * 1024 * 1024)
            .expect("init compilation cache");

        let runner_config = RunnerConfig {
            compile_cpu_limit: env_parse("MAX_CPU_TIME_LIMIT", 15.0),
            compile_wall_limit: env_parse("MAX_WALL_TIME_LIMIT", 20.0),
            compile_memory_limit_kb: env_parse("COMPILE_MEMORY_LIMIT_KB", 1048576),
            compile_stack_limit_kb: env_parse("MAX_STACK_LIMIT", 128000),
            compile_max_procs: env_parse("MAX_MAX_PROCESSES_AND_OR_THREADS", 120),
            compile_max_file_size_kb: env_parse("MAX_MAX_FILE_SIZE", 8192),
            runtime_version: env::var("GATOR_RUNTIME_VERSION")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "gator_runtime_v2".to_string()),
            use_mold,
        };

        let zygote_ready = zygote.is_some();
        let runner = Runner::new(
            box_pool,
            cache,
            pch,
            direct_cpp,
            zygote,
            runner_config,
            compile_concurrency,
            run_concurrency,
        )
        .expect("init runner");

        let api_config = ApiConfig {
            max_queue_size: env_parse("MAX_QUEUE_SIZE", 500),
            max_result_bytes: env_parse::<usize>("MAX_RESULT_MB", 64).saturating_mul(1024 * 1024),
            max_stored_submissions: env_parse("MAX_STORED_SUBMISSIONS", 256),
            max_batch_size: env_parse("MAX_SUBMISSION_BATCH_SIZE", 20),
            authn_header: env::var("AUTHN_HEADER")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "X-Auth-Token".to_string()),
            authn_token: env::var("AUTHN_TOKEN")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            default_cpu_time_limit: env_parse("CPU_TIME_LIMIT", 5.0),
            max_cpu_time_limit: env_parse("MAX_CPU_TIME_LIMIT", 15.0),
            default_cpu_extra_time: env_parse("CPU_EXTRA_TIME", 1.0),
            max_cpu_extra_time: env_parse("MAX_CPU_EXTRA_TIME", 5.0),
            default_wall_time_limit: env_parse("WALL_TIME_LIMIT", 10.0),
            max_wall_time_limit: env_parse("MAX_WALL_TIME_LIMIT", 20.0),
            default_memory_limit: env_parse("MEMORY_LIMIT", 128000),
            max_memory_limit: env_parse("MAX_MEMORY_LIMIT", 512000),
            default_stack_limit: env_parse("STACK_LIMIT", 64000),
            max_stack_limit: env_parse("MAX_STACK_LIMIT", 128000),
            default_max_procs: env_parse("MAX_PROCESSES_AND_OR_THREADS", 60),
            max_max_procs: env_parse("MAX_MAX_PROCESSES_AND_OR_THREADS", 120),
            default_max_file_size: env_parse("MAX_FILE_SIZE", 1024),
            max_max_file_size: env_parse("MAX_MAX_FILE_SIZE", 4096),
            max_number_of_runs: env_parse("MAX_NUMBER_OF_RUNS", 20),
        };

        let state = AppState::new(runner, api_config);

        let app = Router::new()
            .route("/submissions", post(create_submission))
            .route("/submissions/:token", get(get_submission))
            .route("/submissions/batch", post(batch_create).get(batch_show))
            .route("/languages", get(list_languages))
            .route("/languages/:id", get(get_language))
            .route("/statuses", get(list_statuses))
            .route("/about", get(about))
            .route("/system_info", get(about))
            .with_state(state);

        let addr = SocketAddr::from(([0, 0, 0, 0], port));
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .expect("bind tcp listener");

        eprintln!(
            "[gator-judge0-rs] ready on {} in {} ms (cpus={} threads={} pool={} compile_conc={} run_conc={} mold={} zygote={})",
            addr,
            boot_start.elapsed().as_millis(),
            cpus,
            runtime_threads,
            pool_size,
            compile_concurrency,
            run_concurrency,
            use_mold,
            zygote_ready
        );

        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await
            .expect("serve http");
    });
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
