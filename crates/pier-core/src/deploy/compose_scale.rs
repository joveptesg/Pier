//! Scaling a service deployed from git with its own docker-compose file.
//!
//! The replicas copy one compose service: the one the service's domain routes
//! to. They are written into the stack's own `docker-compose.yml` as extra
//! services that `extends` it, each labelled as a replica. Living in that file,
//! they are stopped, started, restarted and redeployed with the rest of the
//! stack, and Traefik balances the domain across all of them.

use std::collections::HashMap;

use crate::state::AppState;

const LEGACY_BEGIN_MARK: &str = "# pier-scale:begin";
const LEGACY_END_MARK: &str = "# pier-scale:end";

/// Label on every replica service and container: it is how the replicas are
/// told apart in the file and among the stack's containers.
const REPLICA_LABEL: &str = "pier.scale.replica";

/// Whether the service is deployed from git with its own compose file.
pub(crate) fn is_git_compose(git_repo_url: Option<&str>, build_strategy: Option<&str>) -> bool {
    git_repo_url.is_some_and(|u| !u.trim().is_empty()) && build_strategy == Some("docker-compose")
}

/// The compose service that scaling copies: the one the first active domain
/// routes to, or the file's first service when that domain names none (that is
/// where such a domain routes). `None` with no active domain, as replicas would
/// get no traffic, and when the named service is not in `yaml`.
pub(crate) fn target_service(
    db: &rusqlite::Connection,
    service_id: &str,
    yaml: &str,
) -> Option<String> {
    let domain_service: Option<Option<String>> = db
        .query_row(
            "SELECT compose_service FROM domains
             WHERE service_id = ?1 AND is_active = 1 ORDER BY rowid LIMIT 1",
            [service_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .ok();
    let services = super::parse_compose_services(yaml, &HashMap::new());
    match domain_service? {
        Some(name) if !name.trim().is_empty() => {
            services.into_iter().map(|s| s.name).find(|n| *n == name)
        }
        _ => default_service(db, service_id, services),
    }
}

/// The service a domain bound to none goes to, else the first in the file.
fn default_service(
    db: &rusqlite::Connection,
    service_id: &str,
    services: Vec<super::ComposeService>,
) -> Option<String> {
    crate::api::domains::default_route(db, service_id, &services, false)
        .and_then(|(_, service)| service)
        .or_else(|| services.into_iter().next().map(|s| s.name))
}

/// Indexes of the `services:` line and of the first line after its block.
fn services_block(lines: &[&str]) -> Option<(usize, usize)> {
    let start = lines.iter().position(|l| l.trim_end() == "services:")?;
    let end = lines[start + 1..]
        .iter()
        .position(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with('#') && !l.starts_with([' ', '\t'])
        })
        .map_or(lines.len(), |i| start + 1 + i);
    Some((start, end))
}

/// Indentation of the service keys under `services:`.
fn service_indent(lines: &[&str], start: usize, end: usize) -> usize {
    lines[start + 1..end]
        .iter()
        .find(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with('#')
        })
        .map_or(2, |l| l.len() - l.trim_start().len())
}

