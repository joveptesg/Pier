//! Available updates of Pier, Traefik, Docker and the OS on the panel server.
//!
//! A background task collects a [`Snapshot`] every six hours without root and
//! keeps it in memory. Installing goes through [`actions`].

pub mod actions;
pub mod apt;

use std::sync::RwLock;
use std::time::Duration;

use actions::Action;
use apt::OsPackage;

use crate::state::SharedState;

const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 3600);

/// Package lists older than this are refreshed before the background check.
/// Not every server has a daily apt timer.
const LISTS_MAX_AGE_HOURS: u64 = 24;

static SNAPSHOT: RwLock<Option<Snapshot>> = RwLock::new(None);

/// Current and latest version of one component.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Row {
    pub current: Option<String>,
    pub latest: Option<String>,
    pub available: bool,
    /// Why the latest version is unknown.
    pub error: Option<String>,
    /// `held` or `not_managed`: why there is nothing to press.
    pub note: Option<&'static str>,
}

/// Result of one check.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Snapshot {
    pub checked_at: Option<String>,
    pub pier: Row,
    pub traefik: Row,
    pub docker: Row,
    pub os_supported: bool,
    pub os: Vec<OsPackage>,
    pub os_error: Option<String>,
    pub reboot_required: bool,
    pub reboot_packages: Vec<String>,
    pub apt_age_hours: Option<u64>,
    pub docker_outdated: bool,
}

/// The header badge: number of components to update, zero hides it.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize)]
pub struct Badge {
    pub count: u32,
    pub urgent: bool,
}

/// Count components, not packages. Ordinary OS updates appear almost daily and
/// would keep the badge lit, so the OS counts only for security updates or a
/// pending reboot.
pub fn badge(s: &Snapshot) -> Badge {
    let security = s.os.iter().any(|p| p.security);
    let rows = [
        s.pier.available,
        s.traefik.available,
        s.docker.available,
        security || s.reboot_required,
    ];
    Badge {
        count: rows.into_iter().filter(|r| *r).count() as u32,
        urgent: security || (s.docker.available && s.docker_outdated),
    }
}

/// The last check's result; empty until the first one finishes.
pub fn snapshot() -> Snapshot {
    SNAPSHOT
        .read()
        .ok()
        .and_then(|s| s.clone())
        .unwrap_or_default()
}

/// The `update.auto_check` setting, on by default.
pub fn auto_check(state: &SharedState) -> bool {
    let Ok(db) = state.db.lock() else {
        return true;
    };
    db.query_row(
        "SELECT value FROM settings WHERE key = 'update.auto_check'",
        [],
        |row| row.get::<_, String>(0),
    )
    .map_or(true, |v| v == "true")
}

/// Check in the background at startup and every six hours while the operator
/// has not turned it off.
pub fn spawn_checker(state: SharedState) {
    crate::supervise::spawn("updates_check", move || {
        let state = state.clone();
        async move {
            loop {
                if auto_check(&state) {
                    if apt_age_hours().is_some_and(|h| h >= LISTS_MAX_AGE_HOURS) {
                        refresh_lists().await;
                    }
                    refresh(&state).await;
                }
                tokio::time::sleep(CHECK_INTERVAL).await;
            }
        }
    });
}

/// Ask root for fresh package lists and wait for them. Without the units, or
/// when the operator turned panel updates off, the present lists are used.
pub async fn refresh_lists() {
    if crate::api::system::self_update_disabled() || !actions::available().await {
        return;
    }
    match actions::request(Action::AptRefresh).await {
        // Less than the 100 s after which common reverse proxies give up.
        Ok(before) => actions::wait(Action::AptRefresh, &before, Duration::from_secs(90)).await,
        Err(e) => tracing::warn!("package list refresh not requested: {e}"),
    }
}

