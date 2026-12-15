//! Paths and names that come from users must stay where they belong.
//!
//! A service name becomes a directory under `stacks/`; a compose path and a
//! root path point into a fresh clone of the service's repository. Each must
//! resolve inside its base directory, also when the repository contains a
//! symlink that points elsewhere.

use std::path::{Component, Path, PathBuf};

/// Whether `name` is safe to use as a service name: it becomes one directory
/// name (`pier-<name>`), so it must not contain path separators, NUL or other
/// control characters, or start with a dot. Everything else that works today
/// (spaces, capitals, non-Latin letters) stays allowed.
pub fn is_safe_service_name(name: &str) -> bool {
    !name.starts_with('.')
        && !name
            .chars()
            .any(|c| c == '/' || c == '\\' || c.is_control())
}

/// Join `rel`, a path taken from user input, onto `from`, a directory inside
/// the repository clone `repo`.
///
/// `..` is allowed while it stays inside `repo` (a monorepo service may point
/// at a compose file next to its own directory). Refused: anything that
/// leaves `repo`, NUL, and, when the target exists, a symlink that resolves
/// outside `repo`. A leading `/` is dropped, as the callers always did, so
/// `/deploy/compose.yml` still means `<from>/deploy/compose.yml`.
pub fn join_inside(repo: &Path, from: &Path, rel: &str) -> anyhow::Result<PathBuf> {
    let rel = rel.trim().trim_start_matches('/');
    if rel.contains('\0') {
        anyhow::bail!("path contains a NUL byte");
    }
    let outside = || anyhow::anyhow!("'{rel}' leads outside the repository");
    let mut joined = from.to_path_buf();
    for part in Path::new(rel).components() {
        match part {
            Component::Normal(p) => joined.push(p),
            Component::CurDir => {}
            Component::ParentDir => {
                if joined == repo || !joined.starts_with(repo) {
                    return Err(outside());
                }
                joined.pop();
            }
            Component::RootDir | Component::Prefix(_) => return Err(outside()),
        }
    }
    if !joined.starts_with(repo) {
        return Err(outside());
    }
    ensure_resolves_inside(repo, &joined)?;
    Ok(joined)
}

/// Refuse `path` when it exists and, with symlinks resolved, lies outside
/// `base`. A path that does not exist yet passes: there is nothing to read
/// through it.
pub fn ensure_resolves_inside(base: &Path, path: &Path) -> anyhow::Result<()> {
    let Ok(real) = path.canonicalize() else {
        return Ok(());
    };
    let real_base = base
        .canonicalize()
        .map_err(|e| anyhow::anyhow!("resolve {}: {e}", base.display()))?;
    if !real.starts_with(&real_base) {
        anyhow::bail!(
            "'{}' points outside the repository (symlink)",
            path.strip_prefix(base).unwrap_or(path).display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("pier-safe-path-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn names_that_work_today_stay_allowed() {
        for ok in [
            "api",
            "My App",
            "my-app_2",
            "сервис",
            "app.v2",
            "a..b",
            "UPPER",
        ] {
            assert!(is_safe_service_name(ok), "{ok}");
        }
    }

    #[test]
    fn names_that_leave_the_stacks_directory_are_refused() {
        for bad in [
            "../x", "a/b", "..\\x", ".hidden", "..", "a\0b", "a\nb", "/etc",
        ] {
            assert!(!is_safe_service_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn relative_paths_join_and_escapes_are_refused() {
        let repo = temp_dir();
        let web = repo.join("services/web");
        let j = |from: &Path, rel: &str| join_inside(&repo, from, rel);
        assert_eq!(
            j(&repo, "deploy/compose.yml").unwrap(),
            repo.join("deploy/compose.yml")
        );
        assert_eq!(
            j(&repo, "/docker-compose.yml").unwrap(),
            repo.join("docker-compose.yml")
        );
        assert_eq!(j(&repo, "./services/web").unwrap(), web);
        assert_eq!(
            j(&repo, "папка/файл.yml").unwrap(),
            repo.join("папка/файл.yml")
        );
        assert_eq!(
            j(&web, "deploy/compose.yml").unwrap(),
            web.join("deploy/compose.yml")
        );
        // `..` that stays inside the repository keeps working.
        assert_eq!(
            j(&web, "../../docker-compose.yml").unwrap(),
            repo.join("docker-compose.yml")
        );
        assert_eq!(
            j(&web, "../api/compose.yml").unwrap(),
            repo.join("services/api/compose.yml")
        );
        assert_eq!(j(&repo, "a/../b.yml").unwrap(), repo.join("b.yml"));
        for (from, bad) in [
            (&repo, "../secret"),
            (&repo, "a/../../secret"),
            (&repo, ".."),
            (&repo, "a\0b"),
            (&web, "../../../x"),
            (&web, "../../.."),
        ] {
            assert!(j(from, bad).is_err(), "{bad:?}");
        }
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_out_of_the_repository_are_refused() {
        let base = temp_dir();
        let outside = temp_dir();
        std::fs::write(outside.join("secret"), "s").unwrap();
        std::fs::write(base.join("real.yml"), "x").unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), base.join("docker-compose.yml"))
            .unwrap();
        std::os::unix::fs::symlink(&outside, base.join("linked-dir")).unwrap();
        std::os::unix::fs::symlink(base.join("real.yml"), base.join("inside-link.yml")).unwrap();

        let j = |rel: &str| join_inside(&base, &base, rel);
        assert!(j("docker-compose.yml").is_err());
        assert!(j("linked-dir/secret").is_err());
        assert!(j("linked-dir").is_err());
        // A link that stays inside the repository is fine.
        assert!(j("inside-link.yml").is_ok());
        // A file that does not exist (yet) passes: nothing can be read through it.
        assert!(j("missing.yml").is_ok());

        std::fs::remove_dir_all(&base).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }
}
