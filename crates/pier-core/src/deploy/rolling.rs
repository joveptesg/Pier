//! Redeploying a scaled service one replica at a time.
//!
//! Recreating every replica at once leaves the domain with no upstream for as
//! long as the new containers take to start: seconds of 502. Here each replica
//! is taken out of its Traefik route, recreated, waited for until it answers on
//! its port, and put back before the next one goes, so the others carry the
//! traffic throughout.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use crate::state::AppState;

/// How long a replica stays out of the route before it is stopped: Traefik
/// applies a changed file after up to 2s, and requests already inside the
/// replica finish meanwhile.
const DRAIN: Duration = Duration::from_secs(3);

/// The longest a new replica gets to start answering on its port while its
/// container keeps running. Long enough for a slow boot (Rails, a JVM, migrations
/// at start); a container that stops or restarts ends the wait at once.
const READY_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Upstream hosts (container names) taken out of a service's route, by
/// service id.
static DRAINING: LazyLock<Mutex<HashMap<String, HashSet<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn set_draining(service_id: &str, host: &str, draining: bool) {
    let Ok(mut map) = DRAINING.lock() else {
        return;
    };
    let hosts = map.entry(service_id.to_string()).or_default();
    if draining {
        hosts.insert(host.to_string());
    } else {
        hosts.remove(host);
    }
    if hosts.is_empty() {
        map.remove(service_id);
    }
}

/// Host part of an upstream URL: `http://app-2:3000/x` → `app-2`.
fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let end = rest.find([':', '/']).unwrap_or(rest.len());
    &rest[..end]
}

/// `upstreams` without the ones being replaced. All of them when that would
/// leave none: a route with no server answers 503 for sure, a replica being
/// replaced may still answer.
pub(crate) fn without_draining<T>(
    service_id: &str,
    upstreams: Vec<T>,
    url: impl Fn(&T) -> &str,
) -> Vec<T> {
    let draining = DRAINING
        .lock()
        .ok()
        .and_then(|map| map.get(service_id).cloned())
        .unwrap_or_default();
    if draining.is_empty() {
        return upstreams;
    }
    let kept: Vec<usize> = upstreams
        .iter()
        .enumerate()
        .filter(|(_, u)| !draining.contains(url_host(url(u))))
        .map(|(i, _)| i)
        .collect();
    if kept.is_empty() {
        return upstreams;
    }
    upstreams
        .into_iter()
        .enumerate()
        .filter(|(i, _)| kept.contains(i))
        .map(|(_, u)| u)
        .collect()
}

/// A replica to replace: its compose service and the container it runs as.
pub(crate) struct Replica {
    pub service: String,
    pub container: String,
}

/// Whether `container` exists and is running: only a live service has traffic
/// worth keeping up, a first deploy or a stopped stack is started as usual.
pub(crate) async fn is_running(container: &str) -> bool {
    tokio::process::Command::new("docker")
        .args(["inspect", "-f", "{{.State.Running}}", container])
        .output()
        .await
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
}

fn regenerate_route(state: &AppState, service_id: &str) {
    if let Err(e) = crate::api::domains::regenerate_for_service(state, service_id) {
        tracing::warn!("Rolling update of {service_id}: rewriting its route: {e}");
    }
}

/// `docker compose up -d` of the project `stack_name` in `stack_dir`, with
/// `args` after it. Its output, or the output of the failure.
async fn compose_up(stack_dir: &Path, stack_name: &str, args: &[&str]) -> Result<String, String> {
    let out = tokio::process::Command::new("docker")
        .args([
            "compose",
            "-p",
            stack_name,
            "-f",
            "docker-compose.yml",
            "up",
            "-d",
        ])
        .args(args)
        .current_dir(stack_dir)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.status.success() {
        Ok(text)
    } else {
        Err(text)
    }
}

/// After the replicas were replaced: start whatever else in the stack changed
/// and remove the containers of services no longer in the file.
pub(crate) async fn up_rest(stack_dir: &Path, stack_name: &str) -> Result<String, String> {
    compose_up(stack_dir, stack_name, &["--remove-orphans"]).await
}

