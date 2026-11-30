use anyhow::{Context, Result};
use logrs::{error, info};
use sqlx::{AnyPool, ConnectOptions, Executor, any::AnyPoolOptions};
use std::path::{Path, PathBuf};

use crate::constants::database::{
    ACQUIRE_TIMEOUT_SECS, BUSY_TIMEOUT_SECS, DEFAULT_DB_URL, DEFAULT_MAX_CONNECTIONS,
    DEFAULT_MIN_CONNECTIONS, IDLE_TIMEOUT_SECS, MAX_LIFETIME_SECS,
};

/// 数据库连接池（统一支持 Sqlite / Postgres）
pub type DbPool = AnyPool;

/// 支持的数据库类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbKind {
    Sqlite,
    Postgres,
}

impl DbKind {
    pub fn detect(url: &str) -> Self {
        if url.starts_with("postgres") {
            DbKind::Postgres
        } else {
            DbKind::Sqlite
        }
    }
}

/// 初始化数据库连接池
pub async fn init_db(settings: &DbPoolSettings) -> Result<DbPool> {
    info!("初始化数据库连接池：{}", settings.url);

    let (max_connections, min_connections) = settings.resolve_connection_limits();

    // Ensure Any drivers (SQLite/Postgres) are registered before connecting.
    sqlx::any::install_default_drivers();

    let mut pool_options = AnyPoolOptions::new()
        .max_connections(max_connections)
        .min_connections(min_connections)
        .acquire_timeout(std::time::Duration::from_secs(ACQUIRE_TIMEOUT_SECS))
        .idle_timeout(std::time::Duration::from_secs(IDLE_TIMEOUT_SECS))
        .max_lifetime(std::time::Duration::from_secs(MAX_LIFETIME_SECS));

    if DbKind::detect(&settings.url) == DbKind::Sqlite {
        let busy_timeout_ms = BUSY_TIMEOUT_SECS * 1_000;
        pool_options = pool_options.after_connect(move |connection, _metadata| {
            Box::pin(async move {
                let statement = format!("PRAGMA busy_timeout = {busy_timeout_ms}");
                connection.execute(sqlx::AssertSqlSafe(statement)).await?;
                connection.execute("PRAGMA foreign_keys = ON").await?;
                Ok(())
            })
        });
    }

    let pool = pool_options.connect(&settings.url).await?;

    info!("数据库连接池初始化成功");
    Ok(pool)
}

/// 运行数据库迁移（根据 DbKind 选择目录）
pub async fn run_migrations(pool: &DbPool, url: &str) -> Result<()> {
    info!("开始运行数据库迁移");
    let kind = DbKind::detect(url);
    let path = migration_path(kind);

    match sqlx::migrate::Migrator::new(path).await?.run(pool).await {
        Ok(_) => {
            info!("数据库迁移完成");
            Ok(())
        }
        Err(e) => {
            error!("数据库迁移失败：{}", e);
            Err(anyhow::anyhow!("数据库迁移失败：{}", e))
        }
    }
}

pub async fn has_pending_sqlite_migrations(pool: &DbPool) -> Result<bool> {
    let migrator = sqlx::migrate::Migrator::new(migration_path(DbKind::Sqlite)).await?;
    let table_exists: i64 = sqlx::query_scalar(
        "SELECT CASE WHEN EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations') THEN 1 ELSE 0 END",
    )
    .fetch_one(pool)
    .await?;
    if table_exists == 0 {
        return Ok(migrator.iter().next().is_some());
    }

    let applied: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
        .fetch_all(pool)
        .await?;
    Ok(migrator
        .iter()
        .any(|migration| !applied.contains(&migration.version)))
}

fn migration_path(kind: DbKind) -> PathBuf {
    let subpath = match kind {
        DbKind::Sqlite => "migrations",
        DbKind::Postgres => "migrations_pg",
    };

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(subpath);
    if manifest_dir.exists() {
        return manifest_dir;
    }

    let cwd_relative = PathBuf::from(".").join(subpath);
    if cwd_relative.exists() {
        return cwd_relative;
    }

    let repo_root_relative = PathBuf::from("./crates/board").join(subpath);
    if repo_root_relative.exists() {
        return repo_root_relative;
    }

    cwd_relative
}

