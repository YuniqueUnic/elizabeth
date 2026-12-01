pub mod authz;
mod chunk_temp_storage;
pub mod cmd;
pub mod config;
pub mod constants;
pub mod db;
pub mod errors;
mod handlers;
pub(crate) use handlers::client_ip;
mod init;
pub mod middleware;
pub use board_protocol::dto;
pub use board_protocol::models;
pub mod repository;
pub mod route;
mod scheduler;
pub mod services;
pub mod state;
pub mod storage;
mod tasks;
pub mod validation;
pub mod websocket;

#[cfg(test)]
mod tests;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;

use clap::Parser;
use shadow_rs::shadow;

use crate::config::{AppConfig, AuthConfig, RoomConfig, ServerConfig, StorageConfig};
use crate::constants::{
    storage::DEFAULT_STORAGE_ROOT, upload::DEFAULT_UPLOAD_RESERVATION_TTL_SECONDS,
};
use crate::db::{
    DbKind, DbPoolSettings, backup_sqlite_before_migrations, has_pending_sqlite_migrations,
    init_db, run_migrations,
};
use crate::init::{cfg_service, const_service, log_service};
use crate::middleware::MiddlewareScheduledTask;
use crate::repository::RoomUploadReservationRepository;
use crate::scheduler::{SchedulerHandle, TaskRegistration, TaskScheduler};
use crate::state::AppState;
use crate::tasks::{RoomLifecycleTask, TokenCleanupTask, UploadCleanupTask};
use configrs::Config;
use sqlx::sqlite::SqliteJournalMode;

shadow!(build);

pub async fn run() -> anyhow::Result<()> {
    const_service::init();

    let cli = cmd::Cli::parse();
    // Secrets (jwt_secret / db credentials) are redacted by custom Debug impls.
    println!("Parsed CLI arguments: {cli:?}");
    match cli {
        cmd::Cli::Start(args) => {
            let cfg = cfg_service::init(&args)?;
            start_server(&cfg).await?
        }
        cmd::Cli::Health { common } => cmd::health::run(&common).await?,
        cmd::Cli::ResetAdminPassword {
            common,
            username,
            password,
        } => {
            let cfg = cfg_service::init(&common)?;
            reset_admin_password(&cfg, &username, &password).await?
        }
        #[cfg(feature = "completions")]
        cmd::Cli::Completions { shell } => cmd::output_completions(shell)?,
    }
    Ok(())
}

async fn reset_admin_password(cfg: &Config, username: &str, password: &str) -> anyhow::Result<()> {
    log_service::init(cfg);
    let db_settings = DbPoolSettings::new(cfg.app.database.url.clone());
    let db_pool = init_db(&db_settings).await?;
    run_migrations(&db_pool, &cfg.app.database.url).await?;
    use crate::repository::IAdminAccountRepository;
    let repo = crate::repository::AdminAccountRepository::new(Arc::new(db_pool));
    let existing = repo
        .find_by_username(username)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to load admin account: {e}"))?;
    let Some(account) = existing else {
        anyhow::bail!(
            "Admin account '{username}' does not exist; bootstrap it with the environment variable instead"
        );
    };
    crate::services::admin_auth::validate_password(password)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let hash = crate::services::PasswordHashService
        .hash(password.to_owned())
        .await?;
    repo.update_password(account.id, hash).await?;
    println!("Admin '{username}' password updated; existing sessions are invalidated");
    Ok(())
}