/// `docker inspect` of `container` with the Go template `format`, trimmed.
async fn inspect(container: &str, format: &str) -> Option<String> {
    let out = tokio::process::Command::new("docker")
        .args(["inspect", "-f", format, container])
        .output()
        .await
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The last lines `container` printed, to show why it did not start.
async fn log_tail(container: &str) -> String {
    match tokio::process::Command::new("docker")
        .args(["logs", "--tail", "20", container])
        .output()
        .await
    {
        Ok(o) => format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        ),
        Err(_) => String::new(),
    }
}

/// Wait until `container` accepts connections on `port`. Fails as soon as the
/// container stops or restarts, else after [`READY_TIMEOUT`].
async fn wait_ready(container: &str, port: u16) -> Result<(), String> {
    let restarts = inspect(container, "{{.RestartCount}}").await;
    let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
    loop {
        if crate::deploy::compose_scale::container_listens(container, port).await {
            return Ok(());
        }
        let state = inspect(container, "{{.State.Status}} {{.RestartCount}}").await;
        let (status, count) = match state.as_deref().and_then(|s| s.split_once(' ')) {
            Some((s, c)) => (s.to_string(), Some(c.to_string())),
            None => ("gone".to_string(), None),
        };
        let stopped = matches!(status.as_str(), "exited" | "dead" | "gone");
        let restarted = count.is_some() && count != restarts;
        if stopped || restarted {
            let why = if restarted { "restarted" } else { "stopped" };
            return Err(format!(
                "{container} {why} before it answered on port {port}. Its last output:\n{}",
                log_tail(container).await
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "{container} did not answer on port {port} within {} minutes",
                READY_TIMEOUT.as_secs() / 60
            ));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Where the replicas of one service run and the port they answer on.
pub(crate) struct Target<'a> {
    pub state: &'a AppState,
    pub service_id: &'a str,
    pub stack_dir: &'a Path,
    pub stack_name: &'a str,
    pub port: u16,
}

/// Take `replica` out of the route, recreate it from the compose file as it is
/// now, wait until it answers, and put it back. On failure it stays out of the
/// route as written now.
async fn swap(t: &Target<'_>, replica: &Replica) -> Result<(), String> {
    set_draining(t.service_id, &replica.container, true);
    regenerate_route(t.state, t.service_id);
    tokio::time::sleep(DRAIN).await;

    let result = match compose_up(t.stack_dir, t.stack_name, &["--no-deps", &replica.service]).await
    {
        Ok(_) => wait_ready(&replica.container, t.port).await,
        Err(e) => Err(format!("Starting {} failed:\n{e}", replica.container)),
    };
    // Back in the route on success; on failure the next rewrite of the route,
    // after the rollback below, puts it back.
    set_draining(t.service_id, &replica.container, false);
    if result.is_ok() {
        regenerate_route(t.state, t.service_id);
    }
    result
}

/// The image the replicas ran before a deploy, kept under a tag of its own.
pub(crate) struct Previous {
    /// The name the replicas were started by: `pier-api-app`, `pier-api:3f2a…`.
    name: String,
    /// `<repository>:pier-rollback`, pointing at that image.
    kept: String,
}

/// `docker` with `args`; the error output when it fails.
async fn docker(args: &[&str]) -> Result<(), String> {
    let out = tokio::process::Command::new("docker")
        .args(args)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Repository part of an image name: `pier-api:3f2a` → `pier-api`,
/// `registry:5000/team/api` → itself. `None` for a digest or a bare id.
fn repository(name: &str) -> Option<&str> {
    if name.contains('@') || name.starts_with("sha256:") || name.is_empty() {
        return None;
    }
    let last = name.rfind('/').map_or(0, |i| i + 1);
    Some(match name[last..].rfind(':') {
        Some(colon) => &name[..last + colon],
        None => name,
    })
}

/// Before a deploy builds or pulls the new image: tag the image `replicas` run
/// now as `<repository>:pier-rollback`. The build moves the name to the new
/// image, and with Docker's containerd image store the old one is then known
/// only to the containers still running it; the tag keeps it, so a failed
/// rollout can return to it.
pub(crate) async fn keep_previous(replicas: &[Replica]) -> Option<Previous> {
    for r in replicas {
        let Some(v) = inspect(&r.container, "{{.Image}} {{.Config.Image}}").await else {
            continue;
        };
        let (id, name) = v.split_once(' ')?;
        let kept = format!("{}:pier-rollback", repository(name)?);
        return docker(&["tag", id, &kept]).await.ok().map(|()| Previous {
            name: name.to_string(),
            kept,
        });
    }
    None
}

/// Recreate `replicas` one at a time, each out of the route until it answers.
/// Images must be built already.
///
/// When a replica does not start, the replicas replaced so far, the failed one
/// included, go back to `previous`, one at a time as well, so the whole service
/// stays on the previous version. `previous_yaml` is the compose file to put
/// back for that, when the deploy replaced it with another one. Progress goes
/// to `log`.
pub(crate) async fn replace_one_by_one(
    t: &Target<'_>,
    replicas: &[Replica],
    previous: Option<&Previous>,
    previous_yaml: Option<&str>,
    log: &mut (dyn FnMut(&str) + Send),
) -> Result<(), String> {
    let mut result = Ok(());
    for (n, replica) in replicas.iter().enumerate() {
        log(&format!(
            "Rolling update {}/{}: replacing {}\n",
            n + 1,
            replicas.len(),
            replica.container
        ));
        let Err(err) = swap(t, replica).await else {
            continue;
        };
        log(&format!("{err}\n"));
        let back = roll_back(t, &replicas[..=n], previous, previous_yaml, log).await;
        result = Err(match back {
            Ok(()) => "The new version did not start, so every replica was returned to the \
                       previous version"
                .to_string(),
            Err(e) => format!(
                "The new version did not start, and returning to the previous version failed: {e}"
            ),
        });
        break;
    }
    forget(previous).await;
    result
}

/// Drop the tag [`keep_previous`] added. Only the tag goes; the image stays
/// while anything uses it.
async fn forget(previous: Option<&Previous>) {
    if let Some(p) = previous {
        let _ = docker(&["rmi", &p.kept]).await;
    }
}

/// Put `replaced` back on the `previous` image, newest first.
async fn roll_back(
    t: &Target<'_>,
    replaced: &[Replica],
    previous: Option<&Previous>,
    previous_yaml: Option<&str>,
    log: &mut (dyn FnMut(&str) + Send),
) -> Result<(), String> {
    let Some(previous) = previous else {
        return Err("the previous image is unknown".to_string());
    };
    if let Some(yaml) = previous_yaml {
        tokio::fs::write(t.stack_dir.join("docker-compose.yml"), yaml)
            .await
            .map_err(|e| format!("write compose file: {e}"))?;
    }
    // The build moved the name to the new image; point it back.
    docker(&["tag", &previous.kept, &previous.name])
        .await
        .map_err(|e| format!("docker tag: {e}"))?;
    for replica in replaced.iter().rev() {
        log(&format!(
            "Rolling back: returning {} to the previous version\n",
            replica.container
        ));
        swap(t, replica).await?;
    }
    Ok(())
}

/// Replicas of a built image (Dockerfile, Railpack) scaled past one: services
/// `app_<idx>`, containers `<stack>-<idx>`, as `compose_for_image_replicas`
/// writes them. With the port they serve on.
fn built_replicas(
    state: &AppState,
    service_id: &str,
    stack_name: &str,
) -> Option<(Vec<Replica>, u16)> {
    let slots = {
        let db = state.db.lock().ok()?;
        crate::deploy::build::scaled_replica_slots(&db, service_id)?
    };
    if slots.len() < 2 {
        return None;
    }
    let port = slots.first()?.1.first()?.2;
    let replicas = slots
        .iter()
        .map(|(idx, _)| Replica {
            service: format!("app_{idx}"),
            container: format!("{stack_name}-{idx}"),
        })
        .collect();
    Some((replicas, port))
}

/// Before a built image goes out as `yaml`: when the service runs as several
/// replicas, write `yaml` and replace them one by one. Nothing for a service
/// with one replica or none running; the caller's `up` then starts it as
/// before.
pub(crate) async fn roll_built(
    state: &AppState,
    service_id: &str,
    stack_name: &str,
    yaml: &str,
    previous: Option<Previous>,
    log: &mut (dyn FnMut(&str) + Send),
) -> Result<(), String> {
    let Some((replicas, port)) = built_replicas(state, service_id, stack_name) else {
        return Ok(());
    };
    let mut running = false;
    for r in &replicas {
        running |= is_running(&r.container).await;
    }
    if !running {
        forget(previous.as_ref()).await;
        return Ok(());
    }
    let stack_dir = state.config.data_dir.join("stacks").join(stack_name);
    let file = stack_dir.join("docker-compose.yml");
    let previous_yaml = tokio::fs::read_to_string(&file).await.ok();
    tokio::fs::write(&file, yaml)
        .await
        .map_err(|e| format!("Write compose file: {e}"))?;
    let target = Target {
        state,
        service_id,
        stack_dir: &stack_dir,
        stack_name,
        port,
    };
    replace_one_by_one(
        &target,
        &replicas,
        previous.as_ref(),
        previous_yaml.as_deref(),
        log,
    )
    .await
}

/// Before a built service's new image is built: keep the image its replicas
/// run, when it runs as several (see [`keep_previous`]).
pub(crate) async fn built_previous(
    state: &AppState,
    service_id: &str,
    stack_name: &str,
) -> Option<Previous> {
    let (replicas, _) = built_replicas(state, service_id, stack_name)?;
    keep_previous(&replicas).await
}

/// Replicas of a git compose service whose `service` runs `replicas` times:
/// the copies first, the original last, with the port they serve on. `None`
/// when the service has no route to read them from, or is not running: then
/// the stack goes up all at once as before.
pub(crate) async fn compose_replicas(
    state: &AppState,
    service_id: &str,
    stack_name: &str,
    yaml: &str,
    service: &str,
    replicas: i64,
) -> Option<(Vec<Replica>, u16)> {
    if replicas < 2 {
        return None;
    }
    let url = crate::api::domains::build_target_url(state, service_id, Some(service), None).ok()?;
    let port = crate::deploy::compose_scale::url_port(&url)?;
    let original = url_host(&url).to_string();
    if !is_running(&original).await {
        return None;
    }
    let mut list: Vec<Replica> =
        crate::deploy::compose_scale::replica_containers(yaml, stack_name, service, replicas)
            .into_iter()
            .zip(2..)
            .map(|(container, n)| Replica {
                service: format!("{service}_{n}"),
                container,
            })
            .collect();
    list.push(Replica {
        service: service.to_string(),
        container: original,
    });
    Some((list, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_drops_the_tag_only() {
        assert_eq!(repository("pier-api-app"), Some("pier-api-app"));
        assert_eq!(repository("pier-api:3f2a"), Some("pier-api"));
        assert_eq!(repository("reg:5000/team/api"), Some("reg:5000/team/api"));
        assert_eq!(
            repository("reg:5000/team/api:v2"),
            Some("reg:5000/team/api")
        );
        assert_eq!(repository("api@sha256:ab"), None);
        assert_eq!(repository("sha256:ab"), None);
    }

    #[test]
    fn url_host_strips_scheme_port_and_path() {
        assert_eq!(url_host("http://app-2:3000/x"), "app-2");
        assert_eq!(url_host("https://web"), "web");
        assert_eq!(url_host("app:80"), "app");
    }

    #[test]
    fn draining_upstreams_leave_the_route_but_never_empty_it() {
        let id = "rolling-test-service";
        let urls = vec!["http://a:80".to_string(), "http://b:80".to_string()];
        set_draining(id, "a", true);
        assert_eq!(
            without_draining(id, urls.clone(), |u| u.as_str()),
            ["http://b:80"]
        );
        set_draining(id, "b", true);
        assert_eq!(without_draining(id, urls.clone(), |u| u.as_str()), urls);
        set_draining(id, "a", false);
        set_draining(id, "b", false);
        assert_eq!(without_draining(id, urls.clone(), |u| u.as_str()), urls);
    }
}
