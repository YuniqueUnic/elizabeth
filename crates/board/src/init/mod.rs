pub(crate) mod cfg_service;
pub(crate) mod const_service;
pub(crate) mod log_service;

use std::{fs, io, path::Path, time::SystemTime};

pub(crate) fn check_writable_directories(db_url: &str, storage_root: &Path) -> anyhow::Result<()> {
    let database = crate::db::sqlite_file_path(db_url)?;
    let data_dir = database.as_deref().and_then(Path::parent);
    let timestamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_nanos();
    let probe_name = format!(".elizabeth-write-{}-{timestamp}", std::process::id());
    let probe = |dir: &Path| {
        let probe = dir.join(&probe_name);
        drop(fs::File::create_new(&probe)?);
        fs::remove_file(probe)
    };
    if let Some(dir) = data_dir {
        probe(dir).map_err(|e| directory_error("data", dir, e))?;
    }
    fs::create_dir_all(storage_root)
        .and_then(|()| probe(storage_root))
        .map_err(|e| directory_error("storage", storage_root, e))
}

fn directory_error(kind: &str, dir: &Path, error: io::Error) -> anyhow::Error {
    #[cfg(unix)]
    let (uid, gid) = (
        rustix::process::geteuid().as_raw(),
        rustix::process::getegid().as_raw(),
    );
    #[cfg(unix)]
    let identity = format!("uid {uid}");
    #[cfg(not(unix))]
    let identity = "the current user";
    let detail = match error.kind() {
        #[cfg(unix)]
        io::ErrorKind::PermissionDenied => format!(
            ". For a 1.x Docker mount, run chown -R {uid}:{gid} on the mounted directory (see the README upgrade notes)"
        ),
        io::ErrorKind::ReadOnlyFilesystem => ". Mount the directory read-write".into(),
        _ => String::new(),
    };
    anyhow::Error::new(error).context(format!(
        "{kind} directory {} is not writable by {identity}{detail}",
        dir.display()
    ))
}