async fn start_server(cfg: &Config) -> anyhow::Result<()> {
    // Initialize logging first so startup diagnostics respect log level.
    // Config Debug redacts jwt.secret, room passwords, and DB credentials.
    log_service::init(cfg);
    log::info!("Starting server with config: {cfg:#?}");

    // 初始化数据库
    let db_url = cfg.app.database.url.clone();
    let storage_root = if cfg.app.storage.root.trim().is_empty() {
        PathBuf::from(DEFAULT_STORAGE_ROOT)
    } else {
        PathBuf::from(&cfg.app.storage.root)
    };
    init::check_writable_directories(&db_url, &storage_root)?;
    let sqlite_journal = parse_sqlite_journal_mode(cfg.app.database.journal_mode.as_str());
    let db_settings = DbPoolSettings::new(db_url.clone())
        .with_max_connections(cfg.app.database.max_connections)
        .with_min_connections(cfg.app.database.min_connections);
    let db_pool = init_db(&db_settings).await?;
    if matches!(DbKind::detect(&db_url), DbKind::Sqlite) {
        apply_sqlite_journal_mode(&db_pool, sqlite_journal).await?;
        if has_pending_sqlite_migrations(&db_pool).await? {
            backup_sqlite_before_migrations(&db_pool, &db_url).await?;
        }
    }
    run_migrations(&db_pool, &db_url).await?;
    let db_pool = Arc::new(db_pool);

    // 创建应用配置
    let app_config = AppConfig {
        server: ServerConfig {
            host: cfg.app.server.addr.clone(),
            port: cfg.app.server.port,
        },
        database: crate::config::DatabaseConfig {
            url: cfg.app.database.url.clone(),
            max_connections: cfg.app.database.max_connections.unwrap_or(10),
            min_connections: cfg.app.database.min_connections.unwrap_or(1),
            journal_mode: cfg.app.database.journal_mode.clone(),
        },
        storage: StorageConfig {
            root: storage_root,
            upload_reservation_ttl_seconds: if cfg.app.upload.reservation_ttl_seconds <= 0 {
                DEFAULT_UPLOAD_RESERVATION_TTL_SECONDS
            } else {
                cfg.app.upload.reservation_ttl_seconds
            },
            s3: match cfg.app.storage.backend {
                configrs::StorageBackendKind::S3 => {
                    cfg.app
                        .storage
                        .s3
                        .clone()
                        .map(|s3| crate::config::S3StorageConfig {
                            endpoint: s3.endpoint,
                            bucket: s3.bucket,
                            access_key_id: s3.access_key_id,
                            secret_access_key: s3.secret_access_key,
                            region: s3.region,
                        })
                }
                configrs::StorageBackendKind::Fs => None,
            },
            transfer: match cfg.app.storage.transfer {
                configrs::TransferMode::Proxy => crate::config::TransferMode::Proxy,
                configrs::TransferMode::Presigned => crate::config::TransferMode::Presigned,
            },
            presign_base_url: cfg.app.storage.presign_base_url.clone(),
            presign_ttl_seconds: cfg.app.storage.presign_ttl_seconds as i64,
            global_dedup: cfg.app.storage.global_dedup,
        },
        room: RoomConfig::try_from(&cfg.app.room)?,
        auth: AuthConfig::new(cfg.app.jwt.secret.clone())
            .map_err(|e| anyhow::anyhow!("Invalid JWT config: {}", e))?
            .with_ttl(cfg.app.jwt.ttl_seconds)
            .with_leeway(cfg.app.jwt.leeway_seconds)
            .with_refresh_policy(
                cfg.app.jwt.refresh_ttl_seconds,
                cfg.app.jwt.cleanup_interval_seconds,
                cfg.app.jwt.enable_refresh_token_rotation,
            ),
    };

    // 创建应用状态
    let app_state = Arc::new(AppState::new(app_config, db_pool)?);
    let migrated_passwords = crate::services::migrate_legacy_room_passwords(
        &app_state.db_pool,
        app_state.password_hash_service(),
    )
    .await?;
    if migrated_passwords > 0 {
        log::info!(
            "Migrated {} legacy room passwords to Argon2id",
            migrated_passwords
        );
    }

    // 管理员账号 bootstrap：仅账号表为空且配置了引导环境变量时创建
    crate::services::admin_auth::bootstrap_admin_account(&app_state.db_pool)
        .await
        .map_err(|error| anyhow::anyhow!("Admin account bootstrap failed: {error}"))?;

    let addr: SocketAddr = format!("{}:{}", cfg.app.server.addr, cfg.app.server.port).parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let actual_addr = listener.local_addr()?;

    let (scalar_path, router, middleware_tasks) = build_api_router(app_state.clone(), cfg)?;
    let scheduler = start_scheduler(app_state, cfg, middleware_tasks)?;
    let scheduler_cancellation = scheduler.cancellation_token();

    println!("Server listening on http://{actual_addr}");
    println!("Scalar listening on http://{actual_addr}{}", scalar_path);

    let result = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(scheduler_cancellation))
    .await
    .map_err(anyhow::Error::new);
    scheduler.shutdown().await;
    result
}

fn parse_sqlite_journal_mode(value: &str) -> SqliteJournalMode {
    match value.to_ascii_lowercase().as_str() {
        "delete" => SqliteJournalMode::Delete,
        "truncate" => SqliteJournalMode::Truncate,
        "persist" => SqliteJournalMode::Persist,
        "memory" => SqliteJournalMode::Memory,
        "off" => SqliteJournalMode::Off,
        "wal" | "" => SqliteJournalMode::Wal,
        other => {
            log::warn!(
                "Unknown SQLite journal_mode '{}', fallback to WAL. Supported values: wal, delete, truncate, persist, memory, off.",
                other
            );
            SqliteJournalMode::Wal
        }
    }
}