/// Collect all versions and store them. Sources fail independently.
pub async fn refresh(state: &SharedState) {
    let (pier, traefik, docker, os) = tokio::join!(
        latest_release("joveptesg/pier"),
        latest_release("traefik/traefik"),
        collect_docker(state),
        collect_os(),
    );
    let traefik_current = crate::api::proxy::read_traefik_version(state)
        .unwrap_or_else(|_| crate::proxy::DEFAULT_TRAEFIK_VERSION.into());
    let (os, os_error) = match os {
        Ok(os) => (os, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let mut reboot_packages: Vec<String> = std::fs::read_to_string("/var/run/reboot-required.pkgs")
        .unwrap_or_default()
        .lines()
        .map(Into::into)
        .collect();
    reboot_packages.sort();
    reboot_packages.dedup();

    let snapshot = Snapshot {
        checked_at: Some(chrono::Utc::now().to_rfc3339()),
        pier: release_row(env!("CARGO_PKG_VERSION"), pier),
        traefik: release_row(&traefik_current, traefik),
        docker,
        os_supported: apt_supported(),
        os,
        os_error,
        reboot_required: std::path::Path::new("/var/run/reboot-required").exists(),
        reboot_packages,
        apt_age_hours: apt_age_hours(),
        docker_outdated: crate::docker::version_check::outdated().is_some(),
    };
    if let Ok(mut slot) = SNAPSHOT.write() {
        *slot = Some(snapshot);
    }
}

/// Tag of the latest stable GitHub release of `repo`.
pub async fn latest_release(repo: &str) -> Result<String, String> {
    let fetch = async {
        let release: serde_json::Value = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent("pier")
            .build()?
            .get(format!(
                "https://api.github.com/repos/{repo}/releases/latest"
            ))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok::<_, reqwest::Error>(release)
    };
    let release = fetch.await.map_err(|e| e.to_string())?;
    release["tag_name"]
        .as_str()
        .map(Into::into)
        .ok_or_else(|| "no tag_name in GitHub response".into())
}

async fn collect_docker(state: &SharedState) -> Row {
    let running = crate::docker::version_check::check(&state.docker).await;
    if !apt_supported() {
        return docker_row("", "", running);
    }
    let policy = match run("apt-cache", &["policy", "docker-ce"]).await {
        Ok(policy) => policy,
        Err(e) => {
            return Row {
                current: running,
                error: Some(e),
                ..Row::default()
            }
        }
    };
    let holds = run("apt-mark", &["showhold"]).await.unwrap_or_default();
    docker_row(&policy, &holds, running)
}

async fn collect_os() -> Result<Vec<OsPackage>, String> {
    if !apt_supported() {
        return Ok(Vec::new());
    }
    let sim = run("apt-get", &["-s", "--with-new-pkgs", "upgrade"]).await?;
    let mut pkgs = apt::parse_upgrades(&sim);
    if !pkgs.is_empty() {
        let mut args = vec!["policy"];
        args.extend(pkgs.iter().map(|p| p.name.as_str()));
        let policy = run("apt-cache", &args).await?;
        apt::mark_security(&mut pkgs, &policy);
    }
    Ok(pkgs)
}

fn apt_supported() -> bool {
    std::path::Path::new("/usr/bin/apt-get").exists()
}

/// Hours since the last `apt-get update`. The lists themselves carry the
/// mirror's timestamps, but every refresh touches `partial`.
fn apt_age_hours() -> Option<u64> {
    std::fs::metadata("/var/lib/apt/lists/partial")
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map(|age| age.as_secs() / 3600)
}

/// Output of a read-only package manager command.
async fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let child = tokio::process::Command::new(cmd)
        .args(args)
        .env("LC_ALL", "C")
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(60), child)
        .await
        .map_err(|_| format!("{cmd}: timed out"))?
        .map_err(|e| format!("{cmd}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{cmd}: {}", stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Docker's row from `apt-cache policy docker-ce` and `apt-mark showhold`.
/// `running` is the daemon's version, shown when apt does not manage Docker.
fn docker_row(policy: &str, holds: &str, running: Option<String>) -> Row {
    let Some(c) = apt::parse_policy(policy, "docker-ce") else {
        return Row {
            current: running,
            note: Some("not_managed"),
            ..Row::default()
        };
    };
    let held = holds.lines().any(|p| p.trim() == "docker-ce");
    Row {
        current: Some(apt::upstream_version(&c.installed).into()),
        latest: Some(apt::upstream_version(&c.candidate).into()),
        available: !held && c.installed != c.candidate,
        error: None,
        note: held.then_some("held"),
    }
}

/// Row for a component released on GitHub.
fn release_row(current: &str, latest: Result<String, String>) -> Row {
    let plain = |v: &str| v.trim_start_matches('v').to_string();
    let (latest, error) = match latest {
        Ok(v) => (Some(plain(&v)), None),
        Err(e) => (None, Some(e)),
    };
    Row {
        current: Some(plain(current)),
        available: latest
            .as_deref()
            .is_some_and(|l| crate::api::proxy::version_is_newer(l, current)),
        latest,
        error,
        note: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POLICY: &str = include_str!("../../../../scripts/tests/fixtures/policy-security.txt");

    fn os(security: bool) -> OsPackage {
        OsPackage {
            name: "curl".into(),
            current: Some("1".into()),
            new: "2".into(),
            security,
            kernel: false,
        }
    }

    fn outdated() -> Row {
        Row {
            available: true,
            ..Row::default()
        }
    }

    #[test]
    fn badge_is_empty_when_there_is_nothing_to_do() {
        assert_eq!(badge(&Snapshot::default()).count, 0);
    }

    #[test]
    fn ordinary_os_packages_do_not_light_the_badge() {
        let s = Snapshot {
            os: vec![os(false); 12],
            ..Snapshot::default()
        };
        assert_eq!(badge(&s).count, 0);
    }

    #[test]
    fn security_packages_count_once_and_are_urgent() {
        let s = Snapshot {
            os: vec![os(true), os(true), os(false)],
            reboot_required: true,
            ..Snapshot::default()
        };
        assert_eq!(
            badge(&s),
            Badge {
                count: 1,
                urgent: true
            }
        );
    }

    #[test]
    fn pending_reboot_counts_but_is_not_urgent() {
        let s = Snapshot {
            reboot_required: true,
            ..Snapshot::default()
        };
        assert_eq!(
            badge(&s),
            Badge {
                count: 1,
                urgent: false
            }
        );
    }

    #[test]
    fn each_component_counts_once() {
        let s = Snapshot {
            pier: outdated(),
            traefik: outdated(),
            docker: outdated(),
            ..Snapshot::default()
        };
        assert_eq!(
            badge(&s),
            Badge {
                count: 3,
                urgent: false
            }
        );
    }

    #[test]
    fn docker_too_old_for_pier_is_urgent() {
        let s = Snapshot {
            docker: outdated(),
            docker_outdated: true,
            ..Snapshot::default()
        };
        assert_eq!(
            badge(&s),
            Badge {
                count: 1,
                urgent: true
            }
        );
    }

    #[test]
    fn docker_row_reports_the_apt_candidate() {
        let r = docker_row(POLICY, "", Some("29.10.0".into()));
        assert_eq!(r.current.as_deref(), Some("29.10.0"));
        assert_eq!(r.latest.as_deref(), Some("29.10.2"));
        assert!(r.available);
        assert_eq!(r.note, None);
    }

    #[test]
    fn held_docker_is_not_offered() {
        let r = docker_row(POLICY, "git\ndocker-ce\n", None);
        assert!(!r.available);
        assert_eq!(r.note, Some("held"));
    }

    #[test]
    fn docker_from_another_source_is_not_managed() {
        let r = docker_row("", "", Some("28.2.2".into()));
        assert_eq!(r.current.as_deref(), Some("28.2.2"));
        assert!(!r.available);
        assert_eq!(r.note, Some("not_managed"));
    }

    #[test]
    fn release_row_compares_versions() {
        let r = release_row("1.8.2", Ok("v1.9.0".into()));
        assert!(r.available);
        assert_eq!(r.latest.as_deref(), Some("1.9.0"));
        assert!(!release_row("1.9.0", Ok("v1.9.0".into())).available);
        // A build newer than the last release is not "outdated".
        assert!(!release_row("1.10.0", Ok("v1.9.0".into())).available);
    }

    #[test]
    fn release_row_without_network_keeps_the_current_version() {
        let r = release_row("1.8.2", Err("timeout".into()));
        assert_eq!(r.current.as_deref(), Some("1.8.2"));
        assert_eq!(r.error.as_deref(), Some("timeout"));
        assert!(!r.available);
    }
}
