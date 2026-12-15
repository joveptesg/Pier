//! Daily local backup of Pier's own state: `pier.db` and `.env`.
//!
//! Copies go to `{data_dir}/backups/system/` as `pier-YYYYMMDD.db` and
//! `env-YYYYMMDD.bak`, and the last [`KEEP`] are kept.
//!
//! The task checks every hour whether the newest copy is a day old, instead of
//! sleeping 24 hours between copies: a sleep restarts with every restart of
//! Pier, so a server updated more often than once a day never got a backup.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::db;

/// How many daily copies are kept.
const KEEP: usize = 7;
/// A new copy is taken once the newest one is this old.
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the task checks whether a copy is due.
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
/// Delay before the first check, so a backup does not compete with startup.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(60);
/// Where `.env` is looked for; the first that exists is copied.
const ENV_FILES: [&str; 2] = ["/opt/pier/.env", ".env"];

/// The backup loop, run under [`crate::supervise::spawn`].
pub async fn run(data_dir: PathBuf, db_path: PathBuf) {
    tokio::time::sleep(FIRST_CHECK_AFTER).await;
    loop {
        let dir = data_dir.join("backups").join("system");
        let (dir_cl, db_cl, data_cl) = (dir.clone(), db_path.clone(), data_dir.clone());
        match tokio::task::spawn_blocking(move || check_once(&dir_cl, &db_cl, &data_cl, &ENV_FILES))
            .await
        {
            Ok(Ok(true)) => tracing::info!("System backup completed: pier.db + .env"),
            Ok(Ok(false)) => {}
            Ok(Err(e)) => tracing::warn!("System backup failed: {e}"),
            Err(e) => tracing::warn!("System backup panicked: {e}"),
        }
        tokio::time::sleep(CHECK_EVERY).await;
    }
}

/// Take a copy if one is due. Returns whether a copy was taken.
fn check_once(
    dir: &Path,
    db_path: &Path,
    data_dir: &Path,
    env_files: &[&str],
) -> anyhow::Result<bool> {
    std::fs::create_dir_all(dir)?;
    // Copies made by older versions were readable by every local user.
    restrict_permissions(dir, data_dir);
    if !backup_due(dir, SystemTime::now()) {
        return Ok(false);
    }

    let ts = chrono::Local::now().format("%Y%m%d").to_string();
    // A live database needs a real snapshot, not a file copy: see db::snapshot_to.
    let db_backup = dir.join(format!("pier-{ts}.db"));
    db::snapshot_to(db_path, &db_backup)?;
    set_owner_only(&db_backup);

    for env_path in env_files {
        let p = Path::new(env_path);
        if p.exists() {
            let env_backup = dir.join(format!("env-{ts}.bak"));
            std::fs::copy(p, &env_backup)?;
            set_owner_only(&env_backup);
            break;
        }
    }

    prune(dir, KEEP);
    Ok(true)
}

/// `pier-*.db` copies in `dir`, oldest first (the date in the name sorts).
fn db_copies(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    let name = p.file_name().unwrap_or_default().to_string_lossy();
                    name.starts_with("pier-") && name.ends_with(".db")
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

/// A copy is due when there is none, or the newest is at least [`MAX_AGE`] old.
fn backup_due(dir: &Path, now: SystemTime) -> bool {
    let newest = db_copies(dir)
        .iter()
        .filter_map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
        .max();
    match newest {
        None => true,
        // A clock moved backwards gives an error here: treat as not due.
        Some(t) => now
            .duration_since(t)
            .map(|age| age >= MAX_AGE)
            .unwrap_or(false),
    }
}

/// Keep the newest `keep` database copies and their `.env` copies.
fn prune(dir: &Path, keep: usize) {
    let files = db_copies(dir);
    if files.len() <= keep {
        return;
    }
    for old in &files[..files.len() - keep] {
        let _ = std::fs::remove_file(old);
        let env_name = old
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .replace("pier-", "env-")
            .replace(".db", ".bak");
        let _ = std::fs::remove_file(dir.join(env_name));
    }
}

/// Make the existing copies, and the one-time pre-encryption snapshot, readable
/// by the owner only. Both hold the same data as `pier.db`, which is 0600.
fn restrict_permissions(dir: &Path, data_dir: &Path) {
    for p in db_copies(dir) {
        set_owner_only(&p);
    }
    let pre = data_dir.join("pier.db.pre-encryption");
    if pre.exists() {
        set_owner_only(&pre);
    }
}

#[cfg(unix)]
fn set_owner_only(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(e) = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)) {
        tracing::warn!("Could not restrict permissions of {}: {e}", p.display());
    }
}

#[cfg(not(unix))]
fn set_owner_only(_p: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, b"x").unwrap();
        p
    }

    #[test]
    fn due_when_there_is_no_copy() {
        let dir = tempfile::tempdir().unwrap();
        assert!(backup_due(dir.path(), SystemTime::now()));
    }

    #[test]
    fn not_due_right_after_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "pier-20261215.db");
        assert!(!backup_due(dir.path(), SystemTime::now()));
    }

    #[test]
    fn due_once_the_newest_copy_is_a_day_old() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "pier-20261215.db");
        let later = SystemTime::now() + MAX_AGE + Duration::from_secs(1);
        assert!(backup_due(dir.path(), later));
    }

    #[test]
    fn env_copies_do_not_count_as_database_copies() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "env-20261215.bak");
        assert!(backup_due(dir.path(), SystemTime::now()));
    }

    #[test]
    fn prune_keeps_the_newest_copies_and_their_env() {
        let dir = tempfile::tempdir().unwrap();
        for day in 1..=9 {
            touch(dir.path(), &format!("pier-202612{day:02}.db"));
            touch(dir.path(), &format!("env-202612{day:02}.bak"));
        }
        prune(dir.path(), 7);
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left.len(), 14);
        assert!(!left.contains(&"pier-20261201.db".to_string()));
        assert!(!left.contains(&"env-20261202.bak".to_string()));
        assert!(left.contains(&"pier-20261203.db".to_string()));
        assert!(left.contains(&"env-20261209.bak".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn copies_end_up_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("backups").join("system");
        std::fs::create_dir_all(&dir).unwrap();
        let old = touch(&dir, "pier-20261201.db");
        let pre = touch(data.path(), "pier.db.pre-encryption");
        for p in [&old, &pre] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        // The old copy is two days old, so a new one is due.
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(SystemTime::now() - 2 * MAX_AGE)
            .unwrap();
        let db_path = data.path().join("pier.db");
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1);")
            .unwrap();

        let env = touch(data.path(), ".env");
        let env_files = [env.to_str().unwrap()];

        assert!(check_once(&dir, &db_path, data.path(), &env_files).unwrap());

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&old), 0o600);
        assert_eq!(mode(&pre), 0o600);
        let new = db_copies(&dir).pop().unwrap();
        assert_eq!(mode(&new), 0o600);
        let n: i64 = rusqlite::Connection::open(&new)
            .unwrap()
            .query_row("SELECT x FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        let env_copy = dir.join(
            new.file_name()
                .unwrap()
                .to_string_lossy()
                .replace("pier-", "env-")
                .replace(".db", ".bak"),
        );
        assert_eq!(mode(&env_copy), 0o600);
        // A second check right away does not take another copy.
        assert!(!check_once(&dir, &db_path, data.path(), &env_files).unwrap());
    }
}
