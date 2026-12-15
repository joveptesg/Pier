//! Daily local backup of Pier's own state.
//!
//! Each copy is one archive, `{data_dir}/backups/system/pier-YYYYMMDD-HHMMSS.tar.gz`,
//! readable by the owner only. It holds everything a new server needs to take
//! over from this one:
//!
//! - `pier.db`: a consistent snapshot of the database;
//! - `.env`: the configuration, including `PIER_SECRET`, without which the
//!   secrets in `pier.db` cannot be decrypted;
//! - `tls/cert.pem`, `tls/key.pem`: the panel certificate that agents pin;
//! - `traefik/acme.json`: the Let's Encrypt certificates;
//! - `pier-backup.json`: a manifest with the archive format and Pier version.
//!
//! `traefik.yml` is rewritten on every start, and route files and compose stacks
//! are rewritten when services are deployed, so they are not included.
//!
//! The last [`KEEP`] archives are kept. Copies made by older versions
//! (`pier-YYYYMMDD.db` + `env-YYYYMMDD.bak`) are left alone until [`KEEP`]
//! archives exist, so an update never leaves a server with fewer copies.
//!
//! The task checks every hour whether the newest copy is a day old, instead of
//! sleeping 24 hours between copies: a sleep restarts with every restart of
//! Pier, so a server updated more often than once a day never got a backup.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Context;

use crate::config::PierConfig;
use crate::db;

/// How many archives are kept.
const KEEP: usize = 7;
/// A new copy is taken once the newest one is this old.
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the task checks whether a copy is due.
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
/// Delay before the first check, so a backup does not compete with startup.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(60);
/// Where `.env` is looked for; the first that exists is included.
const ENV_FILES: [&str; 2] = ["/opt/pier/.env", ".env"];
/// Version of the archive layout, written to the manifest.
pub const FORMAT: u32 = 1;
/// Name of the manifest inside the archive.
pub const MANIFEST: &str = "pier-backup.json";

/// What goes into a backup and where it comes from.
#[derive(Clone, Debug)]
pub struct Sources {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub tls_dir: PathBuf,
    /// Candidate `.env` locations; the first that exists is included.
    pub env_files: Vec<PathBuf>,
}

impl Sources {
    pub fn from_config(cfg: &PierConfig) -> Self {
        Self {
            data_dir: cfg.data_dir.clone(),
            db_path: cfg.db_path.clone(),
            tls_dir: cfg.tls_cert_dir.clone(),
            env_files: ENV_FILES.iter().map(PathBuf::from).collect(),
        }
    }

    /// Directory the archives are written to.
    pub fn backup_dir(&self) -> PathBuf {
        self.data_dir.join("backups").join("system")
    }
}

/// The backup loop, run under [`crate::supervise::spawn`].
pub async fn run(src: Sources) {
    tokio::time::sleep(FIRST_CHECK_AFTER).await;
    loop {
        let s = src.clone();
        match tokio::task::spawn_blocking(move || check_once(&s)).await {
            Ok(Ok(Some(archive))) => tracing::info!(
                "System backup completed: {}",
                archive.file_name().unwrap_or_default().to_string_lossy()
            ),
            Ok(Ok(None)) => {}
            Ok(Err(e)) => tracing::warn!("System backup failed: {e:#}"),
            Err(e) => tracing::warn!("System backup panicked: {e}"),
        }
        tokio::time::sleep(CHECK_EVERY).await;
    }
}

/// Take a copy if one is due. Returns the new archive, if one was made.
fn check_once(src: &Sources) -> anyhow::Result<Option<PathBuf>> {
    let dir = src.backup_dir();
    std::fs::create_dir_all(&dir)?;
    // Copies made by older versions were readable by every local user.
    restrict_permissions(&dir, &src.data_dir);
    if !backup_due(&dir, SystemTime::now()) {
        return Ok(None);
    }
    let archive = create(src)?;
    prune(&dir, KEEP);
    Ok(Some(archive))
}

