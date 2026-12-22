//! Requests to the root script `pier-maintenance` (Docker and OS packages).
//!
//! The panel creates a request file, a systemd path unit starts the script
//! with a fixed action, and the script reports through a JSON file. The
//! request's contents are never read: see `scripts/pier-maintenance.sh`.

use std::time::Duration;

use serde_json::Value;

use crate::state::SharedState;

const STATE_DIR: &str = "/var/lib/pier-updater";

const ALL: [Action; 4] = [
    Action::Docker,
    Action::OsSecurity,
    Action::OsAll,
    Action::AptRefresh,
];

/// What the panel can ask the root script to do.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Docker,
    OsSecurity,
    OsAll,
    AptRefresh,
}

impl Action {
    pub fn parse(s: &str) -> Option<Self> {
        ALL.into_iter().find(|a| a.name() == s)
    }

    /// Instance name of the unit; also names the status and log files.
    pub fn name(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::OsSecurity => "os-security",
            Self::OsAll => "os-all",
            Self::AptRefresh => "apt-refresh",
        }
    }

    pub fn request_file(self) -> &'static str {
        match self {
            Self::Docker => "/opt/pier/data/docker-update-request",
            Self::OsSecurity => "/opt/pier/data/os-security-request",
            Self::OsAll => "/opt/pier/data/os-all-request",
            Self::AptRefresh => "/opt/pier/data/apt-refresh-request",
        }
    }

    pub fn path_unit(self) -> &'static str {
        match self {
            Self::Docker => "pier-docker-update.path",
            Self::OsSecurity => "pier-os-security.path",
            Self::OsAll => "pier-os-all.path",
            Self::AptRefresh => "pier-apt-refresh.path",
        }
    }

    fn service(self) -> String {
        format!("pier-maintenance@{}.service", self.name())
    }

    /// The status file as the script wrote it, `null` when it never ran.
    async fn raw_status(self) -> Value {
        tokio::fs::read_to_string(format!("{STATE_DIR}/{}.json", self.name()))
            .await
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
}

/// `ActiveState` of each unit. `systemctl is-active` would not do: it reports
/// failure for a oneshot service that is still running (`activating`).
async fn unit_states(units: &[String]) -> Vec<String> {
    tokio::process::Command::new("systemctl")
        .args(["show", "-p", "ActiveState", "--value"])
        .args(units)
        .output()
        .await
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .map(Into::into)
                .collect()
        })
        .unwrap_or_default()
}

async fn any_running(units: &[String]) -> bool {
    unit_states(units)
        .await
        .iter()
        .any(|s| s == "activating" || s == "active")
}

/// True when the installer has set up the maintenance units on this server.
pub async fn available() -> bool {
    let states = unit_states(&ALL.map(|a| a.path_unit().to_string())).await;
    states.len() == ALL.len() && states.iter().all(|s| s == "active")
}

/// True while Pier, Docker or OS packages are being updated. A refresh of the
/// package lists does not count: the script makes the next action wait for it.
pub async fn busy() -> bool {
    any_running(&[
        "pier-updater.service".into(),
        Action::Docker.service(),
        Action::OsSecurity.service(),
        Action::OsAll.service(),
    ])
    .await
}

/// Ask the root script to run `action`. Returns `started_at` of the previous
/// run, so that its leftover status is not taken for the new one.
pub async fn request(action: Action) -> std::io::Result<String> {
    let before = text(&action.raw_status().await, "started_at");
    tokio::fs::write(action.request_file(), b"").await?;
    tracing::info!("maintenance requested: {}", action.name());
    Ok(before)
}

/// Wait until the run that followed `before` ends, at most `limit`.
pub async fn wait(action: Action, before: &str, limit: Duration) {
    let _ = tokio::time::timeout(limit, async {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let s = status(action).await;
            if text(&s, "started_at") != before && s["state"] != "running" {
                return;
            }
        }
    })
    .await;
}

/// Run `action` and collect the versions again once it is done.
pub async fn request_and_refresh(state: SharedState, action: Action) -> std::io::Result<String> {
    let before = request(action).await?;
    let previous = before.clone();
    tokio::spawn(async move {
        // The unit's own timeout is 60 minutes.
        wait(action, &previous, Duration::from_secs(61 * 60)).await;
        super::refresh(&state).await;
    });
    Ok(before)
}

/// Progress of the last run of `action` as the panel shows it.
pub async fn status(action: Action) -> Value {
    let raw = action.raw_status().await;
    let age = chrono::DateTime::parse_from_rfc3339(&text(&raw, "updated_at"))
        .map(|t| (chrono::Utc::now() - t.to_utc()).num_seconds().max(0) as u64)
        .unwrap_or(0);
    let state = text(&raw, "state");
    // Ask systemd only when its answer matters.
    let active = state == "running" && any_running(&[action.service()]).await;
    view(&raw, age, active)
}