async fn apply_sqlite_journal_mode(
    pool: &crate::db::DbPool,
    mode: SqliteJournalMode,
) -> anyhow::Result<()> {
    let pragma_value = match mode {
        SqliteJournalMode::Delete => "DELETE",
        SqliteJournalMode::Truncate => "TRUNCATE",
        SqliteJournalMode::Persist => "PERSIST",
        SqliteJournalMode::Memory => "MEMORY",
        SqliteJournalMode::Off => "OFF",
        SqliteJournalMode::Wal => "WAL",
    };
    let statement = format!("PRAGMA journal_mode = {pragma_value}");
    sqlx::query(sqlx::AssertSqlSafe(statement))
        .execute(pool)
        .await?;
    Ok(())
}

fn build_api_router(
    app_state: Arc<AppState>,
    cfg: &configrs::Config,
) -> anyhow::Result<(String, axum::Router, Vec<MiddlewareScheduledTask>)> {
    let (status_router, mut api) = route::status::api_router().split_for_parts();
    let (room_router, room_api) = route::room::api_router(app_state.clone()).split_for_parts();
    let (auth_router, auth_api) = route::auth::auth_router(app_state.clone()).split_for_parts();
    let (admin_router, admin_api) = route::admin::api_router(app_state.clone()).split_for_parts();
    let (config_router, config_api) =
        route::config::api_router(app_state.clone()).split_for_parts();

    let router = status_router
        .merge(room_router)
        .merge(auth_router)
        .merge(admin_router)
        .merge(config_router);
    api.merge(room_api);
    api.merge(auth_api);
    api.merge(admin_api);
    api.merge(config_api);
    // The document describes this server, irrespective of the router dependency's version.
    api.info.version = env!("CARGO_PKG_VERSION").into();

    // Expose a machine-consumable OpenAPI document for client generation.
    // Keep it in parallel with the JSON Schema exported via build.rs.
    let openapi_path = format!("{}/openapi.json", route::API_PREFIX);
    let openapi_json = serde_json::to_string_pretty(&api).unwrap_or_else(|e| {
        log::error!("Failed to serialize OpenAPI: {e}");
        "{}".to_string()
    });
    let router = router.route(
        &openapi_path,
        axum::routing::get({
            let openapi_json = openapi_json.clone();
            move || async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    openapi_json.clone(),
                )
            }
        }),
    );

    let (scalar, scalar_path) = route::scalar(api);
    let router = router.merge(scalar);

    // 集成 WebSocket 路由
    let ws_router = route::ws::api_router(app_state.clone());
    let router = router.merge(ws_router);

    // 搜索引擎索引策略（默认防索引）：robots.txt 显式声明，HTML 响应附加 X-Robots-Tag
    let disallow_search_indexing = cfg.app.middleware.security.disallow_search_indexing;
    app_state
        .runtime
        .set_disallow_search_indexing(disallow_search_indexing);
    let runtime = app_state.runtime.clone();
    let router = router.route(
        "/robots.txt",
        axum::routing::get(move || async move {
            (
                [(
                    axum::http::header::CONTENT_TYPE,
                    "text/plain; charset=utf-8",
                )],
                robots_txt_body(runtime.disallow_search_indexing()),
            )
        }),
    );

    // Apply middleware configuration
    let middleware_config = crate::middleware::from_app_config(cfg);
    let middleware = crate::middleware::apply(&middleware_config, router)?;

    // SPA fallback：把嵌入的前端静态资源挂到最低优先级
    // - 精确匹配静态文件（_next/*, favicon.ico 等）→ 直接返回
    // - /api/* 路径 → JSON 404（防止穿透到 SPA）
    // - 所有其他路径 → 返回 index.html（由客户端 React Router 接管）
    let runtime_fallback = app_state.runtime.clone();
    let router = middleware.router.fallback(move |request| {
        spa_fallback(request, runtime_fallback.disallow_search_indexing())
    });

    Ok((scalar_path, router, middleware.scheduled_tasks))
}

/// robots.txt 内容：防索引开启时拒绝全部爬虫，关闭时显式放行
/// （避免关闭时 /robots.txt 落入 SPA fallback 返回 HTML）。
fn robots_txt_body(disallow_search_indexing: bool) -> &'static str {
    if disallow_search_indexing {
        "User-agent: *\nDisallow: /\n"
    } else {
        "User-agent: *\nAllow: /\n"
    }
}

/// Next.js `output: 'export'` 产物目录，由 rust-embed 在编译期打包进二进制
/// 路径在 crate 内部，确保 `cargo publish` 能正确打包。
/// CI / Docker / 本地构建时需先将 `web/out` 复制到此目录。
#[derive(RustEmbed)]
#[folder = "web-out"]
#[exclude = "*.map"] // 排除 source map，减小体积
struct EmbeddedSpa;

