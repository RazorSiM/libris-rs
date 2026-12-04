use std::net::SocketAddr;
use std::time::Duration;

use clap::{Parser, Subcommand};
use mimalloc::MiMalloc;
use tracing_subscriber::EnvFilter;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[derive(Parser)]
#[command(name = "api", about = "Libris Pure Rust API & Workers")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the HTTP + SSE server
    Serve {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Run the PostgreSQL job queue worker
    Worker {
        #[arg(
            long,
            default_value = "book-detected,book-parse-file,book-fetch-metadata,book-organize,hardcover-sync,db-maintenance,default"
        )]
        queues: String,
    },
    /// Run the UTC cron scheduler
    Scheduler,
    /// Watch LIBRIS_INBOX_PATH for new EPUB files
    InboxWatch,
    /// Run SQLx database migrations
    Migrate {
        #[arg(long)]
        force: bool,
    },
    /// Export OpenAPI 3.1 JSON specification
    OpenapiExport {
        #[arg(long, default_value = "openapi.json")]
        output: String,
    },
    /// Generate a new base64 APP_KEY
    KeyGenerate,
    /// Run API server, worker, scheduler, and inbox watcher in a single process
    All {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        port: Option<u16>,
    },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    if let Ok(raw) = std::env::var("TOKIO_WORKER_THREADS")
        && let Ok(threads) = raw.trim().parse::<usize>()
        && threads > 0
    {
        builder.worker_threads(threads);
    }
    let runtime = builder.build()?;
    let res = runtime.block_on(async_main(cli));
    runtime.shutdown_timeout(Duration::from_secs(5));
    res
}