/// What a service declares about its image: `(has build:, image: value,
/// container_name: value)`, read from its own top-level properties.
fn service_props(yaml: &str, service: &str) -> (bool, Option<String>, Option<String>) {
    let lines: Vec<&str> = yaml.lines().collect();
    let Some((start, end)) = services_block(&lines) else {
        return (false, None, None);
    };
    let svc_ind = service_indent(&lines, start, end);
    let Some(svc_line) = (start + 1..end).find(|&i| {
        let l = lines[i];
        l.len() - l.trim_start().len() == svc_ind && l.trim() == format!("{service}:")
    }) else {
        return (false, None, None);
    };
    let mut prop_ind: Option<usize> = None;
    let (mut has_build, mut image, mut container) = (false, None, None);
    for l in &lines[svc_line + 1..end] {
        let t = l.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let ind = l.len() - l.trim_start().len();
        if ind <= svc_ind {
            break;
        }
        if *prop_ind.get_or_insert(ind) != ind {
            continue;
        }
        let value = |key: &str| {
            t.strip_prefix(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        if t == "build:" || t.starts_with("build: ") {
            has_build = true;
        } else if let Some(v) = value("image:") {
            image = Some(v);
        } else if let Some(v) = value("container_name:") {
            container = Some(v.trim_matches(['"', '\'']).to_string());
        }
    }
    (has_build, image, container)
}

/// Prefix of the replica container names: replica N is `{prefix}-{N}`.
///
/// Matches what compose names the first one: its `container_name:`, else
/// `{project}-{service}-1`.
fn container_prefix(yaml: &str, stack_name: &str, service: &str) -> String {
    service_props(yaml, service)
        .2
        .unwrap_or_else(|| format!("{stack_name}-{service}"))
}

/// Container names of replicas 2..=`replicas` of `service`, the ones the
/// replica block adds next to the stack's own container.
pub(crate) fn replica_containers(
    yaml: &str,
    stack_name: &str,
    service: &str,
    replicas: i64,
) -> Vec<String> {
    let prefix = container_prefix(yaml, stack_name, service);
    (2..=replicas).map(|i| format!("{prefix}-{i}")).collect()
}

/// `yaml` without the replica services, if it has any.
///
/// A replica is a service whose block carries [`REPLICA_LABEL`]; its block runs
/// from its key to the next service key. Found this way rather than by a range
/// of lines, so the lines other deploy steps add to the services around the
/// replicas (`ports:`, `init:`, networks) stay with their own service.
pub(crate) fn without_replicas(yaml: &str) -> String {
    let lines: Vec<&str> = yaml.lines().collect();
    let Some((start, end)) = services_block(&lines) else {
        return yaml.to_string();
    };
    let svc_ind = service_indent(&lines, start, end);
    let is_key = |l: &str| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with('#') && l.len() - l.trim_start().len() <= svc_ind
    };
    let mut drop = vec![false; lines.len()];
    let mut i = start + 1;
    while i < end {
        if !is_key(lines[i]) {
            i += 1;
            continue;
        }
        let next = (i + 1..end).find(|&j| is_key(lines[j])).unwrap_or(end);
        // Blank lines before the next key separate blocks; they are not the
        // replica's.
        let mut last = next;
        while last > i + 1 && lines[last - 1].trim().is_empty() {
            last -= 1;
        }
        let label = format!("{REPLICA_LABEL}:");
        if lines[i + 1..last]
            .iter()
            .any(|l| l.trim().starts_with(&label))
        {
            drop[i..last].iter_mut().for_each(|d| *d = true);
        }
        i = next;
    }
    // Marker comments an earlier version wrapped the replicas in.
    for (d, l) in drop.iter_mut().zip(&lines) {
        if matches!(l.trim(), LEGACY_BEGIN_MARK | LEGACY_END_MARK) {
            *d = true;
        }
    }
    if !drop.contains(&true) {
        return yaml.to_string();
    }
    let mut s = lines
        .iter()
        .zip(&drop)
        .filter(|(_, d)| !**d)
        .map(|(l, _)| *l)
        .collect::<Vec<_>>()
        .join("\n");
    if yaml.ends_with('\n') {
        s.push('\n');
    }
    s
}

/// `yaml` with `replicas` copies of `service` in all (the original included),
/// replacing any replicas written before. One replica removes them.
///
/// A replica of a service that builds runs the image the original builds, so
/// the image is built once; it publishes no host port, as two containers
/// cannot bind the same one and Traefik reaches it by name.
pub(crate) fn with_replicas(yaml: &str, stack_name: &str, service: &str, replicas: i64) -> String {
    let base = without_replicas(yaml);
    if replicas <= 1 {
        return base;
    }
    let lines: Vec<&str> = base.lines().collect();
    let Some((start, end)) = services_block(&lines) else {
        return base;
    };
    let ind = " ".repeat(service_indent(&lines, start, end));
    let (has_build, image, _) = service_props(&base, service);
    let prefix = container_prefix(&base, stack_name, service);

    let mut block = Vec::new();
    for i in 2..=replicas {
        block.push(format!("{ind}{service}_{i}:"));
        block.push(format!("{ind}  extends:"));
        block.push(format!("{ind}    service: {service}"));
        if has_build {
            let image = image
                .clone()
                .unwrap_or_else(|| format!("{stack_name}-{service}"));
            block.push(format!("{ind}  build: !reset null"));
            block.push(format!("{ind}  image: {image}"));
            block.push(format!("{ind}  pull_policy: never"));
        }
        block.push(format!("{ind}  container_name: {prefix}-{i}"));
        block.push(format!("{ind}  ports: !reset []"));
        block.push(format!("{ind}  labels:"));
        block.push(format!("{ind}    {REPLICA_LABEL}: \"{i}\""));
    }

    // After the block's last non-blank line, so the blank line that separates
    // it from the next top-level key stays where it was.
    let mut at = end;
    while at > start + 1 && lines[at - 1].trim().is_empty() {
        at -= 1;
    }
    let mut out: Vec<String> = lines[..at].iter().map(|l| l.to_string()).collect();
    out.extend(block);
    out.extend(lines[at..].iter().map(|l| l.to_string()));
    let mut s = out.join("\n");
    if base.ends_with('\n') || base.is_empty() {
        s.push('\n');
    }
    s
}

/// For a deploy: `yaml` with the replicas the service is scaled to, and the
/// scaled compose service with its replica count for the deploy log. `yaml`
/// unchanged for a service that runs one replica, or whose domain is gone.
pub(crate) fn apply_saved_scale(
    state: &AppState,
    service_id: &str,
    stack_name: &str,
    yaml: &str,
) -> (String, Option<(String, i64)>) {
    let Ok(db) = state.db.lock() else {
        return (yaml.to_string(), None);
    };
    let replicas: i64 = db
        .query_row(
            "SELECT COALESCE(replicas, 1) FROM services WHERE id = ?1",
            [service_id],
            |row| row.get(0),
        )
        .unwrap_or(1);
    if replicas <= 1 {
        return (yaml.to_string(), None);
    }
    match target_service(&db, service_id, yaml) {
        Some(svc) => (
            with_replicas(yaml, stack_name, &svc, replicas),
            Some((svc, replicas)),
        ),
        None => (yaml.to_string(), None),
    }
}

/// Replica containers of `stack_name` that `yaml` no longer declares, left
/// behind when the service is scaled down.
pub(crate) async fn stale_replicas(stack_name: &str, yaml: &str) -> Vec<String> {
    let declared: Vec<String> = super::parse_compose_services(yaml, &HashMap::new())
        .into_iter()
        .map(|s| s.name)
        .collect();
    let Ok(out) = tokio::process::Command::new("docker")
        .args([
            "ps",
            "-a",
            "--filter",
            &format!("label=com.docker.compose.project={stack_name}"),
            "--filter",
            &format!("label={REPLICA_LABEL}"),
            "--format",
            "{{.Names}}\t{{.Label \"com.docker.compose.service\"}}",
        ])
        .output()
        .await
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(_, service)| !declared.iter().any(|d| d == service))
        .map(|(container, _)| container.to_string())
        .collect()
}

