use anyhow::{Context, Result, bail};
use board::db::{DbPoolSettings, init_db};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{fs, net::TcpListener, process::Stdio, time::Duration};
use tokio::process::Command;

#[tokio::test]
async fn repairing_both_mounts_allows_migration_and_preserves_the_upload_on_restart() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let data = root.path().join("data");
    let storage = root.path().join("storage");
    let database = data.join("room board.db");
    let mut config = configrs::Config::default();
    config.app.server.addr = "127.0.0.1".into();
    config.app.server.port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    config.app.database.url = format!(
        "sqlite://{}/unused/../data/room%20board.db?mode=rwc",
        root.path().display()
    );
    config.app.storage.root = storage.to_string_lossy().into_owned();
    config.app.jwt.secret = uuid::Uuid::new_v4().to_string();
    let config_path = root.path().join("config.yaml");
    fs::write(&config_path, serde_yaml::to_string(&config)?)?;
    let board = |subcommand: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_board"));
        cmd.arg(subcommand)
            .arg("--config-file")
            .arg(&config_path)
            .current_dir(root.path())
            .env_clear()
            .kill_on_drop(true);
        cmd
    };

    let missing = tokio::time::timeout(Duration::from_secs(10), board("run").output()).await??;
    assert!(!missing.status.success());
    assert!(
        String::from_utf8(missing.stderr)?.contains(&format!("data directory {}", data.display()))
    );
    assert!(!data.exists());
    assert!(!storage.exists());

    for mount in [&data, &storage] {
        #[cfg(unix)]
        if !rustix::process::geteuid().is_root() {
            fs::create_dir(mount)?;
            fs::set_permissions(mount, fs::Permissions::from_mode(0o555))?;
            continue;
        }
        // A non-directory blocks writes even for a privileged test runner.
        fs::write(mount, b"unavailable mount")?;
    }
    for (kind, mount) in [("data", &data), ("storage", &storage)] {
        let result = tokio::time::timeout(Duration::from_secs(10), board("run").output()).await??;
        assert!(!result.status.success());
        let error = String::from_utf8(result.stderr)?;
        assert!(
            error.contains(&format!("{kind} directory {}", mount.display())),
            "{error}"
        );
        #[cfg(unix)]
        assert!(
            error.contains(&format!("uid {}", rustix::process::geteuid().as_raw())),
            "{error}"
        );
        assert!(!database.exists());
        #[cfg(unix)]
        if mount.is_dir() {
            assert!(error.contains(&format!(
                "chown -R {}:{}",
                rustix::process::geteuid().as_raw(),
                rustix::process::getegid().as_raw()
            )));
            fs::set_permissions(mount, fs::Permissions::from_mode(0o700))?;
            continue;
        }
        fs::remove_file(mount)?;
        fs::create_dir(mount)?;
    }
    assert!(!root.path().join("unused").exists());

    // Seed an existing SQLite database and an upload before the first migration.
    let pool = init_db(&DbPoolSettings::new(&config.app.database.url)).await?;
    sqlx::query("CREATE TABLE upgrade_fixture (filename TEXT NOT NULL)")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO upgrade_fixture VALUES ('original.txt')")
        .execute(&pool)
        .await?;
    pool.close().await;
    fs::write(storage.join("original.txt"), b"original upload")?;

    for _ in 0..2 {
        let mut child = board("run")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let ready = async {
            loop {
                if board("health").output().await?.status.success() {
                    return Ok::<_, std::io::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        };
        tokio::select! {
            status = child.wait() => bail!("server exited before becoming healthy: {}", status?),
            result = tokio::time::timeout(Duration::from_secs(15), ready) => result.context("server did not become healthy")??,
        }
        child.kill().await?;
    }
    let backup = data.join("room board.db.bkp1");
    assert!(backup.is_file());
    assert!(!data.join("room board.db.bkp2").exists());
    for path in [&database, &backup] {
        let pool = init_db(&DbPoolSettings::new(format!(
            "sqlite://{}?mode=ro",
            path.display()
        )))
        .await?;
        let filename: String = sqlx::query_scalar("SELECT filename FROM upgrade_fixture")
            .fetch_one(&pool)
            .await?;
        assert_eq!(fs::read(storage.join(filename))?, b"original upload");
        pool.close().await;
    }
    Ok(())
}