pub async fn backup_sqlite_before_migrations(pool: &DbPool, url: &str) -> Result<Option<PathBuf>> {
    let Some(database_path) = sqlite_file_path(url)? else {
        return Ok(None);
    };

    let user_table_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_one(pool)
    .await
    .with_context(|| {
        format!(
            "checking {} for a pre-migration backup",
            database_path.display()
        )
    })?;
    if user_table_count == 0 {
        return Ok(None);
    }

    let parent = database_path
        .parent()
        .context("SQLite database path has no parent")?;
    let file_name = database_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow::anyhow!("SQLite database URL has no file name"))?;
    let prefix = format!("{file_name}.bkp");
    let mut backups = existing_backups(parent, &prefix)
        .with_context(|| format!("listing SQLite migration backups in {}", parent.display()))?;
    let mut next = backups.last().map_or(1, |(iteration, _)| iteration + 1);
    let mut backup_path = parent.join(format!("{prefix}{next}"));
    while backup_path.exists() {
        next += 1;
        backup_path = parent.join(format!("{prefix}{next}"));
    }

    let escaped = backup_path.to_string_lossy().replace('\'', "''");
    // SQLite does not allow binding a path in VACUUM INTO. The path comes from
    // the configured database URL and embedded quotes are escaped above.
    sqlx::query(sqlx::AssertSqlSafe(format!("VACUUM INTO '{escaped}'")))
        .execute(pool)
        .await
        .with_context(|| {
            format!(
                "creating SQLite pre-migration backup at {}",
                backup_path.display()
            )
        })?;

    backups.push((next, backup_path.clone()));
    backups.sort_by_key(|(iteration, _)| *iteration);
    let remove_count = backups.len().saturating_sub(3);
    for (_, path) in backups.into_iter().take(remove_count) {
        let _ = std::fs::remove_file(path);
    }

    info!("SQLite migration backup created: {}", backup_path.display());
    Ok(Some(backup_path))
}

pub(crate) fn sqlite_file_path(url: &str) -> Result<Option<PathBuf>> {
    let Some(location) = url.strip_prefix("sqlite:") else {
        return Ok(None);
    };
    let (location, query) = location.split_once('?').unwrap_or((location, ""));
    let filename = location.strip_prefix("//").unwrap_or(location);
    if matches!(filename, "" | ":memory:" | "file::memory:")
        || url::form_urlencoded::parse(query.as_bytes())
            .any(|(key, value)| key == "mode" && value == "memory")
    {
        return Ok(None);
    }
    // The Any pool normalizes the URL before handing it to the SQLite driver.
    let options = sqlx::sqlite::SqliteConnectOptions::from_url(&url::Url::parse(url)?)?;
    let filename = options
        .get_filename()
        .to_str()
        .context("invalid SQLite filename")?;
    Ok(Some(
        Path::new(".").join(filename.strip_prefix("file:").unwrap_or(filename)),
    ))
}

fn existing_backups(directory: &Path, prefix: &str) -> Result<Vec<(u64, PathBuf)>> {
    let mut backups = Vec::new();
    let dir = if directory.as_os_str().is_empty() {
        Path::new(".")
    } else {
        directory
    };
    if !dir.exists() {
        return Ok(backups);
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(iteration) = name
            .strip_prefix(prefix)
            .and_then(|value| value.parse::<u64>().ok())
        {
            backups.push((iteration, entry.path()));
        }
    }
    backups.sort_by_key(|(iteration, _)| *iteration);
    Ok(backups)
}

/// 数据库连接配置
#[derive(Debug, Clone)]
pub struct DbPoolSettings {
    pub url: String,
    pub max_connections: Option<u32>,
    pub min_connections: Option<u32>,
}

impl Default for DbPoolSettings {
    fn default() -> Self {
        Self {
            url: DEFAULT_DB_URL.to_string(),
            max_connections: Some(DEFAULT_MAX_CONNECTIONS),
            min_connections: Some(DEFAULT_MIN_CONNECTIONS),
        }
    }
}

impl DbPoolSettings {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Default::default()
        }
    }

    pub fn with_max_connections(mut self, max_connections: impl Into<Option<u32>>) -> Self {
        self.max_connections = max_connections.into();
        self
    }

    pub fn with_min_connections(mut self, min_connections: impl Into<Option<u32>>) -> Self {
        self.min_connections = min_connections.into();
        self
    }

    pub fn resolve_connection_limits(&self) -> (u32, u32) {
        let max = self
            .max_connections
            .unwrap_or(DEFAULT_MAX_CONNECTIONS)
            .max(1);
        let desired_min = self.min_connections.unwrap_or(DEFAULT_MIN_CONNECTIONS);
        let min = desired_min.min(max);
        if desired_min > max {
            info!(
                "数据库连接池最小连接数 {} 大于最大连接数 {}，已自动调整为 {}",
                desired_min, max, min
            );
        }
        (max, min)
    }

    pub async fn create_pool(&self) -> Result<DbPool> {
        init_db(self).await
    }
}