/// Write a new archive now and return its path.
///
/// The archive is built under a temporary name and renamed when complete, so a
/// failed or interrupted backup never shows up as a copy.
pub fn create(src: &Sources) -> anyhow::Result<PathBuf> {
    let dir = src.backup_dir();
    std::fs::create_dir_all(&dir)?;
    let name = format!(
        "pier-{}.tar.gz",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    );
    let final_path = dir.join(&name);
    let tmp_archive = dir.join(format!(".{name}.tmp"));
    let tmp_db = dir.join(format!(".{name}.db.tmp"));

    let result = write_archive(src, &tmp_archive, &tmp_db);
    let _ = std::fs::remove_file(&tmp_db);
    match result {
        Ok(()) => {
            std::fs::rename(&tmp_archive, &final_path)
                .with_context(|| format!("rename to {}", final_path.display()))?;
            Ok(final_path)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_archive);
            Err(e)
        }
    }
}

fn write_archive(src: &Sources, tmp_archive: &Path, tmp_db: &Path) -> anyhow::Result<()> {
    // A live database needs a real snapshot, not a file copy: see db::snapshot_to.
    db::snapshot_to(&src.db_path, tmp_db).context("snapshot pier.db")?;

    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    entries.push(("pier.db".into(), std::fs::read(tmp_db)?));
    if let Some(env) = src.env_files.iter().find(|p| p.is_file()) {
        entries.push((".env".into(), std::fs::read(env).context("read .env")?));
    }
    for f in ["cert.pem", "key.pem"] {
        let p = src.tls_dir.join(f);
        if p.is_file() {
            entries.push((format!("tls/{f}"), std::fs::read(&p)?));
        }
    }
    if let Some(acme) = read_acme(&src.data_dir.join("traefik").join("acme.json")) {
        entries.push(("traefik/acme.json".into(), acme));
    }

    let manifest = serde_json::json!({
        "format": FORMAT,
        "pier_version": env!("CARGO_PKG_VERSION"),
        "created_at": chrono::Utc::now().to_rfc3339(),
        "files": entries.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
    });

    let file = create_owner_only(tmp_archive)?;
    let gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut tar = tar::Builder::new(gz);
    append(&mut tar, MANIFEST, &serde_json::to_vec_pretty(&manifest)?)?;
    for (name, data) in &entries {
        append(&mut tar, name, data)?;
    }
    let gz = tar.into_inner()?;
    let mut file = gz.finish()?;
    file.flush()?;
    file.sync_all()?;
    Ok(())
}

/// Read `acme.json`, or `None` if it is missing. Traefik rewrites it in place,
/// so a read that does not parse is retried once, then left out with a warning
/// rather than failing the whole backup.
fn read_acme(path: &Path) -> Option<Vec<u8>> {
    if !path.is_file() {
        return None;
    }
    for attempt in 0..2 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        if let Ok(data) = std::fs::read(path) {
            if serde_json::from_slice::<serde_json::Value>(&data).is_ok() {
                return Some(data);
            }
        }
    }
    tracing::warn!(
        "System backup: {} is not valid JSON, left out",
        path.display()
    );
    None
}

fn append<W: Write>(tar: &mut tar::Builder<W>, name: &str, data: &[u8]) -> anyhow::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o600);
    header.set_mtime(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    );
    header.set_cksum();
    tar.append_data(&mut header, name, data)
        .with_context(|| format!("add {name} to archive"))?;
    Ok(())
}

#[cfg(unix)]
fn create_owner_only(p: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(p)
}

#[cfg(not(unix))]
fn create_owner_only(p: &Path) -> std::io::Result<File> {
    File::create(p)
}