async fn async_main(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {

    if let Commands::KeyGenerate = &cli.command {
        println!("{}", app::crypto::generate_app_key());
        return Ok(());
    }

    if let Commands::OpenapiExport { output } = &cli.command {
        let json = serde_json::to_string_pretty(&app::http::openapi_spec())?;
        std::fs::write(output, format!("{json}\n"))?;
        println!("Exported OpenAPI spec to {output}");
        return Ok(());
    }

    let config = app::config::AppConfig::from_env()?;
    let filter = EnvFilter::try_new(&config.log_level).unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let pool = app::db::create_pool(&config).await?;
    let (shutdown_tx, shutdown_rx) = spawn_shutdown_signal();

    match cli.command {
        Commands::Migrate { force: _ } => {
            app::db::run_migrations(&pool).await?;
            tracing::info!("Migrations applied");
        }
        Commands::Serve { host, port } => {
            let bind_host = host.unwrap_or_else(|| config.app_host.clone());
            let bind_port = port.unwrap_or(config.app_port);

            let drain_timeout = Duration::from_secs(config.shutdown_drain_timeout_secs);
            let drain_timeout_secs = config.shutdown_drain_timeout_secs;
            let state = app::state::AppState::new(pool.clone(), config)?;
            let sse_hub = state.sse.clone();
            let cache = state.cache.clone();

            let (router, limiters) = app::http::build_router_with_cleanup(state);
            let listener = tokio::net::TcpListener::bind((bind_host.as_str(), bind_port)).await?;
            let local_addr = listener.local_addr()?;
            tracing::info!("Libris API listening on http://{local_addr}");

            let cache_task = cache.spawn_listener();
            let sse_task = app::realtime::sse::spawn_pg_listener(pool, sse_hub.clone());
            let limiter_task = limiters.spawn_cleanup();

            let mut http_shutdown = shutdown_rx.clone();
            let mut drain_watch = shutdown_rx.clone();
            let serve_fut = axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(async move {
                    app::queue::wait_for_shutdown(&mut http_shutdown).await;
                    tracing::info!("HTTP server shutting down; closing active SSE streams");
                    sse_hub.close_all();
                });
            let serve_res = tokio::select! {
                res = serve_fut => res.map_err(Box::<dyn std::error::Error>::from),
                _ = async {
                    app::queue::wait_for_shutdown(&mut drain_watch).await;
                    tokio::time::sleep(drain_timeout).await;
                } => {
                    tracing::warn!(drain_timeout_secs, "HTTP drain deadline exceeded");
                    Ok(())
                }
            };
            cache_task.abort();
            sse_task.abort();
            limiter_task.abort();
            let _ = cache_task.await;
            let _ = sse_task.await;
            let _ = limiter_task.await;
            serve_res?;
        }
        Commands::Worker { queues } => {
            let keys = app::crypto::AppKeys::derive(&config.master_key, config.app_env)?;
            let queue_list: Vec<String> = queues
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            let drain_timeout = Duration::from_secs(config.shutdown_drain_timeout_secs);
            let ctx = app::queue::JobContext {
                pool: pool.clone(),
                config,
                keys,
                queue: app::queue::QueueClient::new(pool),
                lease: None,
            };
            let worker = app::queue::worker::Worker::new(ctx);
            let lease_handle = worker.active_lease_handle();
            let mut drain_watch = shutdown_rx.clone();
            let worker_res = tokio::select! {
                res = worker.run(queue_list, shutdown_rx) => res.map_err(Box::<dyn std::error::Error>::from),
                _ = async {
                    app::queue::wait_for_shutdown(&mut drain_watch).await;
                    tokio::time::sleep(drain_timeout).await;
                } => {
                    tracing::warn!(drain_timeout_secs = drain_timeout.as_secs(), "Worker drain deadline exceeded");
                    Ok(())
                }
            };
            lease_handle.release_active_lease().await;
            worker_res?;
        }
        Commands::Scheduler => {
            let drain_timeout = Duration::from_secs(config.shutdown_drain_timeout_secs);
            let queue = app::queue::QueueClient::new(pool.clone());
            let mut drain_watch = shutdown_rx.clone();
            tokio::select! {
                res = app::queue::scheduler::run(pool, queue, shutdown_rx) => res?,
                _ = async {
                    app::queue::wait_for_shutdown(&mut drain_watch).await;
                    tokio::time::sleep(drain_timeout).await;
                } => {
                    tracing::warn!(drain_timeout_secs = drain_timeout.as_secs(), "Scheduler drain deadline exceeded");
                }
            }
        }
        Commands::InboxWatch => {
            let drain_timeout = Duration::from_secs(config.shutdown_drain_timeout_secs);
            let queue = app::queue::QueueClient::new(pool);
            let mut drain_watch = shutdown_rx.clone();
            tokio::select! {
                res = app::watcher::inbox_watch::run(config, queue, shutdown_rx) => res?,
                _ = async {
                    app::queue::wait_for_shutdown(&mut drain_watch).await;
                    tokio::time::sleep(drain_timeout).await;
                } => {
                    tracing::warn!(drain_timeout_secs = drain_timeout.as_secs(), "Inbox watcher drain deadline exceeded");
                }
            }
        }
        Commands::All { host, port } => {
            app::db::run_migrations(&pool).await?;
            let bind_host = host.unwrap_or_else(|| config.app_host.clone());
            let bind_port = port.unwrap_or(config.app_port);

            let state = app::state::AppState::new(pool.clone(), config.clone())?;
            let sse_hub = state.sse.clone();
            let cache = state.cache.clone();

            let worker_ctx = app::queue::JobContext {
                pool: pool.clone(),
                config: config.clone(),
                keys: (*state.keys).clone(),
                queue: state.queue.clone(),
                lease: None,
            };
            let queues: Vec<String> = app::db::repos::jobs::ALL_QUEUES
                .iter()
                .map(|s| (*s).to_owned())
                .collect();

            let (router, limiters) = app::http::build_router_with_cleanup(state.clone());
            let listener = tokio::net::TcpListener::bind((bind_host.as_str(), bind_port)).await?;
            let local_addr = listener.local_addr()?;
            tracing::info!("Libris all-in-one listening on http://{local_addr}");

            let cache_task = cache.spawn_listener();
            let sse_task = app::realtime::sse::spawn_pg_listener(pool.clone(), sse_hub.clone());
            let limiter_task = limiters.spawn_cleanup();

            let drain_timeout = Duration::from_secs(config.shutdown_drain_timeout_secs);
            let worker = app::queue::worker::Worker::new(worker_ctx);
            let lease_handle = worker.active_lease_handle();
            let scheduler_queue = state.queue.clone();
            let watcher_queue = state.queue;

            let mut http_shutdown = shutdown_rx.clone();
            let worker_shutdown = shutdown_rx.clone();
            let scheduler_shutdown = shutdown_rx.clone();
            let watcher_shutdown = shutdown_rx;

            let res = Box::pin(app::queue::run_coordinated_with_timeout(
                shutdown_tx,
                drain_timeout,
                ("http", async {
                    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
                        .with_graceful_shutdown(async move {
                            app::queue::wait_for_shutdown(&mut http_shutdown).await;
                            tracing::info!("HTTP server shutting down; closing active SSE streams");
                            sse_hub.close_all();
                        })
                        .await
                        .map_err(app::error::AppError::from)
                }),
                ("worker", worker.run(queues, worker_shutdown)),
                (
                    "scheduler",
                    app::queue::scheduler::run(pool, scheduler_queue, scheduler_shutdown),
                ),
                (
                    "inbox-watch",
                    app::watcher::inbox_watch::run(config, watcher_queue, watcher_shutdown),
                ),
            ))
            .await;
            lease_handle.release_active_lease().await;
            cache_task.abort();
            sse_task.abort();
            limiter_task.abort();
            let _ = cache_task.await;
            let _ = sse_task.await;
            let _ = limiter_task.await;
            res?;
        }
        Commands::KeyGenerate | Commands::OpenapiExport { .. } => unreachable!(),
    }

    Ok(())
}

fn spawn_shutdown_signal() -> (tokio::sync::watch::Sender<bool>, tokio::sync::watch::Receiver<bool>) {
    let (tx, rx) = tokio::sync::watch::channel(false);
    let signal_tx = tx.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        let _ = signal_tx.send(true);
    });
    (tx, rx)
}
