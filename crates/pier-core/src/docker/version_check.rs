//! Docker Engine API version: what Pier pins, and the warning for old Docker.
//!
//! Over the local socket bollard sends unversioned requests, so the daemon
//! answers in its own API version and any Docker works. Over TCP
//! (`PIER_DOCKER_HOST`) the version is pinned in every request path, and a
//! daemon older than that version rejects the request. bollard 0.22 defaults
//! to API 1.57 (Docker 29.10), so Pier keeps pinning 1.52 (Docker 29.0).
//!
//! A future Pier release will require API 1.57. Until then the panel warns
//! when Docker is older than 29.10, so operators update it in time.

use std::sync::RwLock;
use std::time::Duration;

use bollard::{ClientVersion, Docker};

/// API version pinned for a daemon reached over TCP (`PIER_DOCKER_HOST`).
pub const PINNED_API_VERSION: &ClientVersion = &ClientVersion {
    major_version: 1,
    minor_version: 52,
};

/// Engine API of Docker 29.10, the minimum a future Pier release will require.
const REQUIRED_API: (u32, u32) = (1, 57);

/// Docker can be updated while Pier keeps running; re-check this often.
const CHECK_INTERVAL: Duration = Duration::from_secs(3600);

/// Version of the local daemon (e.g. `29.1.3`) while its API is below
/// [`REQUIRED_API`]; `None` when it is new enough or not known yet.
static OUTDATED_DOCKER: RwLock<Option<String>> = RwLock::new(None);

/// True when an Engine API version such as `1.52` is below [`REQUIRED_API`].
/// An unparsable version is not reported.
pub fn api_outdated(api_version: &str) -> bool {
    let mut parts = api_version.trim().split('.');
    let (Some(major), Some(minor), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    match (major.parse::<u32>(), minor.parse::<u32>()) {
        (Ok(major), Ok(minor)) => (major, minor) < REQUIRED_API,
        _ => false,
    }
}

/// Start the background check of the local daemon's API version.
pub fn spawn_check(docker: Docker) {
    crate::supervise::spawn("docker_version_check", move || {
        let docker = docker.clone();
        async move {
            loop {
                check(&docker).await;
                tokio::time::sleep(CHECK_INTERVAL).await;
            }
        }
    });
}

/// Ask the daemon for its version now and update the warning. Returns the
/// version, `None` when Docker does not answer.
pub async fn check(docker: &Docker) -> Option<String> {
    let v = tokio::time::timeout(Duration::from_secs(10), docker.version())
        .await
        .ok()?
        .ok()?;
    let version = v.version.unwrap_or_default();
    let outdated = v
        .api_version
        .as_deref()
        .is_some_and(api_outdated)
        .then(|| version.clone());
    if let Ok(mut slot) = OUTDATED_DOCKER.write() {
        *slot = outdated;
    }
    Some(version)
}

/// The local Docker version while it is older than 29.10.
pub fn outdated() -> Option<String> {
    OUTDATED_DOCKER.read().ok().and_then(|v| v.clone())
}

/// Template function: [`outdated`].
pub fn outdated_docker_version() -> minijinja::Value {
    minijinja::Value::from(outdated())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_versions_below_1_57_are_outdated() {
        assert!(api_outdated("1.52"));
        assert!(api_outdated("1.56"));
        assert!(api_outdated("1.9"));
        assert!(!api_outdated("1.57"));
        assert!(!api_outdated("1.60"));
        assert!(!api_outdated("2.0"));
        assert!(!api_outdated(""));
        assert!(!api_outdated("1"));
        assert!(!api_outdated("1.52.1"));
        assert!(!api_outdated("v1.52"));
    }
}