/// Stop and remove the replica containers `yaml` no longer declares. `docker
/// stop` sends SIGTERM first, so requests already inside one can finish.
pub(crate) async fn remove_stale_replicas(stack_name: &str, yaml: &str) {
    for container in stale_replicas(stack_name, yaml).await {
        let _ = tokio::process::Command::new("docker")
            .args(["stop", "-t", "10", &container])
            .output()
            .await;
        let _ = tokio::process::Command::new("docker")
            .args(["rm", "-f", &container])
            .output()
            .await;
    }
}

/// Wait until each of `containers` accepts TCP connections on `port`, for at
/// most `timeout` in all. An app takes a moment to listen after its container
/// starts; routing to it before that answers 502. Returns the containers that
/// never answered.
pub(crate) async fn wait_listening(
    containers: &[String],
    port: u16,
    timeout: std::time::Duration,
) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut pending: Vec<String> = containers.to_vec();
    while !pending.is_empty() && tokio::time::Instant::now() < deadline {
        let mut still = Vec::new();
        for c in pending {
            if !container_listens(&c, port).await {
                still.push(c);
            }
        }
        pending = still;
        if !pending.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }
    pending
}

/// Whether `container` accepts a TCP connection on `port` on any of its
/// network addresses, reached from the host.
pub(crate) async fn container_listens(container: &str, port: u16) -> bool {
    let Ok(out) = tokio::process::Command::new("docker")
        .args([
            "inspect",
            "-f",
            "{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}",
            container,
        ])
        .output()
        .await
    else {
        return false;
    };
    for ip in String::from_utf8_lossy(&out.stdout).split_whitespace() {
        let Ok(addr) = ip.parse::<std::net::IpAddr>() else {
            continue;
        };
        let connect = tokio::net::TcpStream::connect((addr, port));
        if let Ok(Ok(_)) = tokio::time::timeout(std::time::Duration::from_secs(1), connect).await {
            return true;
        }
    }
    false
}