/// Files in `dir` named `pier-*<suffix>`, oldest first (the date in the name sorts).
fn copies(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    let name = p.file_name().unwrap_or_default().to_string_lossy();
                    name.starts_with("pier-") && name.ends_with(suffix)
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

/// Archives in `dir`, oldest first.
pub fn archives(dir: &Path) -> Vec<PathBuf> {
    copies(dir, ".tar.gz")
}

/// Database copies made by older versions, oldest first.
fn legacy_copies(dir: &Path) -> Vec<PathBuf> {
    copies(dir, ".db")
}

/// The `.env` copy that goes with a legacy `pier-YYYYMMDD.db`.
fn legacy_env_for(db_copy: &Path) -> PathBuf {
    let name = db_copy
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .replace("pier-", "env-")
        .replace(".db", ".bak");
    db_copy.with_file_name(name)
}

/// A copy is due when there is none, or the newest is at least [`MAX_AGE`] old.
/// Copies made by older versions count, so an update does not trigger an
/// extra backup when one was taken today.
fn backup_due(dir: &Path, now: SystemTime) -> bool {
    let newest = archives(dir)
        .into_iter()
        .chain(legacy_copies(dir))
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

/// Keep the newest `keep` archives. Copies made by older versions go once
/// `keep` archives exist to take their place.
fn prune(dir: &Path, keep: usize) {
    let archives = archives(dir);
    if archives.len() > keep {
        for old in &archives[..archives.len() - keep] {
            let _ = std::fs::remove_file(old);
        }
    }
    if archives.len() >= keep {
        for old in legacy_copies(dir) {
            let _ = std::fs::remove_file(legacy_env_for(&old));
            let _ = std::fs::remove_file(&old);
        }
    }
}

/// Make every copy, and the one-time pre-encryption snapshot, readable by the
/// owner only. They hold the same data as `pier.db`, which is 0600.
fn restrict_permissions(dir: &Path, data_dir: &Path) {
    for p in archives(dir).iter().chain(legacy_copies(dir).iter()) {
        set_owner_only(p);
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
    use std::io::Read;

    fn touch(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, b"x").unwrap();
        p
    }

    #[cfg(unix)]
    fn age(p: &Path, by: Duration) {
        File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(SystemTime::now() - by)
            .unwrap();
    }

    /// A data dir with a small database, `.env`, TLS pair and `acme.json`.
    fn sources(data: &Path) -> Sources {
        let db_path = data.join("pier.db");
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (42);")
            .unwrap();
        std::fs::write(data.join(".env"), b"PIER_SECRET=abc\n").unwrap();
        let tls = data.join("tls");
        std::fs::create_dir_all(&tls).unwrap();
        std::fs::write(tls.join("cert.pem"), b"CERT").unwrap();
        std::fs::write(tls.join("key.pem"), b"KEY").unwrap();
        std::fs::create_dir_all(data.join("traefik")).unwrap();
        std::fs::write(data.join("traefik/acme.json"), br#"{"le":{}}"#).unwrap();
        Sources {
            data_dir: data.to_path_buf(),
            db_path,
            tls_dir: tls,
            env_files: vec![data.join("missing.env"), data.join(".env")],
        }
    }

    /// The archive's entries as name -> bytes.
    fn unpack(p: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        let gz = flate2::read::GzDecoder::new(File::open(p).unwrap());
        let mut ar = tar::Archive::new(gz);
        let mut out = std::collections::BTreeMap::new();
        for e in ar.entries().unwrap() {
            let mut e = e.unwrap();
            let name = e.path().unwrap().to_string_lossy().into_owned();
            let mut buf = Vec::new();
            e.read_to_end(&mut buf).unwrap();
            out.insert(name, buf);
        }
        out
    }

    #[test]
    fn due_when_there_is_no_copy() {
        let dir = tempfile::tempdir().unwrap();
        assert!(backup_due(dir.path(), SystemTime::now()));
    }

    #[test]
    fn not_due_right_after_an_archive() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "pier-20261215-120000.tar.gz");
        assert!(!backup_due(dir.path(), SystemTime::now()));
    }

    #[test]
    fn a_fresh_legacy_copy_also_counts() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "pier-20261215.db");
        assert!(!backup_due(dir.path(), SystemTime::now()));
    }

    #[test]
    fn due_once_the_newest_copy_is_a_day_old() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "pier-20261215-120000.tar.gz");
        let later = SystemTime::now() + MAX_AGE + Duration::from_secs(1);
        assert!(backup_due(dir.path(), later));
    }

    #[test]
    fn env_copies_do_not_count_as_copies() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "env-20261215.bak");
        assert!(backup_due(dir.path(), SystemTime::now()));
    }

    #[test]
    fn archive_holds_everything_needed_to_restore() {
        let data = tempfile::tempdir().unwrap();
        let src = sources(data.path());
        let archive = create(&src).unwrap();

        let files = unpack(&archive);
        let names: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                ".env",
                MANIFEST,
                "pier.db",
                "tls/cert.pem",
                "tls/key.pem",
                "traefik/acme.json"
            ]
        );
        assert_eq!(files[".env"], b"PIER_SECRET=abc\n");
        assert_eq!(files["tls/key.pem"], b"KEY");

        let manifest: serde_json::Value = serde_json::from_slice(&files[MANIFEST]).unwrap();
        assert_eq!(manifest["format"], FORMAT);
        assert_eq!(manifest["pier_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest["files"].as_array().unwrap().len(), 5);

        let restored = data.path().join("restored.db");
        std::fs::write(&restored, &files["pier.db"]).unwrap();
        let x: i64 = rusqlite::Connection::open(&restored)
            .unwrap()
            .query_row("SELECT x FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(x, 42);

        // Nothing temporary is left behind.
        let left: Vec<String> = std::fs::read_dir(src.backup_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 1, "{left:?}");
    }

    #[test]
    fn missing_optional_files_are_left_out() {
        let data = tempfile::tempdir().unwrap();
        let mut src = sources(data.path());
        std::fs::remove_dir_all(data.path().join("tls")).unwrap();
        std::fs::remove_file(data.path().join("traefik/acme.json")).unwrap();
        src.env_files = vec![data.path().join("missing.env")];
        let files = unpack(&create(&src).unwrap());
        let names: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(names, [MANIFEST, "pier.db"]);
    }

    #[test]
    fn unreadable_acme_is_left_out_without_failing() {
        let data = tempfile::tempdir().unwrap();
        let src = sources(data.path());
        std::fs::write(data.path().join("traefik/acme.json"), b"{half").unwrap();
        let files = unpack(&create(&src).unwrap());
        assert!(!files.contains_key("traefik/acme.json"));
        assert!(files.contains_key("pier.db"));
    }

    #[test]
    fn a_failed_backup_leaves_nothing_behind() {
        let data = tempfile::tempdir().unwrap();
        let mut src = sources(data.path());
        src.db_path = data.path().join("no-such-dir").join("pier.db");
        assert!(create(&src).is_err());
        let left = std::fs::read_dir(src.backup_dir()).unwrap().count();
        assert_eq!(left, 0);
    }

    #[test]
    fn prune_keeps_the_newest_archives() {
        let dir = tempfile::tempdir().unwrap();
        for day in 1..=9 {
            touch(dir.path(), &format!("pier-202612{day:02}-000000.tar.gz"));
        }
        prune(dir.path(), 7);
        let left = archives(dir.path());
        assert_eq!(left.len(), 7);
        assert!(left[0].ends_with("pier-20261203-000000.tar.gz"));
    }

    #[test]
    fn legacy_copies_stay_until_enough_archives_exist() {
        let dir = tempfile::tempdir().unwrap();
        for day in 1..=7 {
            touch(dir.path(), &format!("pier-202611{day:02}.db"));
            touch(dir.path(), &format!("env-202611{day:02}.bak"));
        }
        for day in 1..=6 {
            touch(dir.path(), &format!("pier-202612{day:02}-000000.tar.gz"));
        }
        prune(dir.path(), 7);
        assert_eq!(legacy_copies(dir.path()).len(), 7);

        touch(dir.path(), "pier-20261207-000000.tar.gz");
        prune(dir.path(), 7);
        assert!(legacy_copies(dir.path()).is_empty());
        let left = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(left, 7, "only the archives remain");
    }

    #[cfg(unix)]
    #[test]
    fn copies_end_up_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let data = tempfile::tempdir().unwrap();
        let src = sources(data.path());
        let dir = src.backup_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let old = touch(&dir, "pier-20261201.db");
        let pre = touch(data.path(), "pier.db.pre-encryption");
        for p in [&old, &pre] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        // The old copy is two days old, so a new one is due.
        age(&old, 2 * MAX_AGE);

        let archive = check_once(&src).unwrap().expect("a copy is due");

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&old), 0o600);
        assert_eq!(mode(&pre), 0o600);
        assert_eq!(mode(&archive), 0o600);
        // A second check right away does not take another copy.
        assert!(check_once(&src).unwrap().is_none());
    }
}