/// What the panel shows for the status `raw` last written `age_secs` ago.
fn view(raw: &Value, age_secs: u64, unit_active: bool) -> Value {
    let written = text(raw, "state");
    let state = effective_state(&written, age_secs, unit_active);
    // Cut off at once, a run leaves its last step behind as the message;
    // stopped in an orderly way, it says so itself.
    let cut_off = state != "running" && written == "running";
    let message = if cut_off || raw["interrupted"] == true {
        crate::i18n::te("errors.system.update_interrupted").into()
    } else {
        raw["message"].clone()
    };
    serde_json::json!({
        "state": state,
        "message": message,
        "started_at": raw["started_at"],
        "from": raw["from"],
        "to": raw["to"],
        "changed": raw["changed"],
        "not_started": raw["not_started"],
    })
}

/// True when the last Docker update did not get to starting the containers
/// again: the script leaves their list behind. It ignores a list this old too.
pub fn docker_cut_off() -> bool {
    std::fs::metadata(format!("{STATE_DIR}/docker-ran"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < Duration::from_secs(24 * 3600))
}

/// The script's log, readable by the pier group.
pub async fn log(action: Action) -> String {
    tokio::fs::read_to_string(format!("{STATE_DIR}/{}.log", action.name()))
        .await
        .unwrap_or_default()
}

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_string()
}

/// State to show for a run. A run cut off by a reboot leaves `running` behind,
/// so it counts as failed once its unit is gone.
fn effective_state(state: &str, updated_age_secs: u64, unit_active: bool) -> &'static str {
    match state {
        "running" if unit_active || updated_age_secs <= 60 => "running",
        "running" | "failed" => "failed",
        "success" => "success",
        _ => "idle",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_actions_parse() {
        for a in [
            Action::Docker,
            Action::OsSecurity,
            Action::OsAll,
            Action::AptRefresh,
        ] {
            assert_eq!(Action::parse(a.name()), Some(a));
        }
        assert_eq!(Action::parse("docker; reboot"), None);
        assert_eq!(Action::parse("../docker"), None);
        assert_eq!(Action::parse(""), None);
    }

    /// The units watch the files the panel creates and pass the right action.
    #[test]
    fn units_match_the_actions() {
        let units = [
            (
                Action::Docker,
                include_str!("../../../../scripts/pier-docker-update.path"),
                "pier-docker-update.path",
            ),
            (
                Action::OsSecurity,
                include_str!("../../../../scripts/pier-os-security.path"),
                "pier-os-security.path",
            ),
            (
                Action::OsAll,
                include_str!("../../../../scripts/pier-os-all.path"),
                "pier-os-all.path",
            ),
            (
                Action::AptRefresh,
                include_str!("../../../../scripts/pier-apt-refresh.path"),
                "pier-apt-refresh.path",
            ),
        ];
        for (action, unit, file) in units {
            assert_eq!(action.path_unit(), file);
            assert!(unit.contains(&format!("PathExists={}\n", action.request_file())));
            assert!(unit.contains(&format!(
                "Unit=pier-maintenance@{}.service\n",
                action.name()
            )));
        }
    }

    #[test]
    fn interrupted_run_is_failed() {
        assert_eq!(effective_state("running", 61, false), "failed");
        assert_eq!(effective_state("running", 5, false), "running");
        assert_eq!(effective_state("running", 4000, true), "running");
        assert_eq!(effective_state("success", 4000, false), "success");
        assert_eq!(effective_state("failed", 4000, false), "failed");
        assert_eq!(effective_state("", 0, false), "idle");
    }

    /// A run cut off by a reboot must not show its last step as the error.
    #[test]
    fn interrupted_run_says_so() {
        let raw = serde_json::json!({"state": "running", "message": "Installing packages"});
        assert_eq!(
            view(&raw, 61, false)["message"],
            crate::i18n::te("errors.system.update_interrupted")
        );
        assert_eq!(view(&raw, 61, true)["message"], "Installing packages");
        // Stopped in an orderly way, the script had time to report it.
        let stopped =
            serde_json::json!({"state": "failed", "message": "cut off", "interrupted": true});
        assert_eq!(
            view(&stopped, 5, false)["message"],
            crate::i18n::te("errors.system.update_interrupted")
        );
        let failed = serde_json::json!({"state": "failed", "message": "apt failed"});
        assert_eq!(view(&failed, 61, false)["message"], "apt failed");
    }

    /// The panel tells "nothing to install" from an installation.
    #[test]
    fn unchanged_run_is_reported() {
        let raw = serde_json::json!({"state": "success", "changed": false});
        assert_eq!(view(&raw, 0, false)["changed"], false);
    }
}