/// SPA Fallback Handler（极简三步逻辑）
async fn spa_fallback(request: Request<Body>, disallow_search_indexing: bool) -> Response {
    let path = request.uri().path().trim_start_matches('/').to_string();

    // Step 1：防御拦截 API 路由 — /api/* 绝不降级为 HTML
    if path.starts_with("api/") {
        return (
            StatusCode::NOT_FOUND,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            Body::from(r#"{"error":"Not Found","code":404}"#),
        )
            .into_response();
    }

    // Step 2：精确匹配嵌入的静态资产（_next/*, *.css, *.js, favicon.ico 等）
    if let Some(asset) = EmbeddedSpa::get(&path) {
        let mime = mime_guess::from_path(&path)
            .first_or_octet_stream()
            .to_string();
        return Response::builder()
            .status(StatusCode::OK)
            .header(axum::http::header::CONTENT_TYPE, &mime)
            .body(Body::from(asset.data))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    // Step 2.5：导出的顶层页面（如 /admin → admin.html）优先于房间模板。
    // "admin" 同时是保留房间名（RoomNameValidator 拒绝），不会被房间遮蔽。
    if !path.is_empty()
        && !path.contains('.')
        && let Some(page) = EmbeddedSpa::get(&format!("{path}.html"))
    {
        return Response::builder()
            .status(StatusCode::OK)
            .header(
                axum::http::header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            )
            .header(
                axum::http::header::CACHE_CONTROL,
                HeaderValue::from_static("no-store, max-age=0"),
            )
            .body(Body::from(page.data))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    // Step 3：SPA 智能降级
    // - 空路径（根路由 /）→ 首页 index.html
    // - 含子路径的路由（/room-abc, /my-room 等）→ 房间模板 _.html
    //   （Next.js 静态导出用占位符 "_" 预生成的房间页模板）
    //   客户端 usePathname() 从真实浏览器 URL 读取实际房间名，无水合冲突
    let fallback_file = if path.is_empty() {
        "index.html"
    } else {
        "_.html"
    };

    serve_html_asset(fallback_file, disallow_search_indexing)
}

fn serve_html_asset(name: &str, disallow_search_indexing: bool) -> Response {
    match EmbeddedSpa::get(name) {
        Some(html) => {
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(
                    axum::http::header::CONTENT_TYPE,
                    HeaderValue::from_static("text/html; charset=utf-8"),
                )
                .header(
                    axum::http::header::CACHE_CONTROL,
                    HeaderValue::from_static("no-store, max-age=0"),
                );
            if disallow_search_indexing {
                builder = builder.header(
                    axum::http::header::HeaderName::from_static("x-robots-tag"),
                    HeaderValue::from_static("noindex"),
                );
            }
            builder
                .body(Body::from(html.data))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "Frontend asset '{}' not embedded. Run `bun run build:embedded` in web/ first, or rebuild `elizabeth-board` without `ELIZABETH_SKIP_WEB_BUILD`.",
                name
            ),
        )
            .into_response(),
    }
}

fn start_scheduler(
    app_state: Arc<AppState>,
    cfg: &Config,
    middleware_tasks: Vec<MiddlewareScheduledTask>,
) -> anyhow::Result<SchedulerHandle> {
    let room_interval = std::time::Duration::from_secs(cfg.app.gc.interval_seconds);
    let auth_interval =
        std::time::Duration::from_secs(app_state.config.auth.cleanup_interval_seconds);
    let timeout = std::time::Duration::from_secs(300);
    let upload_repository = Arc::new(RoomUploadReservationRepository::new(
        app_state.db_pool.clone(),
    ));

    let mut registrations = vec![
        TaskRegistration {
            interval: room_interval,
            timeout,
            task: Arc::new(RoomLifecycleTask::new(
                app_state.services.room_lifecycle.clone(),
                app_state.connection_manager.clone(),
                cfg.app.gc.batch_limit.clamp(1, 10_000),
                app_state.config.room.share_disabled_lock_duration,
            )),
        },
        TaskRegistration {
            interval: auth_interval,
            timeout,
            task: Arc::new(TokenCleanupTask::new(
                app_state.services.refresh_token_service.clone(),
            )),
        },
        TaskRegistration {
            interval: room_interval,
            timeout,
            task: Arc::new(UploadCleanupTask::new(
                upload_repository,
                app_state.storage_root().clone(),
            )),
        },
    ];
    registrations.extend(
        middleware_tasks
            .into_iter()
            .map(|scheduled| TaskRegistration {
                interval: scheduled.interval,
                timeout: std::time::Duration::from_secs(5),
                task: scheduled.task,
            }),
    );
    Ok(TaskScheduler::new(registrations)?.start())
}

async fn shutdown_signal(cancellation: tokio_util::sync::CancellationToken) {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            log::warn!("Failed to install Ctrl+C handler: {error}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => log::warn!("Failed to install SIGTERM handler: {error}"),
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    cancellation.cancel();
}
