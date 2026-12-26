pub mod cluster;

use std::collections::HashMap;

use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};

#[derive(RustEmbed)]
#[folder = "../../templates/"]
struct CatalogAssets;

// ── TOML Template Structures ────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogItem {
    pub meta: CatalogMeta,
    pub docker: Option<DockerConfig>,
    pub compose: Option<ComposeConfig>,
    #[serde(default)]
    pub ports: HashMap<String, PortConfig>,
    #[serde(default)]
    pub volumes: HashMap<String, VolumeConfig>,
    #[serde(default)]
    pub env: HashMap<String, EnvVar>,
    pub healthcheck: Option<HealthcheckConfig>,
    pub versions: Option<VersionsConfig>,
    pub ui: Option<UiConfig>,
    pub cluster: Option<ClusterConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogMeta {
    pub id: String,
    pub name: String,
    pub description: String,
    pub category: String,
    pub icon: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub long_description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DockerConfig {
    pub image: String,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub entrypoint: Vec<String>,
    /// Linux capabilities to add (e.g. `NET_ADMIN` for VPN containers).
    #[serde(default)]
    pub cap_add: Vec<String>,
    /// `sysctls` entries (e.g. `net.ipv4.ip_forward=1`).
    #[serde(default)]
    pub sysctls: Vec<String>,
    /// Host devices to expose (e.g. `/dev/net/tun:/dev/net/tun`).
    #[serde(default)]
    pub devices: Vec<String>,
    /// Size of `/dev/shm` in compose syntax (e.g. `512m`, `1g`).
    ///
    /// Browser- and desktop-in-container images (KasmVNC) crash on the
    /// 64 MB Docker default; Chrome in particular needs at least `512m`.
    pub shm_size: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComposeConfig {
    pub template: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortConfig {
    pub internal: u16,
    #[serde(default = "default_tcp")]
    pub protocol: String,
    /// Application-level scheme Traefik must use to reach this port —
    /// `http` (default) or `https`. Only a few images serve HTTPS with a
    /// self-signed cert on their own port (KasmVNC on 6901); those get an
    /// `insecureSkipVerify` serversTransport in the generated proxy config.
    #[serde(default = "default_http")]
    pub scheme: String,
    pub description: Option<String>,
}

fn default_tcp() -> String {
    "tcp".to_string()
}

fn default_http() -> String {
    "http".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeConfig {
    pub mount: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvVar {
    pub default: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub secret: bool,
    /// Generate a random value of this many characters when no `default` is
    /// set. For keys an image checks for length — Django-based images refuse a
    /// `SECRET_KEY` under 50 characters, longer than the 24 `{{password}}` gets.
    #[serde(default)]
    pub generate: Option<usize>,
    /// The service reads this variable as a list separated by spaces. A list
    /// typed with commas is converted when the compose file is written.
    #[serde(default)]
    pub space_separated: bool,
}

impl EnvVar {
    /// The value a new service starts with: the `default` with `{{vars}}`
    /// substituted, else a generated secret when `generate` asks for one.
    pub fn initial_value(&self, vars: &HashMap<String, String>) -> String {
        match (&self.default, self.generate) {
            (Some(d), _) => substitute(d, vars),
            (None, Some(len)) => generate_password(len),
            (None, None) => String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthcheckConfig {
    pub test: Vec<String>,
    #[serde(default = "default_interval")]
    pub interval: String,
    #[serde(default = "default_timeout")]
    pub timeout: String,
    #[serde(default = "default_retries")]
    pub retries: u32,
    pub start_period: Option<String>,
}

fn default_interval() -> String {
    "10s".to_string()
}
fn default_timeout() -> String {
    "5s".to_string()
}
fn default_retries() -> u32 {
    5
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionsConfig {
    pub available: Vec<String>,
    pub default: String,
    /// Option → image tag actually deployed, for options whose upstream tag
    /// would move under existing services (postgres `latest` jumping a major).
    #[serde(default)]
    pub aliases: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiConfig {
    pub fields: indexmap::IndexMap<String, UiField>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiField {
    #[serde(rename = "type")]
    pub field_type: String,
    pub label: String,
    #[serde(default)]
    pub required: bool,
    pub default: Option<String>,
    pub placeholder: Option<String>,
    pub options_from: Option<String>,
    pub maps_to: Option<String>,
    #[serde(default)]
    pub auto_generate: bool,
    pub options: Option<Vec<String>>,
    /// `type = "database"` only: catalog ids of the Pier services the field
    /// may link to (`postgresql`, `postgis`, `timescaledb`).
    #[serde(default)]
    pub engines: Vec<String>,
    /// `type = "database"` only: label of the "no linked database" choice
    /// (the app's built-in storage, e.g. SQLite).
    pub none_label: Option<String>,
    /// `type = "database"` only: `postgresql` versions offered as "create a
    /// new PostgreSQL service". Empty hides that choice.
    #[serde(default)]
    pub new_versions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterConfig {
    #[serde(default)]
    pub supported: bool,
    #[serde(default = "default_min_nodes")]
    pub min_nodes: usize,
    #[serde(default = "default_max_nodes")]
    pub max_nodes: usize,
    #[serde(default = "default_nodes")]
    pub default_nodes: usize,
    #[serde(default)]
    pub description: String,
}

fn default_min_nodes() -> usize {
    2
}
fn default_max_nodes() -> usize {
    5
}
fn default_nodes() -> usize {
    3
}

// ── Loading ─────────────────────────────────────────────────

/// Load all catalog templates from embedded TOML files.
pub fn load_catalog() -> Vec<CatalogItem> {
    let mut items = Vec::new();

    for path in CatalogAssets::iter() {
        if !path.ends_with(".toml") {
            continue;
        }
        if let Some(file) = CatalogAssets::get(&path) {
            match std::str::from_utf8(file.data.as_ref()) {
                Ok(content) => match toml::from_str::<CatalogItem>(content) {
                    Ok(item) => {
                        tracing::info!("Loaded catalog template: {} ({})", item.meta.id, path);
                        items.push(item);
                    }
                    Err(e) => {
                        tracing::warn!("Failed to parse catalog template {path}: {e}");
                    }
                },
                Err(e) => {
                    tracing::warn!("Invalid UTF-8 in catalog template {path}: {e}");
                }
            }
        }
    }

    // Sort: git first, then applications, then databases (by popularity), then services
    items.sort_by(|a, b| {
        let cat_order = |cat: &str| match cat {
            "git" => 0,
            "application" => 1,
            "database" => 2,
            "service" => 3,
            _ => 4,
        };
        let db_popularity = |id: &str| match id {
            "postgresql" => 0,
            "postgis" => 1,
            "mysql" => 2,
            "redis" => 3,
            "mongodb" => 4,
            "mariadb" => 5,
            "clickhouse" => 6,
            "cassandra" => 7,
            "scylladb" => 8,
            "timescaledb" => 9,
            _ => 99,
        };
        cat_order(&a.meta.category)
            .cmp(&cat_order(&b.meta.category))
            .then_with(|| {
                if a.meta.category == "database" && b.meta.category == "database" {
                    db_popularity(&a.meta.id).cmp(&db_popularity(&b.meta.id))
                } else if a.meta.category == "service" && b.meta.category == "service" {
                    let svc = |id: &str| match id {
                        "supabase" => 0,
                        "grafana" => 1,
                        "grafana-postgresql" => 2,
                        "elasticsearch" => 3,
                        "elasticsearch-kibana" => 4,
                        "rabbitmq" => 5,
                        "centrifugo" => 6,
                        "qdrant" => 7,
                        "portainer" => 8,
                        "gitea" => 9,
                        "gitea-postgresql" => 10,
                        "directus" => 11,
                        "directus-postgresql" => 12,
                        "nocobase" => 13,
                        "matrix-synapse-postgresql" => 14,
                        "matrix-synapse-sqlite" => 15,
                        "beszel" => 16,
                        "bugsink" => 17,
                        "gotify" => 18,
                        "audiobookshelf" => 19,
                        "berth" => 20,
                        "amneziawg" => 21,
                        "minecraft" => 22,
                        "terraria" => 23,
                        "kasm-chrome" => 24,
                        "kasm-desktop" => 25,
                        _ => 99,
                    };
                    svc(&a.meta.id).cmp(&svc(&b.meta.id))
                } else {
                    a.meta.name.cmp(&b.meta.name)
                }
            })
    });

    items
}

// ── Substitution ────────────────────────────────────────────

/// Replace `{{key}}` placeholders in a template string.
pub fn substitute(template: &str, vars: &HashMap<String, String>) -> String {
    let mut result = template.to_string();
    for (key, value) in vars {
        let pattern = format!("{{{{{key}}}}}");
        result = result.replace(&pattern, value);
    }
    result
}

/// `value` as a double-quoted YAML string. A JSON string is one, so quotes,
/// backslashes and line breaks in a value keep the compose file valid.
fn yaml_quoted(value: &str) -> String {
    serde_json::Value::from(value).to_string()
}

/// `a, b,c` as `a b c`.
fn spaces_for_commas(list: &str) -> String {
    list.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|entry| !entry.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Generate a random password of the given length.
pub fn generate_password(len: usize) -> String {
    use rand::RngExt;
    // URL-safe charset: upper + lower + digits + safe chars only (no special chars that break URLs/SQL/shell)
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    (0..len.max(24))
        .map(|_| {
            let idx: usize = rng.random_range(0..CHARSET.len());
            CHARSET[idx] as char
        })
        .collect()
}

// ── Compose Builder ─────────────────────────────────────────

/// The image a `[docker]` template deploys for these vars, honouring
/// `[versions].aliases`: an alias naming a whole image
/// (`pgvector/pgvector:1.0.0-pg18`) replaces the template image, a bare tag
/// (`18`) fills `{{version}}`. `None` for templates without `[docker]`.
pub fn resolve_image(item: &CatalogItem, env_vars: &HashMap<String, String>) -> Option<String> {
    let docker = item.docker.as_ref()?;
    let pinned = item
        .versions
        .as_ref()
        .and_then(|v| env_vars.get("version").and_then(|ver| v.aliases.get(ver)));
    Some(match pinned {
        Some(target) if target.contains('/') || target.contains(':') => target.clone(),
        Some(tag) => {
            let mut vars = env_vars.clone();
            vars.insert("version".to_string(), tag.clone());
            substitute(&docker.image, &vars)
        }
        None => substitute(&docker.image, env_vars),
    })
}

/// Build docker-compose.yml for a simple single-container template.
///
/// Thin wrapper over `build_compose_yaml_scaled` for backward compatibility.
/// Generates a single replica bound to `127.0.0.1` (main-server default).
pub fn build_compose_yaml(
    item: &CatalogItem,
    service_id: &str,
    name: &str,
    env_vars: &HashMap<String, String>,
    ports: &[ReplicaPortMapping],
    network_name: Option<&str>,
) -> String {
    build_compose_yaml_scaled(
        item,
        service_id,
        name,
        env_vars,
        &[(1, ports.to_vec())],
        network_name,
        false,
    )
}

/// `(port_name, host_port, container_port, public_port)` — one published port of a replica.
///
/// `public_port` is `Some(p)` when the operator toggled "Make publicly available"
/// for this port; emitted as an extra `0.0.0.0:{p}:{container_port}` Docker port
/// binding alongside the always-on `127.0.0.1:{host_port}:{container_port}` mapping.
/// `None` means no public exposure (internal Docker network access only).
pub type ReplicaPortMapping = (String, u16, u16, Option<u16>);

/// `(replica_index, port_mappings)` — one scaled replica and its ports.
pub type ReplicaSlot = (i64, Vec<ReplicaPortMapping>);

/// Build docker-compose.yml with N replicas.
///
/// - `replicas`: `[(replica_idx, ports_for_this_replica)]`. Each entry produces
///   one compose service. When `replicas.len() == 1`, the service key and
///   container name keep the legacy (no-suffix) form to preserve compatibility
///   with existing deployments.
/// - `remote`: when `true`, the service is deployed to a REMOTE node (agent).
///   The **base** `host_port:container_port` mapping binds to `0.0.0.0` (so the
///   core / its mesh peers can reach it), and the core's external project
///   networks (`pier-net` / custom) are NOT referenced — they don't exist on
///   the agent, so the compose uses its own default per-stack network. When
///   `false` (local main-server), bindings are `127.0.0.1` and the external
///   networks are attached. Independent of the per-port `public_port` flag,
///   which always adds a separate `0.0.0.0:{public}:{container}` line.
pub fn build_compose_yaml_scaled(
    item: &CatalogItem,
    service_id: &str,
    name: &str,
    env_vars: &HashMap<String, String>,
    replicas: &[ReplicaSlot],
    network_name: Option<&str>,
    remote: bool,
) -> String {
    let docker = match &item.docker {
        Some(d) => d,
        None => return String::new(),
    };

    let image = resolve_image(item, env_vars).unwrap_or_default();
    let net = network_name.unwrap_or("pier-net");
    let bind_addr = if remote { "0.0.0.0" } else { "127.0.0.1" };
    let single_replica = replicas.len() == 1;

    let cmd_entries: Vec<String> = docker
        .command
        .iter()
        .map(|c| yaml_quoted(&substitute(c, env_vars)))
        .collect();
    let entry_entries: Vec<String> = docker
        .entrypoint
        .iter()
        .map(|c| yaml_quoted(&substitute(c, env_vars)))
        .collect();

    let env_entries: Vec<_> = env_vars
        .iter()
        .filter(|(key, _)| {
            key.contains('.') || key.chars().next().is_some_and(|c| c.is_uppercase())
        })
        .collect();

    let mut yaml = String::from("services:\n");

    for (idx, ports) in replicas {
        let (svc_key, container_name) = if single_replica {
            (item.meta.id.clone(), format!("pier-{name}"))
        } else {
            (
                format!("{}_{}", item.meta.id, idx),
                format!("pier-{name}-{idx}"),
            )
        };

        yaml.push_str(&format!("  {svc_key}:\n"));
        yaml.push_str(&format!("    image: {image}\n"));
        yaml.push_str(&format!("    container_name: {container_name}\n"));

        if !entry_entries.is_empty() {
            yaml.push_str(&format!("    entrypoint: [{}]\n", entry_entries.join(", ")));
        }
        if !cmd_entries.is_empty() {
            yaml.push_str(&format!("    command: [{}]\n", cmd_entries.join(", ")));
        }

        if !docker.cap_add.is_empty() {
            yaml.push_str("    cap_add:\n");
            for cap in &docker.cap_add {
                yaml.push_str(&format!("      - {cap}\n"));
            }
        }
        if !docker.devices.is_empty() {
            yaml.push_str("    devices:\n");
            for dev in &docker.devices {
                yaml.push_str(&format!("      - {}\n", substitute(dev, env_vars)));
            }
        }
        if !docker.sysctls.is_empty() {
            yaml.push_str("    sysctls:\n");
            for sysctl in &docker.sysctls {
                yaml.push_str(&format!("      - {}\n", substitute(sysctl, env_vars)));
            }
        }
        if let Some(shm) = &docker.shm_size {
            yaml.push_str(&format!("    shm_size: {shm}\n"));
        }

        if !ports.is_empty() {
            yaml.push_str("    ports:\n");
            for (port_name, host, container, public) in ports {
                // Docker publishes TCP unless told otherwise, so a UDP port (the
                // WireGuard VPN port) needs the explicit `/udp` suffix, and a
                // `both` port gets one line per protocol. TCP stays suffix-free.
                let protocol = item
                    .ports
                    .get(port_name)
                    .map(|p| p.protocol.to_ascii_lowercase())
                    .unwrap_or_default();
                for proto in crate::db::ports::docker_protocols(&protocol) {
                    let suffix = if *proto == "tcp" { "" } else { "/udp" };
                    yaml.push_str(&format!(
                        "      - \"{bind_addr}:{host}:{container}{suffix}\"\n"
                    ));
                    // When the operator marked this port public, expose it on the
                    // requested public port on 0.0.0.0 directly via Docker — no
                    // Traefik TCP routing needed. Skip if it would duplicate the
                    // base binding (remote-server `0.0.0.0:host:container` with the
                    // same `public == host`).
                    if let Some(p) = public {
                        if !(remote && *p == *host) {
                            yaml.push_str(&format!(
                                "      - \"0.0.0.0:{p}:{container}{suffix}\"\n"
                            ));
                        }
                    }
                }
            }
        }

        if !env_entries.is_empty() {
            yaml.push_str("    environment:\n");
            for (key, val) in &env_entries {
                let val = if item.env.get(*key).is_some_and(|v| v.space_separated) {
                    yaml_quoted(&spaces_for_commas(val))
                } else {
                    yaml_quoted(val)
                };
                yaml.push_str(&format!("      {key}: {val}\n"));
            }
        }

        if !item.volumes.is_empty() {
            yaml.push_str("    volumes:\n");
            for (vol_name, vol) in &item.volumes {
                yaml.push_str(&format!("      - {vol_name}:{}\n", vol.mount));
            }
        }

        if let Some(hc) = &item.healthcheck {
            yaml.push_str("    healthcheck:\n");
            // Substitute like every other emitted field. Without this a
            // `{{PASSWORD}}` in a healthcheck reached the compose file
            // verbatim, and redis-cli exits 0 even when the server rejects the
            // auth — so the container reported healthy while refusing every
            // request.
            let test: Vec<String> = hc.test.iter().map(|t| substitute(t, env_vars)).collect();
            let test_str = serde_json::to_string(&test).unwrap_or_default();
            yaml.push_str(&format!("      test: {test_str}\n"));
            yaml.push_str(&format!("      interval: {}\n", hc.interval));
            yaml.push_str(&format!("      timeout: {}\n", hc.timeout));
            yaml.push_str(&format!("      retries: {}\n", hc.retries));
            if let Some(sp) = &hc.start_period {
                yaml.push_str(&format!("      start_period: {sp}\n"));
            }
        }

        yaml.push_str("    restart: unless-stopped\n");
        yaml.push_str("    labels:\n");
        yaml.push_str(&format!("      pier.service.id: \"{service_id}\"\n"));
        yaml.push_str(&format!("      pier.catalog.id: \"{}\"\n", item.meta.id));
        yaml.push_str(&format!("      pier.replica.idx: \"{idx}\"\n"));

        if remote {
            // Remote: attach the agent's own `pier-net` (created by the
            // installer) so the agent's Traefik reaches this service by
            // container DNS — not the core's project networks (absent there).
            yaml.push_str("    networks:\n      - pier-net\n");
        } else {
            yaml.push_str("    networks:\n");
            yaml.push_str(&format!("      - {net}\n"));
            if net != "pier-net" {
                yaml.push_str("      - pier-net\n");
            }
        }
    }

    if !item.volumes.is_empty() {
        yaml.push_str("volumes:\n");
        for vol_name in item.volumes.keys() {
            yaml.push_str(&format!("  {vol_name}:\n"));
        }
    }

    if remote {
        yaml.push_str("networks:\n  pier-net:\n    external: true\n");
    } else {
        yaml.push_str("networks:\n");
        yaml.push_str(&format!("  {net}:\n"));
        yaml.push_str("    external: true\n");
        if net != "pier-net" {
            yaml.push_str("  pier-net:\n");
            yaml.push_str("    external: true\n");
        }
    }

    yaml
}

/// Build docker-compose.yml from a compose template (multi-container).
/// Templates put free-form values in double quotes, so they are escaped for that.
pub fn build_from_template(template: &str, vars: &HashMap<String, String>) -> String {
    let escaped = vars
        .iter()
        .map(|(key, value)| {
            let quoted = yaml_quoted(value);
            (key.clone(), quoted[1..quoted.len() - 1].to_string())
        })
        .collect();
    substitute(template, &escaped)
}

#[cfg(test)]
mod compose_builder_tests {
    use super::*;

    /// No `{{placeholder}}` may survive into a generated compose file.
    ///
    /// The redis and valkey healthcheck shipped `{{REDIS_PASSWORD}}` verbatim
    /// for as long as the emitter forgot to substitute that one field, and
    /// nothing caught it: the container still reported healthy, because
    /// redis-cli exits 0 even when the server rejects the credentials. This
    /// renders every catalog template and fails on any leftover, so the next
    /// field someone forgets is caught at build time rather than in production.
    /// Template forms show `[ui.fields.*]` in the order the TOML file lists
    /// them; toml only keeps that order with its `preserve_order` feature.
    #[test]
    fn ui_fields_keep_file_order() {
        let ui: UiConfig = toml::from_str(
            r#"
[fields.zeta]
type = "text"
label = "Zeta"

[fields.alpha]
type = "text"
label = "Alpha"
"#,
        )
        .unwrap();
        let keys: Vec<&str> = ui.fields.keys().map(String::as_str).collect();
        assert_eq!(keys, ["zeta", "alpha"]);
    }

    #[test]
    fn no_template_leaks_placeholders_into_compose() {
        let mut leaks: Vec<String> = Vec::new();

        for it in load_catalog() {
            if it.docker.is_none() {
                continue; // [compose] templates are raw YAML, substituted wholesale
            }
            // Give every declared variable a value, the way a real deploy does.
            let mut vars: HashMap<String, String> = HashMap::new();
            vars.insert("name".into(), "svc".into());
            vars.insert("password".into(), "s3cret".into());
            vars.insert(
                "version".into(),
                it.versions
                    .as_ref()
                    .map(|v| v.default.clone())
                    .unwrap_or_else(|| "latest".into()),
            );
            // Wizard field values land in the same map at deploy time — the
            // generic docker-image template takes its image from one — so the
            // test has to seed them too or it flags its own blind spot.
            if let Some(ui) = &it.ui {
                for (key, field) in &ui.fields {
                    vars.insert(key.clone(), "value".into());
                    if let Some(target) = &field.maps_to {
                        vars.insert(target.clone(), "value".into());
                    }
                }
            }
            for (key, ev) in &it.env {
                let val = ev
                    .default
                    .clone()
                    .map(|d| substitute(&d, &vars))
                    .unwrap_or_else(|| "value".into());
                vars.insert(key.clone(), val);
            }

            let ports: Vec<ReplicaPortMapping> = it
                .ports
                .iter()
                .map(|(n, p)| (n.clone(), 10000, p.internal, None))
                .collect();
            let yaml = build_compose_yaml(&it, "svc-1", "svc", &vars, &ports, Some("pier-net"));

            for line in yaml.lines() {
                if line.contains("{{") {
                    leaks.push(format!("{}: {}", it.meta.id, line.trim()));
                }
            }
        }

        assert!(
            leaks.is_empty(),
            "unsubstituted placeholders reached the compose file:
{}",
            leaks.join(
                "
"
            )
        );
    }

    #[test]
    fn env_initial_value_generates_only_without_default() {
        let vars: HashMap<String, String> = [("name".to_string(), "svc".to_string())].into();
        let env = |default: Option<&str>, generate: Option<usize>| EnvVar {
            default: default.map(str::to_string),
            description: None,
            secret: true,
            generate,
            space_separated: false,
        };

        let key = env(None, Some(64)).initial_value(&vars);
        assert_eq!(key.len(), 64);
        assert!(key.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(key, env(None, Some(64)).initial_value(&vars));

        // A default wins over `generate`, and still has its vars substituted.
        assert_eq!(
            env(Some("db-{{name}}"), Some(64)).initial_value(&vars),
            "db-svc"
        );
        assert_eq!(env(None, None).initial_value(&vars), "");
    }

    /// Every `type = "database"` field must say what it links to, and offer
    /// only versions the `postgresql` template can actually deploy.
    #[test]
    fn database_fields_are_complete() {
        let catalog = load_catalog();
        let pg_versions = catalog
            .iter()
            .find(|i| i.meta.id == "postgresql")
            .and_then(|i| i.versions.as_ref())
            .map(|v| v.available.clone())
            .expect("postgresql template");
        let mut seen = 0;
        for it in &catalog {
            let Some(ui) = &it.ui else { continue };
            for (key, f) in ui.fields.iter().filter(|(_, f)| f.field_type == "database") {
                seen += 1;
                let id = &it.meta.id;
                assert!(!f.engines.is_empty(), "{id}.{key}: engines empty");
                assert!(f.maps_to.is_some(), "{id}.{key}: maps_to missing");
                for v in &f.new_versions {
                    assert!(pg_versions.contains(v), "{id}.{key}: unknown version {v}");
                }
            }
        }
        assert!(seen > 0, "no template uses a database field");
    }

    fn item(id: &str) -> CatalogItem {
        load_catalog()
            .into_iter()
            .find(|i| i.meta.id == id)
            .unwrap_or_else(|| panic!("catalog template `{id}` missing or failed to parse"))
    }

    fn yaml_for(it: &CatalogItem, container_port: u16) -> String {
        build_compose_yaml(
            it,
            "svc-1",
            "workspace",
            &HashMap::new(),
            &[("primary".to_string(), 10001, container_port, None)],
            Some("pier-net"),
        )
    }

    /// KasmVNC images crash on Docker's 64 MB `/dev/shm` default, so the
    /// template must carry `shm_size` all the way into the compose file.
    #[test]
    fn kasm_templates_emit_shm_size_and_https_scheme() {
        for (id, shm) in [("kasm-chrome", "512m"), ("kasm-desktop", "1g")] {
            let it = item(id);
            assert_eq!(
                it.ports["primary"].scheme, "https",
                "{id}: KasmVNC serves HTTPS on 6901"
            );
            assert_eq!(it.ports["primary"].internal, 6901, "{id}");
            let yaml = yaml_for(&it, 6901);
            assert!(
                yaml.contains(&format!("    shm_size: {shm}\n")),
                "{id}: yaml = {yaml}"
            );
            assert!(yaml.contains("127.0.0.1:10001:6901"), "{id}: yaml = {yaml}");
        }
    }

    /// Templates that don't set `shm_size` must render byte-identically to
    /// before the field existed, and default to the `http` scheme.
    #[test]
    fn templates_without_shm_size_are_unchanged() {
        let it = item("portainer");
        assert_eq!(it.ports["primary"].scheme, "http");
        let yaml = yaml_for(&it, 9443);
        assert!(!yaml.contains("shm_size"), "yaml = {yaml}");
    }

    fn yaml_with_version(it: &CatalogItem, version: &str) -> String {
        let vars = HashMap::from([("version".to_string(), version.to_string())]);
        build_compose_yaml(
            it,
            "svc-1",
            "db",
            &vars,
            &[("primary".to_string(), 10001, 5432, None)],
            Some("pier-net"),
        )
    }

    /// Quotes and backslashes in a value must not break the compose file:
    /// `did not find expected key` instead of a deploy.
    #[test]
    fn values_with_quotes_are_escaped() {
        let vars = HashMap::from([(
            "CENTRIFUGO_CLIENT_ALLOWED_ORIGINS".to_string(),
            r#"["https://a.example"] \d"#.to_string(),
        )]);
        let ports = [("primary".to_string(), 10001, 8000, None)];
        let yaml = build_compose_yaml(&item("centrifugo"), "svc-1", "c", &vars, &ports, None);
        assert!(
            yaml.contains(r#"CENTRIFUGO_CLIENT_ALLOWED_ORIGINS: "[\"https://a.example\"] \\d""#),
            "yaml = {yaml}"
        );

        let vars = HashMap::from([("REDIS_PASSWORD".to_string(), r#"a"b"#.to_string())]);
        let yaml = build_compose_yaml(&item("redis"), "svc-1", "r", &vars, &[], None);
        assert!(
            yaml.contains(r#"command: ["redis-server", "--requirepass", "a\"b"]"#),
            "yaml = {yaml}"
        );

        let vars = HashMap::from([("key".to_string(), r#"a"b"#.to_string())]);
        assert_eq!(
            build_from_template(r#"KEY: "{{key}}""#, &vars),
            r#"KEY: "a\"b""#
        );
    }

    /// Centrifugo splits its origins on spaces only: with commas it starts, but
    /// answers 403 to every origin except the last. Other values keep commas.
    #[test]
    fn origins_may_be_separated_by_commas() {
        let origins = |list: &str| {
            let vars = HashMap::from([
                (
                    "CENTRIFUGO_CLIENT_ALLOWED_ORIGINS".to_string(),
                    list.to_string(),
                ),
                ("CENTRIFUGO_ADMIN_PASSWORD".to_string(), "a, b".to_string()),
            ]);
            build_compose_yaml(&item("centrifugo"), "svc-1", "c", &vars, &[], None)
        };
        let expected =
            r#"CENTRIFUGO_CLIENT_ALLOWED_ORIGINS: "https://a.example https://b.example""#;
        for list in [
            "https://a.example, https://b.example",
            "https://a.example,https://b.example,",
            "https://a.example https://b.example",
        ] {
            let yaml = origins(list);
            assert!(yaml.contains(expected), "{list}: {yaml}");
            assert!(
                yaml.contains(r#"CENTRIFUGO_ADMIN_PASSWORD: "a, b""#),
                "{yaml}"
            );
        }
        assert!(origins("*").contains(r#"CENTRIFUGO_CLIENT_ALLOWED_ORIGINS: "*""#));
    }

    /// UDP ports must be published as UDP — without `/udp` Docker maps TCP and
    /// the WireGuard port is unreachable. TCP ports stay suffix-free.
    #[test]
    fn udp_ports_are_published_as_udp() {
        let it = item("amneziawg");
        let yaml = build_compose_yaml(
            &it,
            "svc-1",
            "vpn",
            &HashMap::new(),
            &[
                ("vpn".to_string(), 51820, 51820, Some(51820)),
                ("web".to_string(), 51821, 51821, None),
            ],
            Some("pier-net"),
        );
        assert!(
            yaml.contains("\"127.0.0.1:51820:51820/udp\""),
            "yaml = {yaml}"
        );
        assert!(
            yaml.contains("\"0.0.0.0:51820:51820/udp\""),
            "yaml = {yaml}"
        );
        assert!(
            yaml.contains("\"127.0.0.1:51821:51821\"\n"),
            "yaml = {yaml}"
        );
    }

    /// postgres `latest` now means 19; the "latest" option must keep deploying
    /// 18 so an existing cluster is not started on a newer major. Options without
    /// an alias render their tag unchanged.
    #[test]
    fn version_alias_pins_postgres_latest_to_18() {
        let it = item("postgresql");
        assert!(yaml_with_version(&it, "latest").contains("    image: postgres:18\n"));
        assert!(yaml_with_version(&it, "19-alpine").contains("    image: postgres:19-alpine\n"));
        assert!(yaml_with_version(&it, "18-alpine").contains("    image: postgres:18-alpine\n"));
    }

    /// A whole-image alias swaps the repository: the pgvector options deploy
    /// `pgvector/pgvector` while the service stays a PostgreSQL service.
    #[test]
    fn version_alias_can_name_a_whole_image() {
        let it = item("postgresql");
        assert!(yaml_with_version(&it, "18-pgvector")
            .contains("    image: pgvector/pgvector:1.0.0-pg18-trixie\n"));
        assert!(yaml_with_version(&it, "19-pgvector")
            .contains("    image: pgvector/pgvector:1.0.0-pg19-trixie\n"));
        let vars = HashMap::from([("version".to_string(), "18-pgvector".to_string())]);
        assert_eq!(
            resolve_image(&it, &vars).as_deref(),
            Some("pgvector/pgvector:1.0.0-pg18-trixie")
        );
    }
}
