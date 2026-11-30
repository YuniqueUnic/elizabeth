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

    for (kind, dir) in data_dir
        .into_iter()
        .map(|dir| ("data", dir))
        .chain([("storage", storage_root)])
    {
        let probe = dir.join(&probe_name);
        let check = || {
            if kind == "storage" {
                // Uploads normally create their storage directory on first use.
                fs::create_dir_all(dir)?;
            }
            drop(fs::File::create_new(&probe)?);
            fs::remove_file(&probe)
        };
        check().map_err(|error| {
                #[cfg(unix)]
                let identity = format!("uid {}", rustix::process::geteuid().as_raw());
                #[cfg(not(unix))]
                let identity = "the current user";
                let detail = match error.kind() {
                    #[cfg(unix)]
                    io::ErrorKind::PermissionDenied => format!(
                        ". For a 1.x Docker mount, run chown -R {}:{} on the mounted directory (see the README upgrade notes)",
                        rustix::process::geteuid().as_raw(),
                        rustix::process::getegid().as_raw()
                    ),
                    io::ErrorKind::ReadOnlyFilesystem => ". Mount the directory read-write".into(),
                    _ => String::new(),
                };
                anyhow::Error::new(error).context(format!(
                    "{kind} directory {} is not writable by {identity}{detail}", dir.display()
                ))
            })?;
    }
    Ok(())
}