/// Port of an upstream URL such as `http://app:3000`.
pub(crate) fn url_port(url: &str) -> Option<u16> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split('/').next()?;
    authority.rsplit_once(':')?.1.parse().ok()
}

/// Load-balancing plan for a git compose service scaled past one replica.
pub(crate) struct ComposeLb {
    /// Compose service whose domains are balanced.
    pub service: String,
    /// The file's first service: where a domain naming no service routes.
    pub default_service: String,
    /// Upstream containers besides the original.
    pub replica_containers: Vec<String>,
    /// Cookie name when the strategy is sticky.
    pub sticky_cookie: Option<String>,
}

/// The balancing plan of `service_id`, or `None` when it is not a git compose
/// service running more than one replica.
pub(crate) fn lb_plan(state: &AppState, service_id: &str) -> Option<ComposeLb> {
    let db = state.db.lock().ok()?;
    #[allow(clippy::type_complexity)]
    let (name, git_url, strategy, replicas, lb_strategy, cookie, yaml): (
        String,
        Option<String>,
        Option<String>,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = db
        .query_row(
            "SELECT name, git_repo_url, build_strategy, COALESCE(replicas, 1), lb_strategy,
                    lb_sticky_cookie, compose_content
             FROM services WHERE id = ?1",
            [service_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .ok()?;
    if replicas <= 1 || !is_git_compose(git_url.as_deref(), strategy.as_deref()) {
        return None;
    }
    let yaml = yaml?;
    let service = target_service(&db, service_id, &yaml)?;
    let services = super::parse_compose_services(&yaml, &HashMap::new());
    let default_service = default_service(&db, service_id, services)?;
    let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));
    Some(ComposeLb {
        replica_containers: replica_containers(&yaml, &stack_name, &service, replicas),
        service,
        default_service,
        sticky_cookie: (lb_strategy.as_deref() == Some("sticky"))
            .then(|| cookie.filter(|c| !c.trim().is_empty()))
            .map(|c| c.unwrap_or_else(|| "PIER_SESSION".to_string())),
    })
}

/// `url` with its host replaced by `host`: `http://app:3000/x` → `http://{host}:3000/x`.
pub(crate) fn with_host(url: &str, host: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let rest = &url[scheme_end + 3..];
    let host_end = rest.find([':', '/']).unwrap_or(rest.len());
    format!("{}{host}{}", &url[..scheme_end + 3], &rest[host_end..])
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPOSE: &str = "services:\n  app:\n    build:\n      context: .\n    container_name: namaz-time-api\n    env_file: .env\n    ports:\n      - \"127.0.0.1:20001:6031\"\n\n  redis:\n    image: redis:8-alpine\n\nnetworks:\n  pier-net:\n    external: true\n";

    #[test]
    fn with_replicas_adds_copies_inside_services_block() {
        let out = with_replicas(COMPOSE, "pier-reminder", "app", 3);
        let names: Vec<String> = crate::deploy::parse_compose_services(&out, &HashMap::new())
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["app", "redis", "app_2", "app_3"]);
        assert!(out.contains("    container_name: namaz-time-api-2\n"));
        assert!(out.contains("    container_name: namaz-time-api-3\n"));
        // Built once: the copies run the original's image.
        assert!(out.contains("    build: !reset null\n    image: pier-reminder-app\n"));
        // The top-level networks key is still after the services block.
        assert!(out.contains("      pier.scale.replica: \"3\"\n\nnetworks:\n"));
        // Replica blocks publish no host port.
        let parsed = crate::deploy::parse_compose_services(&out, &HashMap::new());
        assert!(parsed
            .iter()
            .find(|s| s.name == "app_2")
            .unwrap()
            .ports
            .is_empty());
    }

    #[test]
    fn with_replicas_replaces_and_removes_its_block() {
        let three = with_replicas(COMPOSE, "pier-reminder", "app", 3);
        let two = with_replicas(&three, "pier-reminder", "app", 2);
        assert!(two.contains("app_2:"));
        assert!(!two.contains("app_3:"));
        assert_eq!(two.matches("app_2:").count(), 1);
        assert_eq!(with_replicas(&two, "pier-reminder", "app", 1), COMPOSE);
    }

    #[test]
    fn lines_other_steps_add_stay_with_their_service() {
        // Start and restart re-inject ports, networks and init after the
        // replicas were written: the original's port lands before the first
        // replica, the last replica gets lines appended to its block.
        let scaled = with_replicas(COMPOSE, "pier-reminder", "app", 2)
            .replace(
                "\n  app_2:\n",
                "\n    init: true\n  app_2:\n",
            )
            .replace(
                "      pier.scale.replica: \"2\"\n",
                "      pier.scale.replica: \"2\"\n    networks:\n      - pier-net\n    init: true\n",
            );
        let three = with_replicas(&scaled, "pier-reminder", "app", 3);
        let base = without_replicas(&three);
        assert!(base.contains("    image: redis:8-alpine\n    init: true\n\nnetworks:\n"));
        assert!(!base.contains("pier-net\n    init"));
        assert_eq!(three.matches("pier.scale.replica").count(), 2);
    }

    #[test]
    fn replicas_inside_legacy_markers_are_removed_keeping_injected_lines() {
        let legacy = "services:\n  app:\n    image: a\n  # pier-scale:begin\n    ports:\n      - \"127.0.0.1:6031:6031\"\n  app_2:\n    extends:\n      service: app\n    labels:\n      pier.scale.replica: \"2\"\n  # pier-scale:end\n    init: true\n";
        assert_eq!(
            without_replicas(legacy),
            "services:\n  app:\n    image: a\n    ports:\n      - \"127.0.0.1:6031:6031\"\n"
        );
    }

    #[test]
    fn replicas_of_image_service_keep_its_image_and_default_names() {
        let yaml = "services:\n    web:\n        image: nginx:1\n";
        let out = with_replicas(yaml, "pier-site", "web", 2);
        assert!(!out.contains("build: !reset"));
        assert!(out.contains("\n    web_2:\n      extends:\n        service: web\n      container_name: pier-site-web-2\n"));
        assert_eq!(
            replica_containers(yaml, "pier-site", "web", 3),
            ["pier-site-web-2", "pier-site-web-3"]
        );
    }

    #[test]
    fn explicit_image_of_built_service_is_reused() {
        let yaml = "services:\n  api:\n    build: .\n    image: \"acme/api:${TAG}\"\n";
        let out = with_replicas(yaml, "pier-acme", "api", 2);
        assert!(out.contains("    image: \"acme/api:${TAG}\"\n    pull_policy: never\n"));
    }

    #[test]
    fn target_service_follows_the_first_domain() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::schema::run_migrations(&db).unwrap();
        db.execute(
            "INSERT INTO services (id, name, service_type, status) VALUES ('s1', 'x', 'compose', 'running')",
            [],
        )
        .unwrap();
        assert_eq!(target_service(&db, "s1", COMPOSE), None);
        db.execute(
            "INSERT INTO domains (id, service_id, domain, is_active) VALUES ('d1', 's1', 'a.example', 1)",
            [],
        )
        .unwrap();
        assert_eq!(target_service(&db, "s1", COMPOSE).as_deref(), Some("app"));
        db.execute("UPDATE domains SET compose_service = 'redis'", [])
            .unwrap();
        assert_eq!(target_service(&db, "s1", COMPOSE).as_deref(), Some("redis"));
        db.execute("UPDATE domains SET compose_service = 'gone'", [])
            .unwrap();
        assert_eq!(target_service(&db, "s1", COMPOSE), None);
    }

    #[test]
    fn with_host_swaps_only_the_host() {
        assert_eq!(
            with_host("http://namaz-time-api:6031", "namaz-time-api-2"),
            "http://namaz-time-api-2:6031"
        );
        assert_eq!(with_host("https://a/x", "b"), "https://b/x");
    }

    #[test]
    fn url_port_reads_the_upstream_port() {
        assert_eq!(url_port("http://namaz-time-api:6031"), Some(6031));
        assert_eq!(url_port("https://app:8443/x"), Some(8443));
        assert_eq!(url_port("http://app"), None);
    }
}
