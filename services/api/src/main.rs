use std::net::SocketAddr;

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

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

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
    let shutdown_rx = spawn_shutdown_signal();

    match cli.command {
        Commands::Migrate { force: _ } => {
            app::db::run_migrations(&pool).await?;
            tracing::info!("Migrations applied");
        }
        Commands::Serve { host, port } => {
            let bind_host = host.unwrap_or_else(|| config.app_host.clone());
            let bind_port = port.unwrap_or(config.app_port);
            let addr: SocketAddr = format!("{bind_host}:{bind_port}").parse()?;

            let state = app::state::AppState::new(pool.clone(), config)?;
            let cache_task = state.cache.spawn_listener();
            let sse_task = app::realtime::sse::spawn_pg_listener(pool, state.sse.clone());
            let sse_hub = state.sse.clone();

            let router = app::http::build_router(state);
            let listener = tokio::net::TcpListener::bind(addr).await?;
            tracing::info!("Libris API listening on http://{addr}");
            let mut http_shutdown = shutdown_rx.clone();
            axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(async move {
                    app::queue::wait_for_shutdown(&mut http_shutdown).await;
                    tracing::info!("HTTP server shutting down; closing active SSE streams");
                    sse_hub.close_all();
                })
                .await?;
            cache_task.abort();
            sse_task.abort();
        }
        Commands::Worker { queues } => {
            let keys = app::crypto::AppKeys::derive(&config.master_key, config.app_env)?;
            let queue_list: Vec<String> = queues
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            let ctx = app::queue::JobContext {
                pool: pool.clone(),
                config,
                keys,
                queue: app::queue::QueueClient::new(pool),
                lease: None,
            };
            app::queue::worker::Worker::new(ctx)
                .run(queue_list, shutdown_rx)
                .await?;
        }
        Commands::Scheduler => {
            let queue = app::queue::QueueClient::new(pool.clone());
            app::queue::scheduler::run(pool, queue, shutdown_rx).await?;
        }
        Commands::InboxWatch => {
            let queue = app::queue::QueueClient::new(pool);
            app::watcher::inbox_watch::run(config, queue, shutdown_rx).await?;
        }
        Commands::All { host, port } => {
            app::db::run_migrations(&pool).await?;
            let bind_host = host.unwrap_or_else(|| config.app_host.clone());
            let bind_port = port.unwrap_or(config.app_port);
            let addr: SocketAddr = format!("{bind_host}:{bind_port}").parse()?;

            let state = app::state::AppState::new(pool.clone(), config.clone())?;
            let cache_task = state.cache.spawn_listener();
            let sse_task = app::realtime::sse::spawn_pg_listener(pool.clone(), state.sse.clone());
            let sse_hub = state.sse.clone();

            let worker_ctx = app::queue::JobContext {
                pool: pool.clone(),
                config: config.clone(),
                keys: state.keys.clone(),
                queue: state.queue.clone(),
                lease: None,
            };
            let queues: Vec<String> = app::db::repos::jobs::ALL_QUEUES
                .iter()
                .map(|s| (*s).to_owned())
                .collect();

            let router = app::http::build_router(state.clone());
            let listener = tokio::net::TcpListener::bind(addr).await?;
            tracing::info!("Libris all-in-one listening on http://{addr}");

            let worker = app::queue::worker::Worker::new(worker_ctx);
            let scheduler_queue = state.queue.clone();
            let watcher_queue = state.queue;

            let mut http_shutdown = shutdown_rx.clone();
            let worker_shutdown = shutdown_rx.clone();
            let scheduler_shutdown = shutdown_rx.clone();
            let watcher_shutdown = shutdown_rx;

            let res = tokio::try_join!(
                async {
                    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
                        .with_graceful_shutdown(async move {
                            app::queue::wait_for_shutdown(&mut http_shutdown).await;
                            tracing::info!("HTTP server shutting down; closing active SSE streams");
                            sse_hub.close_all();
                        })
                        .await
                        .map_err(app::error::AppError::from)
                },
                worker.run(queues, worker_shutdown),
                app::queue::scheduler::run(pool, scheduler_queue, scheduler_shutdown),
                app::watcher::inbox_watch::run(config, watcher_queue, watcher_shutdown),
            );
            cache_task.abort();
            sse_task.abort();
            res?;
        }
        Commands::KeyGenerate | Commands::OpenapiExport { .. } => unreachable!(),
    }

    Ok(())
}

fn spawn_shutdown_signal() -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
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
        let _ = tx.send(true);
    });
    rx
}
