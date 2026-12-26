use std::collections::{HashMap, HashSet};

use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;

use crate::auth::middleware::AuthUser;
use crate::auth::rbac::{enforce_project_role, enforce_resource_role, GlobalRole, ProjectRole};
use crate::catalog;
use crate::catalog::cluster as cluster_gen;
use crate::db::ports;
use crate::deploy::git_ref;
use crate::docker;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;

use super::domains;
use super::security::{self, DeleteRequest};

/// Undo the freshly-inserted `services` row when port allocation fails.
///
/// Every create path inserts the row a few statements before it picks ports,
/// with no transaction around the pair. So an allocation that bails — a port
/// held by something outside Pier, an operator asking for one that is taken, an
/// exhausted pool — used to leave an un-deployable row parked at `deploying`
/// that the operator had to go and delete by hand. The request failed; nothing
/// should survive it.
fn abort_create(db: &rusqlite::Connection, service_id: &str, e: anyhow::Error) -> AppError {
    let _ = db.execute("DELETE FROM services WHERE id = ?1", [service_id]);
    AppError::BadRequest(e.to_string())
}

/// Resolve which Docker network a new service should join.
///
/// Returns the `networks` row id — for `services.network_id`, which the
/// boot-time reconciler reads to decide what a container is *supposed* to be
/// attached to — and the Docker network name for the compose file. Falls back
/// to `pier-net` for the name so a compose file is always emittable: Traefik
/// lives there, and a service Traefik cannot resolve serves 502.
///
/// Mirrors what `create` does inline for catalog services. The generated
/// Dockerfile and git compose files did neither, so the wizard's Network
/// choice was read from the form and dropped.
fn resolve_network(state: &SharedState, requested: Option<&str>) -> (Option<String>, String) {
    let network_id = requested
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            state.db.lock().ok().and_then(|db| {
                db.query_row(
                    "SELECT id FROM networks WHERE is_default = 1 LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .ok()
            })
        });

    let network_name = network_id
        .as_ref()
        .and_then(|nid| {
            state.db.lock().ok().and_then(|db| {
                db.query_row("SELECT name FROM networks WHERE id = ?1", [nid], |row| {
                    row.get::<_, String>(0)
                })
                .ok()
            })
        })
        .unwrap_or_else(|| "pier-net".to_string());

    (network_id, network_name)
}

/// The `networks:` lines a generated compose file needs: the block that goes
/// under the service, and the top-level block declaring them external.
///
/// A container joins a network only when that network is listed under **its
/// own** `networks:` — declaring it at the top level attaches nothing. That is
/// exactly how services built from a Dockerfile or a git repo ended up alone on
/// their compose default network: Traefik, which lives on `pier-net`, could not
/// resolve them, so the auto-generated domain answered 502 until the next Pier
/// restart, when the boot reconciler attached the network after the fact.
fn compose_networks_blocks(net: &str) -> (String, String) {
    let mut service = format!("    networks:\n      - {net}\n");
    let mut top = format!("networks:\n  {net}:\n    external: true\n");
    if net != "pier-net" {
        service.push_str("      - pier-net\n");
        top.push_str("  pier-net:\n    external: true\n");
    }
    (service, top)
}

/// Resolve the host-port allocation range for a deploy.
///
/// If `project_id` is set and that project has a configured port range, use it.
/// Otherwise fall back to the global config range. All four deploy paths
/// (catalog/dockerfile/git/deferred-git) must route through this so the
/// project's declared range is honored consistently.
pub(crate) fn resolve_port_range(
    state: &crate::state::AppState,
    db: &rusqlite::Connection,
    project_id: Option<&str>,
) -> (u16, u16) {
    if let Some(pid) = project_id {
        let range = db.query_row(
            "SELECT port_range_start, port_range_end FROM projects WHERE id = ?1",
            [pid],
            |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?)),
        );
        if let Ok((Some(s), Some(e))) = range {
            return (s as u16, e as u16);
        }
    }
    (state.config.port_range_start, state.config.port_range_end)
}

/// Pick the best port for HTTP proxy from a list of allocated ports.
/// Prefers ports named "management", "http", "web", "ui"; falls back to first port.
fn pick_http_port(ports: &[crate::db::models::PortAllocation]) -> Option<i64> {
    ports
        .iter()
        .find(|p| {
            domains::WEB_PORT_KEYWORDS
                .iter()
                .any(|k| p.port_name.to_lowercase().contains(k))
        })
        .or(ports.first())
        .map(|p| p.container_port)
}

/// Try to auto-generate a service domain (sslip.io) after deploy.
/// Non-blocking: logs errors but does not fail the deploy.
async fn try_create_service_domain(state: &SharedState, service_id: &str, name: &str, port: i64) {
    match domains::create_service_domain(state, service_id, name, port as i32).await {
        Ok(domain) if !domain.is_empty() => {
            tracing::info!("Auto-generated domain for {name}: {domain}");
        }
        Ok(_) => {} // proxy disabled, no domain
        Err(e) => {
            tracing::warn!("Failed to auto-generate domain for {name}: {e}");
        }
    }
}

/// What the background deploy still has to do once the stack is up.
struct DeployFollowUp {
    name: String,
    is_database: bool,
    http_port: Option<i64>,
}

/// Run a catalog deploy in the background and own every terminal write.
///
/// The caller has already inserted the `services` row with `status =
/// 'deploying'` and persisted the compose YAML; from here nothing else will
/// move that row, so this task has to settle it on all paths — success,
/// failure and the stall timeout alike.
#[allow(clippy::too_many_arguments)]
fn spawn_catalog_deploy(
    state: &SharedState,
    conn: &crate::api::servers::AgentConn,
    service_id: &str,
    stack_name: &str,
    yaml: &str,
    auth: crate::docker::compose::ComposeAuth,
    follow_up: DeployFollowUp,
) {
    let state = state.clone();
    let conn = conn.clone();
    let service_id = service_id.to_string();
    let stack_name = stack_name.to_string();
    let yaml = yaml.to_string();

    tokio::spawn(async move {
        // Open the log row before the deploy so the Action History panel has
        // something to show for the whole pull instead of staying empty.
        let log_id = match state.db.lock() {
            Ok(db) => begin_deployment_log(&db, &service_id, "deploy"),
            Err(e) => {
                tracing::error!("Deploy for {}: DB lock failed: {e}", follow_up.name);
                return;
            }
        };

        // Mirror compose output into that row while it runs. Throttled: a pull
        // emits many lines a second and none of them needs its own round trip.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let pump_state = state.clone();
        let pump_log_id = log_id.clone();
        let pump = tokio::spawn(async move {
            let mut buf = String::new();
            let mut last_write = std::time::Instant::now();
            while let Some(line) = rx.recv().await {
                buf.push_str(&line);
                buf.push('\n');
                if last_write.elapsed() >= std::time::Duration::from_millis(1500) {
                    if let Ok(db) = pump_state.db.lock() {
                        append_deployment_log(&db, &pump_log_id, &buf);
                    }
                    last_write = std::time::Instant::now();
                }
            }
            buf
        });

        let deploy_result = deploy_to_target(
            &state,
            &conn,
            &service_id,
            &stack_name,
            &yaml,
            auth,
            Some(tx),
        )
        .await;

        // The sender is dropped inside deploy_to_target, so this settles
        // promptly and hands back everything that was streamed.
        let streamed = pump.await.unwrap_or_default();

        let status = if deploy_result.is_ok() {
            "running"
        } else {
            "failed"
        };
        let log_output = match &deploy_result {
            Ok(out) if !out.is_empty() => out.clone(),
            Ok(_) => streamed,
            Err(e) => format!("{e}"),
        };

        if let Ok(db) = state.db.lock() {
            // Guarded on the old value: an operator who pressed Stop or
            // Redeploy while this was running has already moved the row on,
            // and a late-arriving task must not stomp their action.
            let _ = db.execute(
                "UPDATE services SET status = ?1, updated_at = datetime('now')
                 WHERE id = ?2 AND status = 'deploying'",
                rusqlite::params![status, service_id],
            );
            finish_deployment_log(&db, &log_id, status, &log_output);
        }

        match deploy_result {
            Ok(_) => {
                // Put the container on pier-net before anything routes to it.
                // Traefik lives there; a domain pointed at a container it
                // cannot resolve answers 502.
                crate::proxy::reconcile_service_networks(&state, &service_id).await;
                // Auto-generate service domain (skip databases — no HTTP to
                // proxy). Remote services route to their OWN agent Traefik,
                // handled inside create_service_domain.
                if !follow_up.is_database {
                    if let Some(http_port) = follow_up.http_port {
                        try_create_service_domain(&state, &service_id, &follow_up.name, http_port)
                            .await;
                    }
                }
            }
            Err(e) => tracing::error!("Deploy failed for service {}: {e}", follow_up.name),
        }
    });
}
/// Run a cluster deploy — one stack per node — in the background.
///
/// Same contract as `spawn_catalog_deploy`: the caller has already inserted the
/// row at `status = 'deploying'` and persisted the combined compose, and this
/// task owns every terminal write from here. The only difference is the loop
/// over nodes, and that a single node failing marks the whole cluster failed —
/// which is what the inline version did.
fn spawn_cluster_deploy(
    state: &SharedState,
    deployments: Vec<(crate::api::servers::AgentConn, String)>,
    service_id: &str,
    stack_name: &str,
    follow_up: DeployFollowUp,
) {
    let state = state.clone();
    let service_id = service_id.to_string();
    let stack_name = stack_name.to_string();

    tokio::spawn(async move {
        let log_id = match state.db.lock() {
            Ok(db) => begin_deployment_log(&db, &service_id, "deploy"),
            Err(e) => {
                tracing::error!("Cluster deploy for {}: DB lock failed: {e}", follow_up.name);
                return;
            }
        };

        // One pump for the whole cluster; each line is tagged with the host it
        // came from, since several nodes pull at once and an untagged transcript
        // is unreadable.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let pump_state = state.clone();
        let pump_log_id = log_id.clone();
        let pump = tokio::spawn(async move {
            let mut buf = String::new();
            let mut last_write = std::time::Instant::now();
            while let Some(line) = rx.recv().await {
                buf.push_str(&line);
                buf.push('\n');
                if last_write.elapsed() >= std::time::Duration::from_millis(1500) {
                    if let Ok(db) = pump_state.db.lock() {
                        append_deployment_log(&db, &pump_log_id, &buf);
                    }
                    last_write = std::time::Instant::now();
                }
            }
            buf
        });

        let mut deploy_errors: Vec<String> = Vec::new();
        for (conn, yaml) in &deployments {
            let host = conn.host.clone();
            let (node_tx, mut node_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let tagged = tx.clone();
            let tag = tokio::spawn(async move {
                while let Some(line) = node_rx.recv().await {
                    let _ = tagged.send(format!("[{host}] {line}"));
                }
            });
            let result = deploy_to_target(
                &state,
                conn,
                &service_id,
                &stack_name,
                yaml,
                None,
                Some(node_tx),
            )
            .await;
            let _ = tag.await;
            if let Err(e) = result {
                deploy_errors.push(format!("{}: {e}", conn.host));
            }
        }
        drop(tx);
        let streamed = pump.await.unwrap_or_default();

        let status = if deploy_errors.is_empty() {
            "running"
        } else {
            "failed"
        };
        let log_output = if deploy_errors.is_empty() {
            if streamed.is_empty() {
                "cluster deployed".to_string()
            } else {
                streamed
            }
        } else {
            deploy_errors.join("; ")
        };

        if let Ok(db) = state.db.lock() {
            let _ = db.execute(
                "UPDATE services SET status = ?1, updated_at = datetime('now')
                 WHERE id = ?2 AND status = 'deploying'",
                rusqlite::params![status, service_id],
            );
            finish_deployment_log(&db, &log_id, status, &log_output);
        }

        if deploy_errors.is_empty() {
            crate::proxy::reconcile_service_networks(&state, &service_id).await;
            if !follow_up.is_database {
                if let Some(http_port) = follow_up.http_port {
                    try_create_service_domain(&state, &service_id, &follow_up.name, http_port)
                        .await;
                }
            }
        } else {
            tracing::error!(
                "Cluster deploy failed for service {}: {}",
                follow_up.name,
                deploy_errors.join("; ")
            );
        }
    });
}

/// Run a raw docker-compose deploy in the background.
///
/// Same contract as `spawn_catalog_deploy` — row already at `'deploying'` with
/// its YAML persisted, task owns every terminal write. This path skips the
/// auto-domain (a raw stack declares its own ports) but adds the port-range
/// audit, which needs `port_allocations` to be populated first.
fn spawn_compose_deploy(
    state: &SharedState,
    service_id: &str,
    stack_name: &str,
    yaml: &str,
    project_id: Option<String>,
    host_port: Option<u16>,
) {
    let state = state.clone();
    let service_id = service_id.to_string();
    let stack_name = stack_name.to_string();
    let yaml = yaml.to_string();

    tokio::spawn(async move {
        let log_id = match state.db.lock() {
            Ok(db) => begin_deployment_log(&db, &service_id, "deploy"),
            Err(e) => {
                tracing::error!("Compose deploy for {service_id}: DB lock failed: {e}");
                return;
            }
        };

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let pump_state = state.clone();
        let pump_log_id = log_id.clone();
        let pump = tokio::spawn(async move {
            let mut buf = String::new();
            let mut last_write = std::time::Instant::now();
            while let Some(line) = rx.recv().await {
                buf.push_str(&line);
                buf.push('\n');
                if last_write.elapsed() >= std::time::Duration::from_millis(1500) {
                    if let Ok(db) = pump_state.db.lock() {
                        append_deployment_log(&db, &pump_log_id, &buf);
                    }
                    last_write = std::time::Instant::now();
                }
            }
            buf
        });

        let deploy_result = crate::docker::deploy_service_stack_with_progress(
            &state,
            &service_id,
            &stack_name,
            &yaml,
            None,
            tx,
        )
        .await;
        let streamed = pump.await.unwrap_or_default();

        if deploy_result.is_ok() {
            // Record the real docker-compose container name (pier-{slug}-{svc}-1)
            // so the Logs tab resolves it instead of the bare project name.
            crate::deploy::persist_container_name(&state, &service_id, &stack_name).await;
            // Populate port_allocations / services.port from the compose `ports:`.
            // Without this the API/UI report null ports for docker-compose resources.
            crate::deploy::update_ports_from_compose(&state, &service_id, &yaml);
            // A compose without `ports:` says nothing about what it listens on;
            // the image does. Without this the service has no Ports card, no
            // internal address, and nothing to expose or route a domain to.
            // Publishing what we just handed out costs one more `up` — the
            // ports could not be known before the stack existed.
            if crate::deploy::allocate_ports_from_image(&state, &service_id, host_port).await {
                match crate::docker::deploy_service_stack(
                    &state,
                    &service_id,
                    &stack_name,
                    &yaml,
                    None,
                )
                .await
                {
                    Ok(_) => {
                        crate::deploy::persist_container_name(&state, &service_id, &stack_name)
                            .await;
                    }
                    Err(e) => {
                        tracing::warn!("Publishing image-derived ports for {service_id}: {e}");
                    }
                }
            }
            // The YAML here is the operator's, so Pier does not rewrite its
            // networks — it attaches afterwards instead, which is what puts a
            // raw compose stack within Traefik's reach on its first deploy
            // rather than after the next restart of Pier.
            crate::proxy::reconcile_service_networks(&state, &service_id).await;
        }

        let status = if deploy_result.is_ok() {
            "running"
        } else {
            "failed"
        };
        let log_output = match &deploy_result {
            Ok(out) if !out.is_empty() => out.clone(),
            Ok(_) => streamed,
            Err(e) => format!("{e}"),
        };

        let _ = with_db(&state, |db| {
            let _ = db.execute(
                "UPDATE services SET status = ?1, updated_at = datetime('now')
                 WHERE id = ?2 AND status = 'deploying'",
                rusqlite::params![status, service_id],
            );
            finish_deployment_log(db, &log_id, status, &log_output);

            // After port_sync has materialized actual host bindings into
            // port_allocations, surface a warning log entry for any host_port
            // that falls outside the project's declared range. We do NOT block
            // the deploy — explicit YAML is the user's intent. The warning gives
            // them a paper trail in the deployment logs UI.
            if status == "running" {
                let (range_start, range_end) =
                    resolve_port_range(&state, db, project_id.as_deref());
                let mut stmt = db.prepare(
                    "SELECT compose_service, host_port FROM port_allocations
                     WHERE service_id = ?1 AND (host_port < ?2 OR host_port > ?3)
                     ORDER BY host_port",
                )?;
                let offending: Vec<(Option<String>, i64)> = stmt
                    .query_map(
                        rusqlite::params![&service_id, range_start as i64, range_end as i64],
                        |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?)),
                    )?
                    .filter_map(|r| r.ok())
                    .collect();
                if !offending.is_empty() {
                    let summary = offending
                        .iter()
                        .map(|(svc, p)| match svc {
                            Some(s) => format!("{s}:{p}"),
                            None => p.to_string(),
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let msg = format!(
                        "Compose published host ports outside project range {range_start}-{range_end}: {summary}"
                    );
                    record_deployment_log(db, &service_id, "warning", "warning", &msg);
                }
            }
            Ok(())
        });

        if let Err(e) = deploy_result {
            tracing::error!("Compose deploy failed for service {service_id}: {e}");
        }
    });
}

/// Deploy a stack to the server identified by `conn`: locally on the core, or to
/// a remote agent over the pinned-TLS channel. For remote, mesh `extra_hosts`
/// are injected on the core first (the agent's deploy endpoint only runs
/// `docker compose up` on the YAML it receives). Returns the deploy stdout.
async fn deploy_to_target(
    state: &SharedState,
    conn: &crate::api::servers::AgentConn,
    service_id: &str,
    stack_name: &str,
    yaml: &str,
    auth: crate::docker::compose::ComposeAuth,
    progress: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> Result<String, AppError> {
    if conn.is_local {
        return match progress {
            Some(tx) => crate::docker::deploy_service_stack_with_progress(
                state, service_id, stack_name, yaml, auth, tx,
            )
            .await
            .map_err(AppError::Internal),
            None => crate::docker::deploy_service_stack(state, service_id, stack_name, yaml, auth)
                .await
                .map_err(AppError::Internal),
        };
    }
    // Remote agent: the agent doesn't inject mesh hosts, so do it here, then
    // POST the compose to the agent's deploy endpoint with the pinned client.
    let hosts = crate::deploy::mesh_hosts_for_inject(state);
    let yaml = crate::deploy::inject_mesh_extra_hosts_into_services(yaml, &hosts);
    let url = format!(
        "https://{}/api/v1/agent/deploy",
        crate::network::address::authority(&conn.host, conn.port)
    );
    let client = crate::network::agent_client::build_agent_client(
        conn.tls_fingerprint.as_deref(),
        std::time::Duration::from_secs(120),
    )
    .map_err(AppError::Internal)?;
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", conn.token))
        .json(&serde_json::json!({ "stack_name": stack_name, "compose_yaml": yaml }))
        .send()
        .await
        .map_err(|e| AppError::BadRequest(format!("agent {} unreachable: {e}", conn.host)))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(AppError::BadRequest(format!(
            "agent deploy failed ({status}): {body}"
        )));
    }
    let v: serde_json::Value = resp.json().await.unwrap_or_else(|_| serde_json::json!({}));
    Ok(v.get("stdout")
        .and_then(|s| s.as_str())
        .unwrap_or("deployed")
        .to_string())
}

#[derive(Deserialize)]
pub struct CreateResourceRequest {
    pub catalog_id: String,
    pub name: String,
    pub project_id: Option<String>,
    pub network_id: Option<String>,
    /// Target server ID (default: "local")
    pub server_id: Option<String>,
    #[serde(default)]
    pub config: HashMap<String, String>,
    /// Git source ID for GitHub App deploys
    pub source_id: Option<String>,
    /// "standalone" (default) or "cluster"
    pub deployment_mode: Option<String>,
    /// Number of nodes for cluster mode
    pub node_count: Option<usize>,
    /// Node-to-server distribution: [{"server_id": "srv-xxx"}, ...]
    #[serde(default)]
    pub node_distribution: Vec<NodeAssignment>,
    /// Operator-chosen host port for the primary port. `None` = auto: the
    /// allocator tries the standard port (= container_port) first, falls
    /// back to the pool if taken. Only honoured for single-port catalog
    /// templates (postgres, redis, etc.) — multi-port templates ignore it
    /// for now (per-port override is a future extension).
    #[serde(default)]
    pub host_port: Option<u16>,
}

#[derive(Deserialize, Clone)]
pub struct NodeAssignment {
    pub server_id: String,
}

#[derive(Deserialize)]
pub struct ScaleRequest {
    /// New total node count
    pub node_count: usize,
    /// Server ID for the new node (when scaling up)
    pub server_id: Option<String>,
}

#[derive(Deserialize, Clone)]
pub struct LoadBalanceSlot {
    pub server_id: String,
    pub replicas: i64,
    #[serde(default = "default_weight")]
    pub weight: i64,
}

fn default_weight() -> i64 {
    1
}

#[derive(Deserialize)]
pub struct LoadBalanceRequest {
    /// Strategy: "round-robin" (default), "weighted", or "sticky".
    #[serde(default)]
    pub strategy: Option<String>,
    /// Cookie name when strategy == "sticky".
    #[serde(default)]
    pub sticky_cookie: Option<String>,
    /// Explicit per-server placement. Takes precedence over `replicas`.
    #[serde(default)]
    pub distribution: Vec<LoadBalanceSlot>,
    /// Shortcut: total replicas on the service's current server. Used when
    /// `distribution` is empty.
    #[serde(default)]
    pub replicas: Option<i64>,
}

/// Helper: lock DB, run a closure, drop the guard.
fn with_db<F, R>(state: &SharedState, f: F) -> AppResult<R>
where
    F: FnOnce(&rusqlite::Connection) -> AppResult<R>,
{
    let db = state
        .db
        .lock()
        .map_err(|e| AppError::Internal(anyhow::anyhow!("DB lock: {e}")))?;
    f(&db)
}

/// Reject create when a service with the same (project_id, name) already exists.
/// Returns `AppError::ResourceNameConflict` carrying the existing service id so the UI
/// can offer "Open existing" / Retry instead of silently creating a duplicate row.
pub(crate) fn check_name_available(
    state: &SharedState,
    project_id: Option<&str>,
    name: &str,
) -> AppResult<()> {
    let pid = project_id.unwrap_or("").to_string();
    let name = name.to_string();
    let existing: Option<String> = with_db(state, |db| {
        Ok(db
            .query_row(
                "SELECT id FROM services WHERE COALESCE(project_id,'') = ?1 AND name = ?2 LIMIT 1",
                rusqlite::params![pid, name],
                |row| row.get::<_, String>(0),
            )
            .ok())
    })?;
    if let Some(existing_id) = existing {
        return Err(AppError::ResourceNameConflict { name, existing_id });
    }
    Ok(())
}

/// POST /api/v1/resources — create and deploy a resource from catalog.
pub async fn create(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Json(body): Json<CreateResourceRequest>,
) -> AppResult<Json<serde_json::Value>> {
    create_resource(state, user, body).await
}

/// The create handler as a plain call, boxed so it can recurse: a catalog
/// field of `type = "database"` may create its PostgreSQL service first
/// (see [`super::linked_db`]).
pub(crate) fn create_resource(
    state: SharedState,
    user: AuthUser,
    body: CreateResourceRequest,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<Json<serde_json::Value>>> + Send>>
{
    Box::pin(create_resource_inner(state, user, body))
}

async fn create_resource_inner(
    state: SharedState,
    user: AuthUser,
    body: CreateResourceRequest,
) -> AppResult<Json<serde_json::Value>> {
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.name_required",
        )));
    }
    if !crate::safe_path::is_safe_service_name(&name) {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.name_unsafe_chars",
        )));
    }
    // Project membership gate: if a project is supplied, the caller needs at
    // least Editor on it. Standalone resources (no project_id) remain admin-only.
    match body.project_id.as_deref() {
        Some(pid) => {
            let db = state
                .db
                .lock()
                .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
            enforce_project_role(&user, pid, ProjectRole::Editor, &db)?;
        }
        None => {
            if !user.is_peer && !user.global_role.at_least(GlobalRole::Admin) {
                return Err(AppError::Forbidden(crate::i18n::te(
                    "errors.resources.create_without_project_requires_admin",
                )));
            }
        }
    }

    // Block duplicates up-front: if a service with the same (project_id, name) already exists
    // (incl. failed/deploying), return 409 with the existing id so the UI can route the user
    // to Retry/Delete instead of silently creating a sibling row.
    check_name_available(&state, body.project_id.as_deref(), &name)?;

    let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));

    // Find catalog template
    let item = state
        .catalog
        .iter()
        .find(|i| i.meta.id == body.catalog_id)
        .ok_or_else(|| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.resources.catalog_template_not_found",
                &[("name", &body.catalog_id)],
            ))
        })?
        .clone();

    // ── Docker-compose (raw YAML) ────────────────────────────
    if body.catalog_id == "docker-compose" {
        return create_compose(&state, &body, &name, &stack_name, &item).await;
    }

    // ── Dockerfile build + deploy ────────────────────────────
    if body.catalog_id == "dockerfile" {
        return create_dockerfile(&state, &body, &name, &stack_name, &item).await;
    }

    // ── Git-based deploy (public repo) ────────────────────────
    if body.catalog_id == "git-public" {
        return create_git_deploy(&state, &body, &name, &stack_name, &item, false).await;
    }

    // ── Git-based deploy (private repo with deploy key) ───────
    if body.catalog_id == "git-private-key" {
        return create_git_deploy(&state, &body, &name, &stack_name, &item, true).await;
    }

    // ── Git-based deploy (GitHub App) ──────────────────────────
    if body.catalog_id == "git-github-app" {
        return create_git_deploy_from_source(&state, &body, &name, &stack_name, &item).await;
    }

    // ── Railpack auto-build (zero-config builder, public git) ──
    if body.catalog_id == "railpack" {
        return create_railpack_app(&state, &body, &name, &stack_name, &item).await;
    }

    // ── Standard catalog deploy ──────────────────────────────
    let service_id = uuid::Uuid::new_v4().to_string();

    // Build variables map
    let mut vars: HashMap<String, String> = HashMap::new();
    vars.insert("name".to_string(), name.clone());

    if let Some(versions) = &item.versions {
        let version = body
            .config
            .get("version")
            .cloned()
            .unwrap_or_else(|| versions.default.clone());
        vars.insert("version".to_string(), version);
    }

    // Generate passwords for auto_generate fields
    if let Some(ui) = &item.ui {
        for field in ui.fields.values() {
            if field.auto_generate {
                let password = body
                    .config
                    .get(&field.maps_to.clone().unwrap_or_default())
                    .cloned()
                    .filter(|p| !p.is_empty())
                    .unwrap_or_else(|| catalog::generate_password(24));
                vars.insert("password".to_string(), password.clone());
                if let Some(maps_to) = &field.maps_to {
                    vars.insert(maps_to.clone(), password);
                }
            }
        }
    }

    // Map user config to env vars
    if let Some(ui) = &item.ui {
        for (key, field) in &ui.fields {
            if let Some(maps_to) = &field.maps_to {
                if let Some(val) = body.config.get(key) {
                    if !val.is_empty() {
                        vars.insert(maps_to.clone(), val.clone());
                    }
                }
            }
        }
    }

    // Apply UI-field defaults so compose templates that reference a field by
    // its key (e.g. {{port}}, {{kibana_port}}, {{ssh_port}}) resolve even when
    // the operator did not override it. User-supplied non-empty values win;
    // auto_generate fields are handled above.
    if let Some(ui) = &item.ui {
        for (key, field) in &ui.fields {
            if field.auto_generate {
                continue;
            }
            let val = body
                .config
                .get(key)
                .filter(|v| !v.is_empty())
                .cloned()
                .or_else(|| field.default.clone());
            if let Some(v) = val {
                vars.entry(key.clone()).or_insert_with(|| v.clone());
                if let Some(maps_to) = &field.maps_to {
                    vars.entry(maps_to.clone()).or_insert(v);
                }
            }
        }
    }

    // Apply env defaults
    let env_defaults: Vec<(String, String)> = item
        .env
        .iter()
        .filter(|(k, _)| !vars.contains_key(*k))
        .map(|(k, v)| (k.clone(), v.initial_value(&vars)))
        .collect();
    for (k, v) in env_defaults {
        vars.insert(k, v);
    }

    // A `type = "database"` field: link the service to PostgreSQL. Runs before
    // anything is written for this service, so a refusal leaves nothing behind.
    let linked_db =
        super::linked_db::prepare(&state, &user, &body, &item, &name, &mut vars).await?;
    create_catalog_service(
        &state,
        &body,
        &item,
        &name,
        &stack_name,
        service_id,
        vars,
        linked_db,
    )
    .await
}

/// The standard catalog path after the template vars are settled: ports,
/// the `services` row, the compose file and the background deploy.
///
/// A failure also drops a database [`super::linked_db::prepare`] just made in
/// an existing PostgreSQL, so a refused create leaves nothing behind there.
#[allow(clippy::too_many_arguments)]
async fn create_catalog_service(
    state: &SharedState,
    body: &CreateResourceRequest,
    item: &catalog::CatalogItem,
    name: &str,
    stack_name: &str,
    service_id: String,
    vars: HashMap<String, String>,
    linked_db: Option<super::linked_db::LinkedDb>,
) -> AppResult<Json<serde_json::Value>> {
    let result =
        create_catalog_service_inner(state, body, item, name, stack_name, &service_id, vars).await;
    let deploy = match result {
        Ok(CatalogCreated::Done(resp)) => return Ok(resp),
        Ok(CatalogCreated::Deploy(deploy)) => *deploy,
        Err(e) => {
            if let Some(l) = linked_db.filter(|l| !l.pending) {
                super::databases::drop_pg_database(
                    state,
                    &l.pg_service_id,
                    &l.container,
                    &l.superuser,
                    &l.name,
                )
                .await;
            }
            return Err(e);
        }
    };

    match linked_db {
        // The new PostgreSQL is still starting: deploy once its database exists.
        Some(l) if l.pending => spawn_deploy_after_linked_db(
            state,
            l,
            &deploy.conn,
            &service_id,
            stack_name,
            &deploy.yaml,
            deploy.auth,
            deploy.follow_up,
        ),
        _ => spawn_catalog_deploy(
            state,
            &deploy.conn,
            &service_id,
            stack_name,
            &deploy.yaml,
            deploy.auth,
            deploy.follow_up,
        ),
    }
    Ok(deploy.response)
}

/// What [`create_catalog_service_inner`] leaves to its caller.
enum CatalogCreated {
    /// Fully handled (cluster deploys spawn their own task).
    Done(Json<serde_json::Value>),
    /// Row and compose are stored; the deploy still has to be started.
    Deploy(Box<PendingDeploy>),
}

/// A standalone deploy that is ready to be started.
struct PendingDeploy {
    conn: crate::api::servers::AgentConn,
    yaml: String,
    auth: crate::docker::compose::ComposeAuth,
    follow_up: DeployFollowUp,
    response: Json<serde_json::Value>,
}

/// Deploy a service whose new PostgreSQL ([`super::linked_db`]) is still
/// starting: wait for it, create the role and database, then hand over to the
/// normal background deploy. A failure settles the service as `failed` with
/// the reason in its Deployments tab; the PostgreSQL service stays.
#[allow(clippy::too_many_arguments)]
fn spawn_deploy_after_linked_db(
    state: &SharedState,
    linked: super::linked_db::LinkedDb,
    conn: &crate::api::servers::AgentConn,
    service_id: &str,
    stack_name: &str,
    yaml: &str,
    auth: crate::docker::compose::ComposeAuth,
    follow_up: DeployFollowUp,
) {
    let state = state.clone();
    let conn = conn.clone();
    let service_id = service_id.to_string();
    let stack_name = stack_name.to_string();
    let yaml = yaml.to_string();

    tokio::spawn(async move {
        let log_id = match state.db.lock() {
            Ok(db) => {
                let id = begin_deployment_log(&db, &service_id, "database");
                append_deployment_log(
                    &db,
                    &id,
                    &format!(
                        "Waiting for PostgreSQL {} to accept connections…",
                        linked.container
                    ),
                );
                id
            }
            Err(e) => {
                tracing::error!("Deploy for {}: DB lock failed: {e}", follow_up.name);
                return;
            }
        };

        match super::linked_db::wait_and_provision(&state, &linked).await {
            Ok(msg) => {
                if let Ok(db) = state.db.lock() {
                    finish_deployment_log(&db, &log_id, "success", &msg);
                }
                spawn_catalog_deploy(
                    &state,
                    &conn,
                    &service_id,
                    &stack_name,
                    &yaml,
                    auth,
                    follow_up,
                );
            }
            Err(msg) => {
                tracing::error!("Deploy for {}: {msg}", follow_up.name);
                if let Ok(db) = state.db.lock() {
                    let _ = db.execute(
                        "UPDATE services SET status = 'failed', updated_at = datetime('now')
                         WHERE id = ?1 AND status = 'deploying'",
                        [&service_id],
                    );
                    finish_deployment_log(&db, &log_id, "failed", &msg);
                }
            }
        }
    });
}

/// Ports, the `services` row and the compose file for a standard catalog
/// service. Unchanged from when it was inline in `create`, except that the
/// standalone deploy is returned to the caller instead of being spawned here.
#[allow(clippy::too_many_arguments)]
async fn create_catalog_service_inner(
    state: &SharedState,
    body: &CreateResourceRequest,
    item: &catalog::CatalogItem,
    name: &str,
    stack_name: &str,
    service_id: &str,
    mut vars: HashMap<String, String>,
) -> AppResult<CatalogCreated> {
    let state = state.clone();
    let (name, stack_name, service_id) = (
        name.to_string(),
        stack_name.to_string(),
        service_id.to_string(),
    );

    // Determine port pool — uses project's range if set, otherwise global.
    let (port_start, port_end) = with_db(&state, |db| {
        Ok(resolve_port_range(&state, db, body.project_id.as_deref()))
    })?;

    // `[compose]` templates publish the host ports of their form fields
    // ({{port}}, {{ssh_port}}, {{kibana_port}}) verbatim. Check them against
    // Pier's allocations and this host first: a taken default (3000 for
    // Grafana) moves to a free pool port instead of failing `docker compose
    // up`; a port the operator typed must be free. Nothing is recorded in
    // port_allocations, so these stacks publish exactly as before.
    if item.compose.is_some() {
        if let Some(ui) = &item.ui {
            let fields: Vec<(String, u16, bool)> = ui
                .fields
                .iter()
                .filter(|(key, f)| {
                    f.field_type == "number" && (key.as_str() == "port" || key.ends_with("_port"))
                })
                .filter_map(|(key, f)| {
                    let port = vars.get(key)?.trim().parse::<u16>().ok()?;
                    let explicit = body.config.get(key).is_some_and(|v| {
                        let v = v.trim();
                        !v.is_empty() && Some(v) != f.default.as_deref().map(str::trim)
                    });
                    Some((key.clone(), port, explicit))
                })
                .collect();
            if !fields.is_empty() {
                let wanted: Vec<(u16, bool)> = fields.iter().map(|(_, p, e)| (*p, *e)).collect();
                let picked = with_db(&state, |db| {
                    // Probe only when the stack lands on this host (same rule
                    // as the allocation below).
                    let target_is_local = body
                        .server_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_none_or(|sid| {
                            db.query_row("SELECT is_local FROM servers WHERE id = ?1", [sid], |r| {
                                r.get::<_, bool>(0)
                            })
                            .unwrap_or(true)
                        });
                    let probe = target_is_local.then_some(ports::HostProbe { exempt: &[] });
                    ports::pick_free_host_ports(db, &wanted, port_start, port_end, probe)
                        .map_err(|e| AppError::BadRequest(e.to_string()))
                })?;
                for ((key, requested, _), port) in fields.iter().zip(picked) {
                    if port != *requested {
                        tracing::info!(
                            "{}: host port {requested} for {key} is taken; using {port}",
                            body.catalog_id
                        );
                        vars.insert(key.clone(), port.to_string());
                    }
                }
            }
        }
    }

    // Allocate ports
    let port_specs: Vec<(String, u16)> = if body.catalog_id == "docker-image" {
        let container_port: u16 = body
            .config
            .get("port")
            .and_then(|p| p.parse().ok())
            .unwrap_or(80);
        vec![("primary".to_string(), container_port)]
    } else {
        item.ports
            .iter()
            .map(|(pname, p)| (pname.clone(), p.internal))
            .collect()
    };

    // Resolve network_id: use provided or fall back to default
    let network_id = body.network_id.clone().or_else(|| {
        state.db.lock().ok().and_then(|db| {
            db.query_row(
                "SELECT id FROM networks WHERE is_default = 1 LIMIT 1",
                [],
                |row| row.get(0),
            )
            .ok()
        })
    });

    // Resolve network name for compose YAML
    let network_name: Option<String> = network_id.as_ref().and_then(|nid| {
        state.db.lock().ok().and_then(|db| {
            db.query_row("SELECT name FROM networks WHERE id = ?1", [nid], |row| {
                row.get(0)
            })
            .ok()
        })
    });

    let allocated_ports = with_db(&state, |db| {
        db.execute(
            "INSERT INTO services (id, project_id, network_id, server_id, name, service_type, status, catalog_id, category, env_json, image)
             VALUES (?1, ?2, ?3, ?4, ?5, 'compose', 'deploying', ?6, ?7, ?8, ?9)",
            rusqlite::params![
                service_id,
                body.project_id,
                network_id,
                body.server_id.as_deref().unwrap_or("local"),
                name,
                body.catalog_id,
                item.meta.category,
                crate::crypto::encrypt_env_json(&serde_json::to_string(&vars).unwrap_or_else(|_| "{}".into())),
                catalog::resolve_image(item, &vars),
            ],
        )?;
        // Catalog flow: honour body.host_port for single-port templates only.
        // Multi-port templates (RabbitMQ, Supabase) get auto-allocation across
        // every port; per-port override is a future extension.
        let host_port_overrides: Vec<Option<u16>> = if port_specs.len() == 1 {
            vec![body.host_port]
        } else {
            vec![None; port_specs.len()]
        };
        // Probe the host only when the stack lands here. A remote agent
        // publishes on its own machine, where this one's bindings say nothing.
        //
        // `servers.is_local` is the authority — the core's own row can carry
        // any id. An absent or unresolvable id means the default local core;
        // erring towards probing only risks skipping a locally-taken port.
        let target_is_local = body
            .server_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none_or(|sid| {
                db.query_row("SELECT is_local FROM servers WHERE id = ?1", [sid], |r| {
                    r.get::<_, bool>(0)
                })
                .unwrap_or(true)
            });
        let probe = if target_is_local {
            Some(ports::HostProbe { exempt: &[] })
        } else {
            None
        };
        let allocated = ports::allocate_ports(
            db,
            &service_id,
            &port_specs,
            port_start,
            port_end,
            &host_port_overrides,
            false,
            probe,
        )
        .map_err(|e| abort_create(db, &service_id, e))?;
        // allocate_ports records every port as TCP. Keep the template's UDP /
        // both ports (the AmneziaWG VPN port) as declared so public-port
        // recreates bind `/udp` and the domain router never targets UDP.
        for (pname, p) in &item.ports {
            let proto = p.protocol.to_ascii_lowercase();
            if proto == "udp" || proto == "both" {
                db.execute(
                    "UPDATE port_allocations SET protocol = ?3 WHERE service_id = ?1 AND port_name = ?2",
                    rusqlite::params![service_id, pname, proto],
                )?;
            }
        }
        Ok(allocated)
    })?;

    // Add allocated ports to vars. New services start with is_public=0, so
    // public_port slot stays None — `set_port_public` rebuilds the compose
    // YAML with the public mapping later if the operator toggles it on.
    let port_mappings: Vec<catalog::ReplicaPortMapping> = allocated_ports
        .iter()
        .map(|pa| {
            vars.insert(format!("port_{}", pa.port_name), pa.host_port.to_string());
            (
                pa.port_name.clone(),
                pa.host_port as u16,
                pa.container_port as u16,
                None,
            )
        })
        .collect();

    // Update service with first allocated port
    if let Some(first_port) = allocated_ports.first() {
        let hp = first_port.container_port;
        let sid = service_id.clone();
        with_db(&state, |db| {
            let _ = db.execute(
                "UPDATE services SET port = ?1 WHERE id = ?2",
                rusqlite::params![hp, sid],
            );
            Ok(())
        })?;
    }

    // ── Cluster deployment ───────────────────────────────────
    let is_cluster = body.deployment_mode.as_deref() == Some("cluster");

    if is_cluster {
        // Validate cluster config from catalog
        let cluster_cfg = item.cluster.as_ref().ok_or_else(|| {
            AppError::BadRequest(crate::i18n::te_args(
                "errors.resources.no_cluster_mode_support",
                &[("name", &body.catalog_id)],
            ))
        })?;

        let node_count = body.node_count.unwrap_or(cluster_cfg.default_nodes);
        if node_count < cluster_cfg.min_nodes || node_count > cluster_cfg.max_nodes {
            return Err(AppError::BadRequest(crate::i18n::te_args(
                "errors.resources.node_count_range",
                &[
                    ("min", &cluster_cfg.min_nodes.to_string()),
                    ("max", &cluster_cfg.max_nodes.to_string()),
                ],
            )));
        }

        // ── Resolve per-node server placement (default: local core) ──
        let node_servers: Vec<String> = (0..node_count)
            .map(|i| {
                body.node_distribution
                    .get(i)
                    .map(|n| n.server_id.trim().to_string())
                    .filter(|s| !s.is_empty() && s != "localhost")
                    .unwrap_or_else(|| "local".to_string())
            })
            .collect();
        let unique_servers: std::collections::BTreeSet<String> =
            node_servers.iter().cloned().collect();

        // Build (conn, per-server yaml) deployments + per-node cluster config.
        let mut deployments: Vec<(crate::api::servers::AgentConn, String)> = Vec::new();
        let mut cluster_nodes: Vec<serde_json::Value> = Vec::new();
        let combined_yaml: String;

        if unique_servers.len() <= 1 {
            // Single-server cluster: the existing monolithic compose (container
            // DNS, default compose network) deployed to that one server — local
            // (unchanged behaviour) OR a single remote agent.
            let target = node_servers
                .first()
                .cloned()
                .unwrap_or_else(|| "local".to_string());
            let conn = crate::api::servers::get_server_info(&state, &target)?;
            let yaml = cluster_gen::build_cluster_compose(&body.catalog_id, node_count, &vars)
                .map_err(|e| AppError::Internal(anyhow::anyhow!("Cluster compose: {e}")))?;
            combined_yaml = yaml.clone();
            for i in 0..node_count {
                cluster_nodes.push(serde_json::json!({
                    "index": i,
                    "role": if i == 0 { "primary" } else { "replica" },
                    "server_id": target,
                }));
            }
            deployments.push((conn, yaml));
        } else {
            // Multi-server distributed cluster: each node on its server, cross-
            // server replicas reach the primary at its mesh IP + published port.
            if !cluster_gen::cross_server_cluster_supported(&body.catalog_id) {
                return Err(AppError::BadRequest(format!(
                    "cross-server cluster distribution isn't supported for {} yet — \
                     place all nodes on a single server",
                    body.catalog_id
                )));
            }
            // Cassandra/Scylla peers find each other via seeds at a uniform
            // gossip port (7000), so two co-located nodes would collide on it.
            // Require a distinct server per node for these (returns a clear 400
            // instead of the builder's internal guard surfacing as a 500).
            if matches!(body.catalog_id.as_str(), "cassandra" | "scylladb")
                && unique_servers.len() < node_count
            {
                return Err(AppError::BadRequest(format!(
                    "{} cross-server clusters require one node per server (a uniform \
                     gossip port is shared across nodes); give each of the {node_count} \
                     nodes a distinct server",
                    body.catalog_id
                )));
            }
            // Resolve each target server's connection + active mesh IP.
            let mut conns: std::collections::HashMap<String, crate::api::servers::AgentConn> =
                std::collections::HashMap::new();
            let mut mesh_ips: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for sid in &unique_servers {
                let conn = crate::api::servers::get_server_info(&state, sid)?;
                let ip: Option<String> = {
                    let db = state
                        .db
                        .lock()
                        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
                    db.query_row(
                        "SELECT wp.assigned_ip FROM wireguard_peers wp
                         JOIN wireguard_config wc ON wc.id = 1
                         WHERE wp.server_id = ?1 AND wp.status = 'active' AND wc.enabled = 1",
                        [sid],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                };
                let ip = ip.ok_or_else(|| {
                    AppError::BadRequest(format!(
                        "server {sid} is not on an active WireGuard mesh — cross-server \
                         cluster replication requires the mesh up on every target server"
                    ))
                })?;
                conns.insert(sid.clone(), conn);
                mesh_ips.insert(sid.clone(), ip);
            }
            // Allocate published host ports. Most DBs need one per node; redis
            // needs a SECOND per node for its co-located Sentinel (26379).
            // node_cport is the node's real container port (recorded metadata);
            // the actual host port is always pool-allocated (pool_only below).
            let node_cport: u16 = match body.catalog_id.as_str() {
                "postgresql" => 5432,
                "mysql" | "mariadb" => 3306,
                "mongodb" => 27017,
                "redis" => 6379,
                "cassandra" | "scylladb" => 9042,
                _ => vars
                    .get("port")
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(5432),
            };
            let is_redis = body.catalog_id == "redis";
            let mut port_specs: Vec<(String, u16)> = (0..node_count)
                .map(|i| (format!("node{i}"), node_cport))
                .collect();
            if is_redis {
                for i in 0..node_count {
                    port_specs.push((format!("sentinel{i}"), 26379));
                }
            }
            let allocs = {
                let db = state
                    .db
                    .lock()
                    .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
                crate::db::ports::allocate_ports(
                    &db,
                    &service_id,
                    &port_specs,
                    LB_PORT_RANGE_START,
                    LB_PORT_RANGE_END,
                    &[],
                    true, // cluster nodes must land in the mesh firewall band
                    // No host probe: these ports are published on the *other*
                    // servers in the cluster. Probing this one would reject
                    // ports that are free on the target and accept taken ones.
                    None,
                )
                .map_err(|e| AppError::Internal(anyhow::anyhow!("allocate cluster ports: {e}")))?
            };
            // allocs are spec-ordered: [node0..node{N-1}, sentinel0..sentinel{N-1}].
            let plans: Vec<cluster_gen::ClusterNodePlan> = (0..node_count)
                .map(|i| cluster_gen::ClusterNodePlan {
                    index: i,
                    role: if i == 0 {
                        "primary".to_string()
                    } else {
                        "replica".to_string()
                    },
                    server_id: node_servers[i].clone(),
                    mesh_addr: mesh_ips.get(&node_servers[i]).cloned().unwrap_or_default(),
                    host_port: allocs.get(i).map(|a| a.host_port as u16).unwrap_or(0),
                    extra_port: if is_redis {
                        allocs.get(node_count + i).map(|a| a.host_port as u16)
                    } else {
                        None
                    },
                })
                .collect();
            for p in &plans {
                cluster_nodes.push(serde_json::json!({
                    "index": p.index,
                    "role": p.role,
                    "server_id": p.server_id,
                    "mesh_addr": p.mesh_addr,
                    "host_port": p.host_port,
                    "sentinel_port": p.extra_port,
                }));
            }
            let mut combined = String::new();
            for sid in &unique_servers {
                let yaml = cluster_gen::build_cluster_compose_for_server(
                    &body.catalog_id,
                    sid,
                    &plans,
                    &vars,
                )
                .map_err(|e| {
                    AppError::Internal(anyhow::anyhow!("cluster compose for {sid}: {e}"))
                })?;
                combined.push_str(&format!("# ---- server {sid} ----\n{yaml}\n"));
                deployments.push((conns.get(sid).cloned().expect("conn resolved above"), yaml));
            }
            combined_yaml = combined;
        }

        // Persist cluster config + combined compose.
        {
            let mut cluster_obj =
                serde_json::json!({ "node_count": node_count, "nodes": cluster_nodes });
            if body.catalog_id == "redis" {
                // Sentinel master-set name clients pass to `sentinel get-master-
                // addr-by-name`. Matches REDIS_MASTER_SET in build_redis_distributed.
                let rname = vars.get("name").map(|s| s.as_str()).unwrap_or("redis");
                cluster_obj["master_set"] = serde_json::Value::String(format!("pier-{rname}"));
            }
            let cluster_json = cluster_obj.to_string();
            let yaml_clone = combined_yaml.clone();
            let sid = service_id.clone();
            with_db(&state, |db| {
                let _ = db.execute(
                    "UPDATE services SET cluster_mode = 'cluster', cluster_config_json = ?1, compose_content = ?2 WHERE id = ?3",
                    rusqlite::params![cluster_json, yaml_clone, sid],
                );
                Ok(())
            })?;
        }

        // Hand the per-node deploys to a background task, for the same reason
        // the standalone path does: awaiting them here tied the pulls to the
        // HTTP request, and a client that walked away left the row at
        // 'deploying' with no terminal write ever reaching it.
        spawn_cluster_deploy(
            &state,
            deployments,
            &service_id,
            &stack_name,
            DeployFollowUp {
                name: name.clone(),
                is_database: item.meta.category == "database",
                http_port: pick_http_port(&allocated_ports),
            },
        );

        let ports_json: Vec<serde_json::Value> = allocated_ports
            .iter()
            .map(|pa| {
                serde_json::json!({
                    "name": pa.port_name,
                    "host": pa.host_port,
                    "container": pa.container_port,
                })
            })
            .collect();

        return Ok(CatalogCreated::Done(Json(serde_json::json!({
            "ok": true,
            "id": service_id,
            "name": name,
            "status": "deploying",
            "deployment_mode": "cluster",
            "node_count": node_count,
            "ports": ports_json,
        }))));
    }

    // ── Standard (standalone) compose YAML ─────────────────
    // Resolve the target server (default: local core). A remote agent gets a
    // remote-flavoured compose (0.0.0.0 bindings, no core-external networks)
    // deployed over the pinned channel via `deploy_to_target`.
    let target_conn = crate::api::servers::get_server_info(
        &state,
        body.server_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("local"),
    )?;
    let remote = !target_conn.is_local;
    let yaml = if let Some(compose) = &item.compose {
        catalog::build_from_template(&compose.template, &vars)
    } else if remote {
        catalog::build_compose_yaml_scaled(
            item,
            &service_id,
            &name,
            &vars,
            &[(1, port_mappings.clone())],
            network_name.as_deref(),
            true,
        )
    } else {
        catalog::build_compose_yaml(
            item,
            &service_id,
            &name,
            &vars,
            &port_mappings,
            network_name.as_deref(),
        )
    };

    // Resolve registry auth for this service's project (empty → None).
    let auth_map = state
        .db
        .lock()
        .ok()
        .and_then(|db| docker::auth::auth_map_for_service(&db, &service_id).ok())
        .unwrap_or_default();
    let deploy_auth = if auth_map.is_empty() {
        None
    } else {
        Some(auth_map)
    };

    // Persist the compose YAML now, not once the deploy succeeds.
    //
    // `restart` and `redeploy` both read `compose_content` and answer
    // `no_compose_content` when it is NULL, and the green Deploy button routes
    // to the git pipeline. Writing it only on success therefore left a service
    // whose first deploy did not land with no working action at all — the only
    // way out was to delete it. The YAML is fully known here.
    {
        let yaml_row = yaml.clone();
        let sid_row = service_id.clone();
        let _ = with_db(&state, |db| {
            db.execute(
                "UPDATE services SET compose_content = ?1 WHERE id = ?2",
                rusqlite::params![yaml_row, sid_row],
            )?;
            Ok(())
        });
    }

    // The caller hands the deploy to a background task instead of awaiting it.
    //
    // Awaiting tied the whole deploy — image pull included — to the lifetime of
    // this HTTP request. axum drops the handler future the moment the client
    // goes away, so closing the tab or a proxy timeout skipped every terminal
    // write and pinned the row at 'deploying' forever. The task now owns the
    // log row, the final status and the auto-domain, and the operator can walk
    // away mid-pull. Same shape as `create_railpack_app`.
    let follow_up = DeployFollowUp {
        name: name.clone(),
        is_database: item.meta.category == "database",
        http_port: pick_http_port(&allocated_ports),
    };

    // Build response
    let ports_json: Vec<serde_json::Value> = allocated_ports
        .iter()
        .map(|pa| {
            serde_json::json!({
                "name": pa.port_name,
                "host": pa.host_port,
                "container": pa.container_port,
            })
        })
        .collect();

    Ok(CatalogCreated::Deploy(Box::new(PendingDeploy {
        conn: target_conn,
        yaml,
        auth: deploy_auth,
        follow_up,
        response: Json(serde_json::json!({
            "ok": true,
            "id": service_id,
            "name": name,
            "status": "deploying",
            "ports": ports_json,
        })),
    })))
}

/// Deploy a raw docker-compose YAML.
async fn create_compose(
    state: &SharedState,
    body: &CreateResourceRequest,
    name: &str,
    stack_name: &str,
    item: &catalog::CatalogItem,
) -> AppResult<Json<serde_json::Value>> {
    let yaml = body.config.get("yaml").cloned().unwrap_or_default();
    if yaml.trim().is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.compose_yaml_required",
        )));
    }

    let service_id = uuid::Uuid::new_v4().to_string();

    // Inject Pier identity labels so container discovery (Logs tab, port-sync,
    // recreate, proxy) can correlate this stack's containers by
    // pier.service.id. Stored in compose_content so they survive redeploys.
    // Idempotent — a no-op if the user already declared them.
    let yaml = crate::deploy::inject_pier_labels(&yaml, &service_id, &body.catalog_id);

    // The wizard offers a Network for raw compose too; record it so the
    // reconciler knows which project network this service belongs on.
    let (network_id, _) = resolve_network(state, body.network_id.as_deref());

    // First `image:` in the file, so the Details card names something instead
    // of a dash. Multi-service stacks are summarised by their first image —
    // the compose itself stays the source of truth.
    let first_image: Option<String> = yaml
        .lines()
        .filter_map(|l| l.trim().strip_prefix("image:"))
        .map(|v| v.trim().trim_matches('"').trim_matches('\'').to_string())
        .find(|v| !v.is_empty());

    with_db(state, |db| {
        db.execute(
            "INSERT INTO services (id, project_id, network_id, name, service_type, compose_content, status, catalog_id, category, image)
             VALUES (?1, ?2, ?3, ?4, 'compose', ?5, 'deploying', ?6, ?7, ?8)",
            rusqlite::params![
                service_id,
                body.project_id,
                network_id,
                name,
                yaml,
                body.catalog_id,
                item.meta.category,
                first_image,
            ],
        )?;
        Ok(())
    })?;

    // Hand the deploy to a background task: the same client-disconnect problem
    // the catalog path had applies verbatim here.
    spawn_compose_deploy(
        state,
        &service_id,
        stack_name,
        &yaml,
        body.project_id.clone(),
        body.host_port,
    );

    Ok(Json(serde_json::json!({
        "ok": true,
        "id": service_id,
        "name": name,
        "status": "deploying",
    })))
}

/// Build from a Dockerfile and deploy via compose.
async fn create_dockerfile(
    state: &SharedState,
    body: &CreateResourceRequest,
    name: &str,
    stack_name: &str,
    item: &catalog::CatalogItem,
) -> AppResult<Json<serde_json::Value>> {
    let dockerfile_content = body.config.get("dockerfile").cloned().unwrap_or_default();
    if dockerfile_content.trim().is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.dockerfile_content_required",
        )));
    }

    let container_port: u16 = body
        .config
        .get("port")
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);

    let service_id = uuid::Uuid::new_v4().to_string();

    let (network_id, network_name) = resolve_network(state, body.network_id.as_deref());

    // Allocate a host port
    let allocated_ports = with_db(state, |db| {
        db.execute(
            "INSERT INTO services (id, project_id, network_id, name, service_type, status, catalog_id, category)
             VALUES (?1, ?2, ?3, ?4, 'compose', 'deploying', ?5, ?6)",
            rusqlite::params![
                service_id,
                body.project_id,
                network_id,
                name,
                body.catalog_id,
                item.meta.category,
            ],
        )?;
        let port_specs = vec![("primary".to_string(), container_port)];
        let (port_start, port_end) = resolve_port_range(state, db, body.project_id.as_deref());
        // Built and published on this host, so the port has to be free *here* —
        // not merely unclaimed in `port_allocations`. A BadRequest rather than
        // the anyhow default: a taken port is something the operator can act
        // on, and `Internal` would hide the reason behind "Internal error".
        ports::allocate_ports(
            db,
            &service_id,
            &port_specs,
            port_start,
            port_end,
            &[],
            false,
            Some(ports::HostProbe { exempt: &[] }),
        )
        .map_err(|e| abort_create(db, &service_id, e))
    })?;

    let host_port = allocated_ports
        .first()
        .map(|p| p.host_port as u16)
        .unwrap_or(container_port);

    // Update service with port
    let sid = service_id.clone();
    with_db(state, |db| {
        let _ = db.execute(
            "UPDATE services SET port = ?1 WHERE id = ?2",
            rusqlite::params![host_port as i64, sid],
        );
        Ok(())
    })?;

    // Build compose YAML that builds from Dockerfile.
    //
    // The port binds to loopback, like the catalog emitter and
    // `deploy::build::generate_compose_for_image`. Omitting the address
    // published on every interface, so a service built from a pasted
    // Dockerfile faced the internet whether or not the operator had switched
    // "Make it publicly available" on. The public binding comes from
    // `docker::recreate`, which rebuilds the container's bindings from
    // `port_allocations` when that switch is flipped.
    let (net_service, net_top) = compose_networks_blocks(&network_name);
    let yaml = format!(
        "services:\n\
         \x20 app:\n\
         \x20   build:\n\
         \x20     context: .\n\
         \x20     dockerfile: Dockerfile\n\
         \x20   container_name: {stack_name}\n\
         \x20   ports:\n\
         \x20     - \"127.0.0.1:{host_port}:{container_port}\"\n\
         \x20   restart: unless-stopped\n\
         {net_service}\
         \x20   labels:\n\
         \x20     pier.service.id: \"{service_id}\"\n\
         \x20     pier.catalog.id: \"dockerfile\"\n\
         {net_top}"
    );

    // Write Dockerfile to stack dir
    let stack_dir = state.config.data_dir.join("stacks").join(stack_name);
    tokio::fs::create_dir_all(&stack_dir)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Create stack dir: {e}")))?;
    tokio::fs::write(stack_dir.join("Dockerfile"), &dockerfile_content)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Write Dockerfile: {e}")))?;

    // Persist the compose YAML before deploying, not with the terminal status.
    //
    // Writing it in the same UPDATE as the final status meant an interrupted
    // deploy left `compose_content` NULL, and `restart`/`redeploy` answer
    // `no_compose_content` on a NULL — the service had no working action left.
    {
        let yaml_row = yaml.clone();
        let sid_row = service_id.clone();
        let _ = with_db(state, |db| {
            db.execute(
                "UPDATE services SET compose_content = ?1 WHERE id = ?2",
                rusqlite::params![yaml_row, sid_row],
            )?;
            Ok(())
        });
    }

    // Deploy in the background — a client that walks away mid-build must not
    // strand the row at 'deploying'.
    let local_conn = crate::api::servers::get_server_info(state, "local")?;
    spawn_catalog_deploy(
        state,
        &local_conn,
        &service_id,
        stack_name,
        &yaml,
        None,
        DeployFollowUp {
            name: name.to_string(),
            is_database: false,
            http_port: Some(container_port as i64),
        },
    );

    let ports_json: Vec<serde_json::Value> = allocated_ports
        .iter()
        .map(|pa| {
            serde_json::json!({
                "name": pa.port_name,
                "host": pa.host_port,
                "container": pa.container_port,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "ok": true,
        "id": service_id,
        "name": name,
        "status": "deploying",
        "ports": ports_json,
    })))
}

/// Clone a git repo and deploy via docker build.
async fn create_git_deploy(
    state: &SharedState,
    body: &CreateResourceRequest,
    name: &str,
    stack_name: &str,
    item: &catalog::CatalogItem,
    use_deploy_key: bool,
) -> AppResult<Json<serde_json::Value>> {
    let git_url = body.config.get("git_url").cloned().unwrap_or_default();
    if git_url.trim().is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.repository_url_required",
        )));
    }

    let branch = body
        .config
        .get("branch")
        .cloned()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "main".to_string());

    let build_path = body
        .config
        .get("build_path")
        .cloned()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "/Dockerfile".to_string());
    let compose_path = body
        .config
        .get("compose_path")
        .cloned()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "/docker-compose.yml".to_string());
    let build_pack = body
        .config
        .get("build_pack")
        .cloned()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "dockerfile".to_string());

    let container_port: u16 = body
        .config
        .get("port")
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);

    // Deferred path for non-Dockerfile build packs (compose / railpack).
    // Pipeline does the clone + build later; we just register the service.
    // For Deploy Key flows we persist the SSH key to disk first so
    // pipeline's clone_repo can find it via deploy_key_path_for.
    if build_pack != "dockerfile" {
        if use_deploy_key {
            let deploy_key = body.config.get("deploy_key").cloned().unwrap_or_default();
            if deploy_key.trim().is_empty() {
                return Err(AppError::BadRequest(crate::i18n::te(
                    "errors.resources.ssh_deploy_key_required",
                )));
            }
            let key_path = crate::deploy::deploy_key_file(&state.config.data_dir, stack_name);
            if let Some(dir) = key_path.parent() {
                tokio::fs::create_dir_all(dir)
                    .await
                    .map_err(|e| AppError::Internal(anyhow::anyhow!("Create stacks dir: {e}")))?;
            }
            tokio::fs::write(&key_path, &deploy_key)
                .await
                .map_err(|e| AppError::Internal(anyhow::anyhow!("Write deploy key: {e}")))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let perms = std::fs::Permissions::from_mode(0o600);
                std::fs::set_permissions(&key_path, perms)
                    .map_err(|e| AppError::Internal(anyhow::anyhow!("chmod deploy key: {e}")))?;
            }
        }
        return create_git_deploy_deferred(
            state,
            body,
            name,
            item,
            &git_url,
            &branch,
            &build_pack,
            &compose_path,
            container_port,
        )
        .await;
    }

    let service_id = uuid::Uuid::new_v4().to_string();

    let (network_id, network_name) = resolve_network(state, body.network_id.as_deref());

    // Allocate a host port
    let allocated_ports = with_db(state, |db| {
        db.execute(
            "INSERT INTO services (id, project_id, network_id, name, service_type, status, catalog_id, category, image)
             VALUES (?1, ?2, ?3, ?4, 'compose', 'deploying', ?5, ?6, ?7)",
            rusqlite::params![
                service_id,
                body.project_id,
                network_id,
                name,
                body.catalog_id,
                item.meta.category,
                format!("git: {}", git_url),
            ],
        )?;
        let port_specs = vec![("primary".to_string(), container_port)];
        let (port_start, port_end) = resolve_port_range(state, db, body.project_id.as_deref());
        // Built and published on this host, so the port has to be free *here* —
        // not merely unclaimed in `port_allocations`. A BadRequest rather than
        // the anyhow default: a taken port is something the operator can act
        // on, and `Internal` would hide the reason behind "Internal error".
        ports::allocate_ports(
            db,
            &service_id,
            &port_specs,
            port_start,
            port_end,
            &[],
            false,
            Some(ports::HostProbe { exempt: &[] }),
        )
        .map_err(|e| abort_create(db, &service_id, e))
    })?;

    let host_port = allocated_ports
        .first()
        .map(|p| p.host_port as u16)
        .unwrap_or(container_port);

    // Update service with port
    let sid = service_id.clone();
    with_db(state, |db| {
        let _ = db.execute(
            "UPDATE services SET port = ?1 WHERE id = ?2",
            rusqlite::params![host_port as i64, sid],
        );
        Ok(())
    })?;

    // Set up stack directory
    let stack_dir = state.config.data_dir.join("stacks").join(stack_name);
    tokio::fs::create_dir_all(&stack_dir)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Create stack dir: {e}")))?;

    let repo_dir = stack_dir.join("repo");

    // If using deploy key, write it and configure SSH
    if use_deploy_key {
        let deploy_key = body.config.get("deploy_key").cloned().unwrap_or_default();
        if deploy_key.trim().is_empty() {
            return Err(AppError::BadRequest(crate::i18n::te(
                "errors.resources.ssh_deploy_key_required",
            )));
        }

        let key_path = crate::deploy::deploy_key_file(&state.config.data_dir, stack_name);
        tokio::fs::write(&key_path, &deploy_key)
            .await
            .map_err(|e| AppError::Internal(anyhow::anyhow!("Write deploy key: {e}")))?;

        // chmod 600
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(&key_path, perms)
                .map_err(|e| AppError::Internal(anyhow::anyhow!("chmod deploy key: {e}")))?;
        }

        // Git clone with SSH key
        let key_path_str = key_path.to_string_lossy().to_string();
        let ssh_command = format!("ssh -i {} -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR", key_path_str);

        let clone_output = tokio::process::Command::new("git")
            .args(["clone", "--depth", "1", "--branch", &branch, "--", &git_url])
            .arg(repo_dir.to_string_lossy().as_ref())
            .env("GIT_SSH_COMMAND", &ssh_command)
            .current_dir(&stack_dir)
            .output()
            .await
            .map_err(|e| AppError::Internal(anyhow::anyhow!("Git clone: {e}")))?;

        if !clone_output.status.success() {
            let stderr = String::from_utf8_lossy(&clone_output.stderr);
            // Update status to failed
            let sid = service_id.clone();
            with_db(state, |db| {
                let _ = db.execute(
                    "UPDATE services SET status = 'failed', updated_at = datetime('now') WHERE id = ?1",
                    rusqlite::params![sid],
                );
                Ok(())
            })?;
            return Err(AppError::Internal(anyhow::anyhow!(
                "Git clone failed: {stderr}"
            )));
        }
    } else {
        // Public repo — simple git clone
        let clone_output = tokio::process::Command::new("git")
            .args(["clone", "--depth", "1", "--branch", &branch, "--", &git_url])
            .arg(repo_dir.to_string_lossy().as_ref())
            .current_dir(&stack_dir)
            .output()
            .await
            .map_err(|e| AppError::Internal(anyhow::anyhow!("Git clone: {e}")))?;

        if !clone_output.status.success() {
            let stderr = String::from_utf8_lossy(&clone_output.stderr);
            let sid = service_id.clone();
            with_db(state, |db| {
                let _ = db.execute(
                    "UPDATE services SET status = 'failed', updated_at = datetime('now') WHERE id = ?1",
                    rusqlite::params![sid],
                );
                Ok(())
            })?;
            return Err(AppError::Internal(anyhow::anyhow!(
                "Git clone failed: {stderr}"
            )));
        }
    }

    // Determine Dockerfile path relative to repo root
    let dockerfile_rel = build_path.trim_start_matches('/');
    let dockerfile_in_repo = if dockerfile_rel.is_empty() {
        "Dockerfile".to_string()
    } else {
        dockerfile_rel.to_string()
    };

    // Verify Dockerfile exists — and that the path stays inside the clone, as
    // its parent directory becomes the build context sent to Docker.
    let full_dockerfile_path =
        crate::safe_path::join_inside(&repo_dir, &repo_dir, &dockerfile_in_repo);
    if !full_dockerfile_path.as_ref().is_ok_and(|p| p.exists()) {
        let sid = service_id.clone();
        with_db(state, |db| {
            let _ = db.execute(
                "UPDATE services SET status = 'failed', updated_at = datetime('now') WHERE id = ?1",
                rusqlite::params![sid],
            );
            Ok(())
        })?;
        return Err(AppError::BadRequest(crate::i18n::te_args(
            "errors.resources.dockerfile_not_found_in_repo",
            &[("path", &dockerfile_in_repo)],
        )));
    }

    // Build context = directory containing the Dockerfile
    // e.g. "mainline/debian/Dockerfile" → context "./repo/mainline/debian", dockerfile "Dockerfile"
    let dockerfile_path = std::path::Path::new(&dockerfile_in_repo);
    let (build_context, dockerfile_name) = if let Some(parent) = dockerfile_path.parent() {
        let parent_str = parent.to_string_lossy();
        if parent_str.is_empty() || parent_str == "." {
            ("./repo".to_string(), dockerfile_in_repo.clone())
        } else {
            (
                format!("./repo/{}", parent_str.replace('\\', "/")),
                dockerfile_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
            )
        }
    } else {
        ("./repo".to_string(), dockerfile_in_repo.clone())
    };

    // Build compose YAML pointing to the cloned repo. Loopback binding and the
    // pier networks, for the same reasons as the Dockerfile path above; the
    // first redeploy regenerates this through
    // `deploy::build::generate_compose_for_image`, which already emits both.
    let (net_service, net_top) = compose_networks_blocks(&network_name);
    let yaml = format!(
        "services:\n\
         \x20 app:\n\
         \x20   build:\n\
         \x20     context: {build_context}\n\
         \x20     dockerfile: {dockerfile_name}\n\
         \x20   container_name: {stack_name}\n\
         \x20   ports:\n\
         \x20     - \"127.0.0.1:{host_port}:{container_port}\"\n\
         \x20   restart: unless-stopped\n\
         {net_service}\
         \x20   labels:\n\
         \x20     pier.service.id: \"{service_id}\"\n\
         \x20     pier.catalog.id: \"{catalog_id}\"\n\
         {net_top}",
        catalog_id = body.catalog_id,
    );

    // Persist the compose YAML and the git coordinates before deploying.
    //
    // These describe the service, not the outcome of this attempt; writing them
    // alongside the terminal status left an interrupted deploy with NULL
    // `compose_content`, which `restart`/`redeploy` reject outright.
    {
        let env_data = serde_json::json!({
            "GIT_URL": git_url,
            "GIT_BRANCH": branch,
            "DOCKERFILE_PATH": build_path,
        });
        let env_json_stored = crate::crypto::encrypt_env_json(&env_data.to_string());
        let yaml_row = yaml.clone();
        let sid_row = service_id.clone();
        let _ = with_db(state, |db| {
            db.execute(
                "UPDATE services SET compose_content = ?1, env_json = ?2 WHERE id = ?3",
                rusqlite::params![yaml_row, env_json_stored, sid_row],
            )?;
            Ok(())
        });
        // The git coordinates make this a pipeline service, so push, redeploy
        // and scaling clone fresh code instead of rebuilding this first clone.
        // The pipeline builds `Dockerfile` from `root_path`, so only a file of
        // that name maps onto it; any other name keeps the one-off build.
        if dockerfile_name == "Dockerfile" {
            let root_path = std::path::Path::new(&dockerfile_in_repo)
                .parent()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .filter(|p| !p.is_empty() && p != ".");
            let (url_row, branch_row, sid_row) =
                (git_url.clone(), branch.clone(), service_id.clone());
            let _ = with_db(state, |db| {
                db.execute(
                    "UPDATE services SET git_repo_url = ?1, git_branch = ?2,
                        build_strategy = 'dockerfile', root_path = ?3 WHERE id = ?4",
                    rusqlite::params![url_row, branch_row, root_path, sid_row],
                )?;
                Ok(())
            });
        }
    }

    // Deploy in the background — the image build can run for minutes and must
    // not die with the HTTP request that started it.
    let local_conn = crate::api::servers::get_server_info(state, "local")?;
    spawn_catalog_deploy(
        state,
        &local_conn,
        &service_id,
        stack_name,
        &yaml,
        None,
        DeployFollowUp {
            name: name.to_string(),
            is_database: false,
            http_port: pick_http_port(&allocated_ports),
        },
    );

    let ports_json: Vec<serde_json::Value> = allocated_ports
        .iter()
        .map(|pa| {
            serde_json::json!({
                "name": pa.port_name,
                "host": pa.host_port,
                "container": pa.container_port,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "ok": true,
        "id": service_id,
        "name": name,
        "status": "deploying",
        "ports": ports_json,
    })))
}

/// Public Repository or Deploy Key + non-Dockerfile build pack
/// (docker-compose / railpack). Registers the service with status='created'
/// so the deferred deploy pipeline owns the clone + build. Mirrors
/// `create_git_deploy_from_source` but without the GitHub App source/token
/// plumbing — for Deploy Key flows, the caller is responsible for
/// persisting the SSH key to disk before delegating here so pipeline's
/// `clone_repo` can pick it up via `deploy_key_path_for`.
#[allow(clippy::too_many_arguments)]
async fn create_git_deploy_deferred(
    state: &SharedState,
    body: &CreateResourceRequest,
    name: &str,
    item: &catalog::CatalogItem,
    git_url: &str,
    branch: &str,
    build_pack: &str,
    compose_path: &str,
    container_port: u16,
) -> AppResult<Json<serde_json::Value>> {
    let build_strategy = match build_pack {
        "docker-compose" => "docker-compose",
        "railpack" => "railpack",
        _ => "dockerfile",
    };

    let service_id = uuid::Uuid::new_v4().to_string();

    let network_id = body.network_id.clone().or_else(|| {
        state.db.lock().ok().and_then(|db| {
            db.query_row(
                "SELECT id FROM networks WHERE is_default = 1 LIMIT 1",
                [],
                |row| row.get(0),
            )
            .ok()
        })
    });

    let allocated_ports = with_db(state, |db| {
        db.execute(
            "INSERT INTO services (id, project_id, network_id, name, service_type, status, catalog_id, category,
                image, git_repo_url, git_branch, build_strategy, compose_path)
             VALUES (?1, ?2, ?3, ?4, 'compose', 'created', ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                service_id,
                body.project_id,
                network_id,
                name,
                body.catalog_id,
                item.meta.category,
                format!("git: {}", git_url),
                git_url,
                branch,
                build_strategy,
                compose_path,
            ],
        )?;
        // A compose stack states its own ports — in the file, or failing that
        // through what its images expose. The wizard hides the Port field for
        // this build pack precisely because there is nothing to ask; handing
        // out its default anyway wrote a row for a port nothing listens on,
        // and that row then blocked both sources from ever filling in the
        // real one.
        if build_strategy == "docker-compose" {
            return Ok(Vec::new());
        }
        let port_specs = vec![("primary".to_string(), container_port)];
        let (port_start, port_end) = resolve_port_range(state, db, body.project_id.as_deref());
        // Built and published on this host, so the port has to be free *here* —
        // not merely unclaimed in `port_allocations`. A BadRequest rather than
        // the anyhow default: a taken port is something the operator can act
        // on, and `Internal` would hide the reason behind "Internal error".
        ports::allocate_ports(
            db,
            &service_id,
            &port_specs,
            port_start,
            port_end,
            &[],
            false,
            Some(ports::HostProbe { exempt: &[] }),
        )
        .map_err(|e| abort_create(db, &service_id, e))
    })?;

    if let Some(first) = allocated_ports.first() {
        let host_port = first.host_port;
        let sid = service_id.clone();
        with_db(state, |db| {
            let _ = db.execute(
                "UPDATE services SET port = ?1 WHERE id = ?2",
                rusqlite::params![host_port, sid],
            );
            Ok(())
        })?;
    }

    let ports_json: Vec<serde_json::Value> = allocated_ports
        .iter()
        .map(|pa| {
            serde_json::json!({"name": pa.port_name, "host": pa.host_port, "container": pa.container_port})
        })
        .collect();

    tracing::info!(
        "Created deferred git resource '{name}' (build_pack={build_pack}, status=created)"
    );

    Ok(Json(serde_json::json!({
        "ok": true,
        "id": service_id,
        "name": name,
        "status": "created",
        "ports": ports_json,
    })))
}

/// Create a service from a repository of a git source: a GitHub App, or GitHub
/// or GitLab with an access token. The first deploy clones it with the
/// credentials of the source.
async fn create_git_deploy_from_source(
    state: &SharedState,
    body: &CreateResourceRequest,
    name: &str,
    _stack_name: &str,
    item: &catalog::CatalogItem,
) -> AppResult<Json<serde_json::Value>> {
    let source_id = body.source_id.as_deref().ok_or_else(|| {
        AppError::BadRequest(crate::i18n::te(
            "errors.resources.source_id_required_for_github_app",
        ))
    })?;

    let app_credentials = with_db(state, |db| {
        let (source_type, app_id, installation_id, private_key) = db
            .query_row(
                "SELECT source_type, app_id, installation_id, private_key FROM git_sources WHERE id = ?1",
                [source_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .map_err(|_| {
                AppError::NotFound(crate::i18n::te_args(
                    "errors.resources.github_app_source_not_found",
                    &[("source_id", source_id)],
                ))
            })?;
        if source_type != "github-app" {
            return Ok(None);
        }
        let app_id = app_id.ok_or_else(|| {
            AppError::BadRequest(crate::i18n::te("errors.resources.source_missing_app_id"))
        })?;
        let inst_id = installation_id.ok_or_else(|| {
            AppError::BadRequest(crate::i18n::te(
                "errors.resources.source_missing_installation_id",
            ))
        })?;
        let pk = private_key.ok_or_else(|| {
            AppError::BadRequest(crate::i18n::te(
                "errors.resources.source_missing_private_key",
            ))
        })?;
        Ok(Some((app_id, inst_id, pk)))
    })?;

    // An App that cannot issue a token is reported here, not at the first deploy.
    if let Some((app_id, installation_id, private_key)) = app_credentials {
        crate::git::github_app::get_installation_token(&app_id, installation_id, &private_key)
            .await
            .map_err(|e| AppError::Internal(anyhow::anyhow!("GitHub App token: {e}")))?;
    }

    let git_url = body.config.get("git_url").cloned().unwrap_or_default();
    if git_url.trim().is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.repository_url_required",
        )));
    }

    // The credentials of a source are only ever added to an https address.
    if !git_url.starts_with("https://") {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.github_app_requires_https",
        )));
    }

    let branch = body
        .config
        .get("branch")
        .cloned()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "main".to_string());
    let _build_path = body
        .config
        .get("build_path")
        .cloned()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "/Dockerfile".to_string());
    let compose_path = body
        .config
        .get("compose_path")
        .cloned()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "/docker-compose.yml".to_string());
    let build_pack = body
        .config
        .get("build_pack")
        .cloned()
        .unwrap_or_else(|| "dockerfile".to_string());
    let container_port: u16 = body
        .config
        .get("port")
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);

    let build_strategy = match build_pack.as_str() {
        "docker-compose" => "docker-compose",
        "railpack" => "railpack",
        _ => "dockerfile",
    };

    let service_id = uuid::Uuid::new_v4().to_string();

    // Resolve network_id
    let network_id = body.network_id.clone().or_else(|| {
        state.db.lock().ok().and_then(|db| {
            db.query_row(
                "SELECT id FROM networks WHERE is_default = 1 LIMIT 1",
                [],
                |row| row.get(0),
            )
            .ok()
        })
    });

    // Create service record WITHOUT deploying (status = "created")
    let allocated_ports = with_db(state, |db| {
        db.execute(
            "INSERT INTO services (id, project_id, network_id, name, service_type, status, catalog_id, category, image, git_repo_url, git_branch, git_source_id, build_strategy, compose_path, git_webhook_secret)
             VALUES (?1, ?2, ?3, ?4, 'compose', 'created', ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            rusqlite::params![
                service_id, body.project_id, network_id, name, body.catalog_id, item.meta.category,
                format!("git: {}", git_url), git_url, branch, source_id, build_strategy,
                if build_strategy == "docker-compose" { Some(compose_path) } else { None::<String> },
                super::sources::service_webhook_secret(db, Some(source_id)),
            ],
        )?;
        // A compose stack states its own ports — in the file, or failing that
        // through what its images expose. The wizard hides the Port field for
        // this build pack precisely because there is nothing to ask; handing
        // out its default anyway wrote a row for a port nothing listens on,
        // and that row then blocked both real sources from filling it in.
        if build_strategy == "docker-compose" {
            return Ok(Vec::new());
        }
        let port_specs = vec![("primary".to_string(), container_port)];
        let (port_start, port_end) = resolve_port_range(state, db, body.project_id.as_deref());
        // Built and published on this host, so the port has to be free *here* —
        // not merely unclaimed in `port_allocations`. A BadRequest rather than
        // the anyhow default: a taken port is something the operator can act
        // on, and `Internal` would hide the reason behind "Internal error".
        ports::allocate_ports(
            db,
            &service_id,
            &port_specs,
            port_start,
            port_end,
            &[],
            false,
            Some(ports::HostProbe { exempt: &[] }),
        )
        .map_err(|e| abort_create(db, &service_id, e))
    })?;

    if let Some(first) = allocated_ports.first() {
        let host_port = first.host_port;
        let sid = service_id.clone();
        with_db(state, |db| {
            let _ = db.execute(
                "UPDATE services SET port = ?1 WHERE id = ?2",
                rusqlite::params![host_port, sid],
            );
            Ok(())
        })?;
    }

    let ports_json: Vec<serde_json::Value> = allocated_ports
        .iter()
        .map(|pa| serde_json::json!({"name": pa.port_name, "host": pa.host_port, "container": pa.container_port}))
        .collect();

    tracing::info!("Created git resource '{name}' (no auto-deploy, status=created)");

    Ok(Json(serde_json::json!({
        "ok": true,
        "id": service_id,
        "name": name,
        "status": "created",
        "ports": ports_json,
    })))
}

/// Deploy from a public git repo via Railpack auto-build (no Dockerfile required).
///
/// Stores the build inputs (git url/branch, optional start_cmd and
/// build_env_vars) on the service row and kicks off `deploy::run_pipeline`
/// in a background task. The pipeline's `"railpack"` branch handles the
/// clone, build and run; the UI polls the `deployments` row for live logs
/// — same UX as auto_deploy redeploys from a webhook.
async fn create_railpack_app(
    state: &SharedState,
    body: &CreateResourceRequest,
    name: &str,
    _stack_name: &str,
    item: &catalog::CatalogItem,
) -> AppResult<Json<serde_json::Value>> {
    let git_url = body.config.get("git_url").cloned().unwrap_or_default();
    if git_url.trim().is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.repository_url_required",
        )));
    }
    let branch = body
        .config
        .get("branch")
        .cloned()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "main".to_string());
    let container_port: u16 = body
        .config
        .get("port")
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);
    let start_cmd = body
        .config
        .get("start_cmd")
        .cloned()
        .filter(|s| !s.trim().is_empty());
    let build_env_vars = body
        .config
        .get("env_vars")
        .cloned()
        .filter(|s| !s.trim().is_empty());
    let source_id = body.source_id.clone().filter(|s| !s.trim().is_empty());

    let service_id = uuid::Uuid::new_v4().to_string();

    let network_id = body.network_id.clone().or_else(|| {
        state.db.lock().ok().and_then(|db| {
            db.query_row(
                "SELECT id FROM networks WHERE is_default = 1 LIMIT 1",
                [],
                |row| row.get(0),
            )
            .ok()
        })
    });

    // Insert + allocate port atomically. status='deploying' so the UI shows
    // a build-in-progress card immediately.
    let allocated_ports = with_db(state, |db| {
        db.execute(
            "INSERT INTO services
                 (id, project_id, network_id, name, service_type, status, catalog_id, category,
                  image, git_repo_url, git_branch, git_source_id, build_strategy, start_cmd, build_env_vars, git_webhook_secret)
             VALUES (?1, ?2, ?3, ?4, 'compose', 'deploying', ?5, ?6, ?7, ?8, ?9, ?10, 'railpack', ?11, ?12, ?13)",
            rusqlite::params![
                service_id,
                body.project_id,
                network_id,
                name,
                body.catalog_id,
                item.meta.category,
                format!("railpack: {}", git_url),
                git_url,
                branch,
                source_id,
                start_cmd,
                build_env_vars,
                super::sources::service_webhook_secret(db, source_id.as_deref()),
            ],
        )?;
        let port_specs = vec![("primary".to_string(), container_port)];
        let (port_start, port_end) = resolve_port_range(state, db, body.project_id.as_deref());
        // Built and published on this host, so the port has to be free *here* —
        // not merely unclaimed in `port_allocations`. A BadRequest rather than
        // the anyhow default: a taken port is something the operator can act
        // on, and `Internal` would hide the reason behind "Internal error".
        ports::allocate_ports(
            db,
            &service_id,
            &port_specs,
            port_start,
            port_end,
            &[],
            false,
            Some(ports::HostProbe { exempt: &[] }),
        )
        .map_err(|e| abort_create(db, &service_id, e))
    })?;

    let host_port = allocated_ports
        .first()
        .map(|p| p.host_port as u16)
        .unwrap_or(container_port);

    let sid = service_id.clone();
    with_db(state, |db| {
        let _ = db.execute(
            "UPDATE services SET port = ?1 WHERE id = ?2",
            rusqlite::params![host_port as i64, sid],
        );
        Ok(())
    })?;

    // Kick off the first build asynchronously. The pipeline does its own
    // git clone, so we don't pre-clone here — keeps create_railpack_app
    // fast (returns within ~10ms) and lets the long-running build show up
    // as a normal deployment record with live build_log streaming.
    let state_clone = state.clone();
    let sid = service_id.clone();
    let commit = crate::deploy::CommitInfo {
        sha: format!("manual-{}", &uuid::Uuid::new_v4().to_string()[..8]),
        message: "Initial Railpack deployment".to_string(),
        git_ref: crate::deploy::GitRef::Branch(branch.clone()),
    };
    tokio::spawn(async move {
        crate::deploy::run_pipeline(state_clone, sid, commit, "manual").await;
    });

    let ports_json: Vec<serde_json::Value> = allocated_ports
        .iter()
        .map(|pa| {
            serde_json::json!({
                "name": pa.port_name,
                "host": pa.host_port,
                "container": pa.container_port,
            })
        })
        .collect();

    tracing::info!("Created railpack resource '{name}' — pipeline started");

    Ok(Json(serde_json::json!({
        "ok": true,
        "id": service_id,
        "name": name,
        "status": "deploying",
        "ports": ports_json,
    })))
}

/// Services whose containers are not actually up, keyed by service id.
///
/// `services.status` records what the last deploy did: `running` means
/// `compose up` succeeded. A container that then crashes into a restart loop
/// (or exits) leaves that row at `running` forever, so the panel showed a green
/// badge over a dead service. This reads the live state so the API can report
/// it next to the stored one: `restarting` when any of the service's
/// containers is in a restart loop, `exited` when one has stopped.
///
/// One `list_containers` call, local Docker only — a service on a remote agent
/// simply has no entry here and keeps its stored status. Best-effort: a Docker
/// error yields an empty map rather than failing the request.
pub(crate) async fn live_container_problems(state: &SharedState) -> HashMap<String, &'static str> {
    use bollard::models::ContainerSummaryStateEnum as S;
    use bollard::query_parameters::ListContainersOptions;

    let Ok(list) = state
        .docker
        .list_containers(Some(ListContainersOptions {
            all: true,
            ..Default::default()
        }))
        .await
    else {
        return HashMap::new();
    };

    let mut problems: HashMap<String, &'static str> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    for c in &list {
        let Some(sid) = c.labels.as_ref().and_then(|l| l.get("pier.service.id")) else {
            continue;
        };
        seen.insert(sid.clone());
        let problem = match c.state {
            Some(S::RESTARTING) => "restarting",
            Some(S::DEAD) => "exited",
            // Created but never started — what a port toggle leaves behind
            // when the new container fails to bind. It is not serving.
            Some(S::CREATED) => "exited",
            // One-shot init/migration containers in a stack finish with
            // "Exited (0) …" by design; only a non-zero exit is a failure.
            Some(S::EXITED)
                if !c
                    .status
                    .as_deref()
                    .is_some_and(|s| s.starts_with("Exited (0)")) =>
            {
                "exited"
            }
            _ => continue,
        };
        // A restart loop is the louder signal; never downgrade it.
        let slot = problems.entry(sid.clone()).or_insert(problem);
        if problem == "restarting" {
            *slot = "restarting";
        }
    }

    // A local catalog service recorded as running with no container at all.
    //
    // Git services keep `git-*` in `catalog_id` too, and their containers
    // carry no `pier.service.id` label — the first version of this check read
    // every running git app as missing. So git services are excluded, and a
    // service also counts as present when its container is found the way
    // `docker::recreate` finds unlabelled ones: by `services.container_id`
    // (name or id) or by its compose project `pier-{slug}`.
    let mut names_and_ids: HashSet<String> = HashSet::new();
    let mut projects: HashSet<String> = HashSet::new();
    for c in &list {
        if let Some(id) = &c.id {
            names_and_ids.insert(id.clone());
        }
        for n in c.names.iter().flatten() {
            names_and_ids.insert(n.trim_start_matches('/').to_string());
        }
        if let Some(p) = c
            .labels
            .as_ref()
            .and_then(|l| l.get("com.docker.compose.project"))
        {
            projects.insert(p.clone());
        }
    }
    let present = |cid: &Option<String>, name: &str| -> bool {
        let by_cid = cid.as_deref().filter(|s| !s.is_empty()).is_some_and(|cid| {
            names_and_ids.contains(cid) || names_and_ids.iter().any(|x| x.starts_with(cid))
        });
        let project = format!("pier-{}", name.to_lowercase().replace(' ', "-"));
        by_cid || projects.contains(&project) || names_and_ids.contains(&project)
    };
    if let Ok(db) = state.db.lock() {
        if let Ok(mut stmt) = db.prepare(
            "SELECT s.id, s.container_id, s.name FROM services s \
             LEFT JOIN servers sv ON sv.id = s.server_id \
             WHERE s.status = 'running' AND s.catalog_id IS NOT NULL \
               AND s.catalog_id NOT LIKE 'git-%' \
               AND (s.server_id IS NULL OR sv.is_local = 1)",
        ) {
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .map(|it| it.filter_map(|r| r.ok()).collect::<Vec<_>>())
                .unwrap_or_default();
            for (id, cid, name) in rows {
                if !seen.contains(&id) && !present(&cid, &name) {
                    problems.entry(id).or_insert("missing");
                }
            }
        }
    }
    problems
}

/// Whether any container of `service_id` is running, found the same way
/// `docker::recreate` finds them: by `pier.service.id` label, else by
/// `services.container_id`. A Docker error counts as running — this only
/// decides whether to mark the service failed, and a guess must not do that.
async fn service_has_running_container(state: &SharedState, service_id: &str) -> bool {
    use bollard::models::ContainerSummaryStateEnum as S;
    use bollard::query_parameters::ListContainersOptions;

    let Ok(list) = state
        .docker
        .list_containers(Some(ListContainersOptions {
            all: true,
            ..Default::default()
        }))
        .await
    else {
        return true;
    };
    let labelled: Vec<_> = list
        .iter()
        .filter(|c| {
            c.labels
                .as_ref()
                .and_then(|l| l.get("pier.service.id"))
                .is_some_and(|s| s == service_id)
        })
        .collect();
    if !labelled.is_empty() {
        return labelled.iter().any(|c| c.state == Some(S::RUNNING));
    }
    let cid: Option<String> = state.db.lock().ok().and_then(|db| {
        db.query_row(
            "SELECT container_id FROM services WHERE id = ?1",
            [service_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
    });
    let Some(cid) = cid.filter(|s| !s.is_empty()) else {
        return false;
    };
    match state.docker.inspect_container(&cid, None).await {
        Ok(info) => info.state.and_then(|s| s.running).unwrap_or(false),
        Err(_) => false,
    }
}

/// GET /api/v1/resources — list deployed resources visible to the caller.
///
/// Global Admin+ and peer requests see every resource. Plain Users see only
/// resources whose `project_id` matches a project they're a member of.
pub async fn list(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
) -> AppResult<impl IntoResponse> {
    // Before the lock: the guard must not be held across an await.
    let live = live_container_problems(&state).await;
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let see_all = user.is_peer || user.global_role.at_least(GlobalRole::Admin);

    let row_to_json = |row: &rusqlite::Row<'_>| -> rusqlite::Result<serde_json::Value> {
        let catalog_id: Option<String> = row.get(7)?;
        let icon: Option<String> = catalog_id.as_deref().and_then(|cid| {
            state
                .catalog
                .iter()
                .find(|i| i.meta.id == cid)
                .and_then(|i| i.meta.icon.clone())
        });
        let id: String = row.get(0)?;
        Ok(serde_json::json!({
            "live_problem": live.get(&id),
            "id": id,
            "project_id": row.get::<_, Option<String>>(1)?,
            "name": row.get::<_, String>(2)?,
            "service_type": row.get::<_, String>(3)?,
            "status": row.get::<_, String>(4)?,
            "port": row.get::<_, Option<i64>>(5)?,
            "image": row.get::<_, Option<String>>(6)?,
            "catalog_id": catalog_id,
            "category": row.get::<_, Option<String>>(8)?,
            "created_at": row.get::<_, String>(9)?,
            "git_repo_url": row.get::<_, Option<String>>(10)?,
            "primary_domain": row.get::<_, Option<String>>(11)?,
            "icon": icon,
            // For the create form's "link a database" choice, which only
            // offers standalone services on this server.
            "cluster_mode": row.get::<_, Option<String>>(12)?,
            "remote": !row.get::<_, bool>(13)?,
        }))
    };

    let resources: Vec<serde_json::Value> = if see_all {
        let mut stmt = db.prepare(
            "SELECT s.id, s.project_id, s.name, s.service_type, s.status, s.port, s.image,
                    s.catalog_id, s.category, s.created_at, s.git_repo_url,
                    (SELECT domain FROM domains WHERE service_id = s.id ORDER BY created_at LIMIT 1) AS primary_domain,
                    s.cluster_mode,
                    COALESCE((SELECT is_local FROM servers WHERE id = s.server_id), 1)
             FROM services s WHERE s.catalog_id IS NOT NULL ORDER BY s.created_at DESC",
        )?;
        let rows: Vec<serde_json::Value> = stmt
            .query_map([], row_to_json)?
            .filter_map(|r| r.ok())
            .collect();
        rows
    } else {
        let mut stmt = db.prepare(
            "SELECT s.id, s.project_id, s.name, s.service_type, s.status, s.port, s.image,
                    s.catalog_id, s.category, s.created_at, s.git_repo_url,
                    (SELECT domain FROM domains WHERE service_id = s.id ORDER BY created_at LIMIT 1) AS primary_domain,
                    s.cluster_mode,
                    COALESCE((SELECT is_local FROM servers WHERE id = s.server_id), 1)
             FROM services s
             JOIN project_members pm ON pm.project_id = s.project_id
             WHERE s.catalog_id IS NOT NULL AND pm.user_id = ?1
             ORDER BY s.created_at DESC",
        )?;
        let rows: Vec<serde_json::Value> = stmt
            .query_map([&user.id], row_to_json)?
            .filter_map(|r| r.ok())
            .collect();
        rows
    };

    Ok(Json(resources))
}

/// Order `port_allocations` rows by the position of their `compose_service`
/// in the docker-compose YAML. Rows without a matching service in the YAML
/// (NULL `compose_service`, single-container catalog services, parse errors)
/// keep the order they came in — stable sort. No-op when `compose_yaml` is
/// `None` or empty.
fn sort_ports_by_compose_order(
    mut ports: Vec<crate::db::models::PortAllocation>,
    compose_yaml: Option<&str>,
) -> Vec<crate::db::models::PortAllocation> {
    let Some(yaml) = compose_yaml.filter(|s| !s.is_empty()) else {
        return ports;
    };
    let services = crate::deploy::parse_compose_services(yaml, &std::collections::HashMap::new());
    if services.is_empty() {
        return ports;
    }
    let order: std::collections::HashMap<String, usize> = services
        .iter()
        .enumerate()
        .map(|(idx, s)| (s.name.clone(), idx))
        .collect();
    let sentinel = ports.len();
    ports.sort_by_key(|p| {
        p.compose_service
            .as_deref()
            .and_then(|cs| order.get(cs).copied())
            .unwrap_or(sentinel)
    });
    ports
}

/// GET /api/v1/resources/{id} — get resource details with ports.
pub async fn get(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Viewer)?;

    // Reconcile DB <-> Docker port reality in the BACKGROUND so this handler
    // returns immediately instead of blocking on `docker inspect` (the cause
    // of the multi-second "hang" on the resource-detail page). Pier's compose
    // parser ignores the host-IP portion of ports: entries, so an operator-
    // authored "0.0.0.0:3050:3050" makes the container public on the host
    // without ever flipping is_public in the DB; sync_ports_from_docker reads
    // HostConfig.PortBindings and UPDATEs the DB. The detail page's 5s poll
    // surfaces the correction on its next tick. The one place correctness is
    // load-bearing — the make-public toggle — syncs synchronously in
    // set_port_public, so moving this off the read path is safe.
    crate::docker::port_sync::spawn_port_sync_throttled(state.clone(), id.clone());

    // Before the lock: the guard must not be held across an await.
    let live_problem = live_container_problems(&state).await.remove(&id);

    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

    let resource = db
        .query_row(
            "SELECT s.id, s.project_id, s.name, s.service_type, s.status, s.port, s.image, s.catalog_id, s.category, s.env_json, s.compose_content, s.created_at, s.cluster_mode, s.cluster_config_json, s.network_id, n.name, s.auto_deploy, s.force_https, s.inject_init, s.container_id, s.env_dirty, s.git_repo_url
             FROM services s LEFT JOIN networks n ON s.network_id = n.id WHERE s.id = ?1",
            [&id],
            |row| {
                Ok(serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "project_id": row.get::<_, Option<String>>(1)?,
                    "name": row.get::<_, String>(2)?,
                    "service_type": row.get::<_, String>(3)?,
                    "status": row.get::<_, String>(4)?,
                    "port": row.get::<_, Option<i64>>(5)?,
                    "image": row.get::<_, Option<String>>(6)?,
                    "catalog_id": row.get::<_, Option<String>>(7)?,
                    "category": row.get::<_, Option<String>>(8)?,
                    "env_json": serde_json::Value::Null, // SEC-003: secrets not exposed in detail API
                    "compose_content": row.get::<_, Option<String>>(10)?,
                    "created_at": row.get::<_, String>(11)?,
                    "cluster_mode": row.get::<_, Option<String>>(12)?,
                    "cluster_config_json": row.get::<_, Option<String>>(13)?,
                    "network_id": row.get::<_, Option<String>>(14)?,
                    "network_name": row.get::<_, Option<String>>(15)?,
                    "auto_deploy": row.get::<_, Option<bool>>(16)?.unwrap_or(true),
                    "force_https": row.get::<_, Option<bool>>(17)?.unwrap_or(true),
                    "inject_init": row.get::<_, Option<bool>>(18)?.unwrap_or(true),
                    "stored_container_name": row.get::<_, Option<String>>(19)?,
                    "env_dirty": row.get::<_, i64>(20)? == 1,
                    // The page decides whether a service can be deployed at all
                    // from this — without it the Deploy button never renders,
                    // and a git service sitting at `created` has nothing in its
                    // header to start the first deploy with.
                    "git_repo_url": row.get::<_, Option<String>>(21)?,
                }))
            },
        )
        .map_err(|_| AppError::NotFound(crate::i18n::te_args("errors.resources.resource_not_found", &[("id", &id)])))?;

    let port_allocs = ports::get_ports(&db, &id)?;
    // Re-sort the Ports list so the UI matches the operator's compose YAML
    // declaration order — `get_ports` alphabetises by `compose_service`, which
    // is stable but doesn't reflect intent for stacks like `web/db/worker`
    // where the YAML order is meaningful. No-op when there's no compose
    // content (catalog services) or the rows have NULL compose_service.
    let port_allocs =
        sort_ports_by_compose_order(port_allocs, resource["compose_content"].as_str());
    // Ports a catalog template declares keep the template's protocol; the UI
    // only offers the TCP/UDP/both switch for the others.
    let template_item = resource["catalog_id"]
        .as_str()
        .and_then(|cid| state.catalog.iter().find(|i| i.meta.id == cid));
    // The protocol switch and pgvector act on the core's own Docker, so a
    // service on a remote server gets neither.
    let on_remote = service_on_remote_server(&db, &id);
    let ports_json: Vec<serde_json::Value> = port_allocs
        .iter()
        .map(|pa| {
            serde_json::json!({
                "id": pa.id,
                "name": pa.port_name,
                "host": pa.host_port,
                "container": pa.container_port,
                "protocol": pa.protocol,
                "protocol_fixed": on_remote
                    || template_item.is_some_and(|i| i.ports.contains_key(&pa.port_name)),
                "is_public": pa.is_public,
                "public_port": pa.public_port,
                "compose_service": pa.compose_service,
            })
        })
        .collect();
    // Where a domain without a compose service goes: the panel shows such
    // domains next to that port and names that service.
    let (route_port, route_service) = crate::api::domains::default_route(
        &db,
        &id,
        &crate::deploy::parse_compose_services(
            resource["compose_content"].as_str().unwrap_or_default(),
            &std::collections::HashMap::new(),
        ),
        template_item.is_some_and(|i| !i.ports.is_empty()),
    )
    .map_or((None, None), |(port, service)| (Some(port), service));

    // Get public IP for connection URLs
    let public_ip = db
        .query_row(
            "SELECT value FROM settings WHERE key = 'server.public_ip'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default();

    // Get container name: stored DB value → parse from compose YAML → fallback pier-{name}
    let svc_name = resource["name"].as_str().unwrap_or_default();
    let default_name = format!("pier-{}", svc_name.to_lowercase().replace(' ', "-"));
    let container_name = resource["stored_container_name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            // Try to parse container_name from compose YAML on disk
            let compose_path = state
                .config
                .data_dir
                .join("stacks")
                .join(&default_name)
                .join("docker-compose.yml");
            if let Ok(yaml) = std::fs::read_to_string(&compose_path) {
                yaml.lines()
                    .find_map(|l| {
                        let t = l.trim();
                        t.strip_prefix("container_name:")
                            .map(|n| n.trim().trim_matches('"').trim_matches('\'').to_string())
                    })
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| default_name.clone())
            } else {
                default_name.clone()
            }
        });

    // pgvector switch state for the Databases tab: "on" (pgvector image),
    // "available" (Debian build that can switch), "alpine" (needs a new
    // service + restore), absent for anything else (other engines, clusters).
    let pgvector_state: Option<&str> = if resource["catalog_id"].as_str() == Some("postgresql") {
        let (env_json, cluster_mode): (Option<String>, Option<String>) = db
            .query_row(
                "SELECT env_json, cluster_mode FROM services WHERE id = ?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap_or((None, None));
        let clustered = cluster_mode
            .as_deref()
            .is_some_and(|m| !m.is_empty() && m != "standalone");
        let env: HashMap<String, String> =
            serde_json::from_str(&crate::crypto::decrypt_env_json(env_json.as_deref()))
                .unwrap_or_default();
        let version = env.get("version").map(String::as_str).unwrap_or_default();
        match template_item {
            _ if clustered || on_remote => None,
            _ if version.ends_with("-pgvector") => Some("on"),
            Some(item) if crate::api::databases::pgvector_target(item, version).is_some() => {
                Some("available")
            }
            Some(_) => Some("alpine"),
            None => None,
        }
    } else {
        None
    };

    let mut result = resource;
    result["ports"] = serde_json::json!(ports_json);
    result["route_port"] = serde_json::json!(route_port);
    result["route_service"] = serde_json::json!(route_service);
    result["pgvector"] = serde_json::json!(pgvector_state);
    result["public_ip"] = serde_json::json!(public_ip);
    result["container_name"] = serde_json::json!(container_name);
    // `null` when the containers match the stored status; otherwise
    // "restarting" / "exited" — see `live_container_problems`.
    result["live_problem"] = serde_json::json!(live_problem);
    Ok(Json(result))
}

/// Best-effort deletion of S3 backup blobs for the given `(s3_storage_id, s3_key)`
/// pairs. Loads each distinct storage's credentials once, then issues a
/// `delete_blob` per key. Failures are logged but never propagated — orphan
/// blobs are recoverable, a half-finished service delete is not.
pub(crate) async fn purge_backup_blobs(state: &SharedState, blobs: &[(String, String)]) {
    use std::collections::HashMap as StdMap;

    let storage_ids: std::collections::HashSet<&str> =
        blobs.iter().map(|(sid, _)| sid.as_str()).collect();
    type StorageRow = (String, String, String, String, String, String, bool);
    let mut storages: StdMap<String, StorageRow> = StdMap::new();
    {
        let db = match state.db.lock() {
            Ok(g) => g,
            Err(e) => {
                tracing::warn!("S3 cleanup: DB lock poisoned: {e}");
                return;
            }
        };
        for sid in storage_ids {
            let row = db.query_row(
                "SELECT storage_type, endpoint, region, bucket, access_key, secret_key, path_style
                 FROM s3_storages WHERE id = ?1",
                [sid],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        crate::s3::credential(row, 4)?,
                        crate::s3::credential(row, 5)?,
                        row.get::<_, bool>(6)?,
                    ))
                },
            );
            match row {
                Ok(t) => {
                    storages.insert(sid.to_string(), t);
                }
                Err(e) => tracing::warn!("S3 cleanup: storage {sid} lookup failed: {e}"),
            }
        }
    }

    for (sid, key) in blobs {
        let Some((storage_type, endpoint, region, bucket, access_key, secret_key, path_style)) =
            storages.get(sid)
        else {
            continue;
        };
        if let Err(e) = crate::s3::delete_blob(
            storage_type,
            endpoint,
            region,
            bucket,
            access_key,
            secret_key,
            *path_style,
            key,
        )
        .await
        {
            tracing::warn!("S3 cleanup: delete {key} from storage {sid} failed: {e}");
        }
    }
}

/// Tear down a service's stack on a remote agent: `docker compose down`
/// (stops + removes containers and the stack network) plus removal of the
/// agent's Traefik dynamic config for this service. Best-effort — failures are
/// logged, not fatal, so a partially-reachable agent can't block deletion of
/// the core's DB record.
async fn agent_teardown(
    conn: &crate::api::servers::AgentConn,
    stack_name: &str,
    service_id: &str,
    delete_volumes: bool,
) {
    let base = crate::network::address::authority(&conn.host, conn.port);
    let client = match crate::network::agent_client::build_agent_client(
        conn.tls_fingerprint.as_deref(),
        std::time::Duration::from_secs(60),
    ) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("agent_teardown {stack_name}: client build failed: {e}");
            return;
        }
    };
    match client
        .post(format!("https://{base}/api/v1/agent/stop"))
        .header("Authorization", format!("Bearer {}", conn.token))
        // The service is being deleted: remove the agent's stack dir too, and
        // its named volumes when the caller requested volume deletion.
        .json(&serde_json::json!({
            "stack_name": stack_name,
            "delete_volumes": delete_volumes,
            "remove_dir": true,
        }))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => tracing::info!("agent stack {stack_name} down"),
        Ok(r) => tracing::warn!("agent stop {stack_name}: HTTP {}", r.status()),
        Err(e) => tracing::warn!("agent stop {stack_name} unreachable: {e}"),
    }
    let _ = client
        .post(format!("https://{base}/api/v1/agent/files"))
        .header("Authorization", format!("Bearer {}", conn.token))
        .json(&serde_json::json!({
            "path": format!("traefik/dynamic/{service_id}.yml"),
            "delete": true
        }))
        .send()
        .await;
}

/// DELETE /api/v1/resources/{id} — stop and remove a resource.
///
/// Refuses to proceed if the service still owns user-created databases
/// (tracked in `database_credentials`); the user must drop those through the
/// per-database endpoint first. Optional `?delete_backups=true` enumerates
/// the service's S3-stored backups and removes the blobs before the
/// `backups.service_id ON DELETE CASCADE` wipes the SQLite rows — otherwise
/// the blob keys would be lost and the S3 objects would orphan.
pub async fn remove(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
    Json(body): Json<DeleteRequest>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Admin)?;
    let name = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row("SELECT name FROM services WHERE id = ?1", [&id], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.resources.resource_not_found",
                &[("id", &id)],
            ))
        })?
    };

    let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));
    let delete_volumes = params
        .get("delete_volumes")
        .map(|v| v == "true")
        .unwrap_or(false);
    let delete_backups = params
        .get("delete_backups")
        .map(|v| v == "true")
        .unwrap_or(false);

    // Block deletion while user databases live inside this service.
    // Tracked via Pier UI — manually created DBs that bypassed the UI are
    // not Pier's concern.
    let backup_blobs: Vec<(String, String)> = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

        let user_db_count: i64 = db.query_row(
            "SELECT COUNT(*) FROM database_credentials WHERE service_id = ?1",
            [&id],
            |row| row.get(0),
        )?;
        if user_db_count > 0 {
            return Err(AppError::Conflict(crate::i18n::te_args(
                "errors.resources.service_has_databases",
                &[("count", &user_db_count.to_string())],
            )));
        }

        security::verify_delete_password(&db, &user.id, body.password.as_deref())?;

        if delete_backups {
            let mut stmt =
                db.prepare("SELECT s3_storage_id, s3_key FROM backups WHERE service_id = ?1")?;
            let collected: Vec<(String, String)> = stmt
                .query_map([&id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .filter_map(|r| r.ok())
                .collect();
            collected
        } else {
            Vec::new()
        }
    };

    if delete_backups && !backup_blobs.is_empty() {
        // Best-effort: log failures and keep going. The SQL CASCADE below
        // will still drop the rows; we'd rather end up with a few orphan
        // blobs than half a deletion.
        purge_backup_blobs(&state, &backup_blobs).await;
    }

    tracing::info!(
        "Deleting resource '{name}' (id={id}, stack={stack_name}, delete_volumes={delete_volumes}, delete_backups={delete_backups})"
    );

    // Resolve the service's target server for server-aware teardown. A remote
    // service lives on an agent: its stack + Traefik config must be torn down
    // THERE, not on the core (where the local `down_stack` is a no-op).
    // The set of servers this service occupies. A distributed CLUSTER spans
    // several servers (cluster_config_json.nodes[].server_id); a single service
    // lives on services.server_id. The stack must be torn down on EACH of them —
    // otherwise a cluster's nodes on the OTHER agents orphan (the old code only
    // looked at services.server_id, which is "local" for a local-primary cluster).
    let server_ids: Vec<String> = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let cluster_json: Option<String> = db
            .query_row(
                "SELECT cluster_config_json FROM services WHERE id = ?1",
                [&id],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten();
        let mut set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        if let Some(cj) = cluster_json {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&cj) {
                if let Some(nodes) = v["nodes"].as_array() {
                    for n in nodes {
                        if let Some(sid) = n["server_id"].as_str() {
                            set.insert(sid.to_string());
                        }
                    }
                }
            }
        }
        if set.is_empty() {
            let sid: Option<String> = db
                .query_row("SELECT server_id FROM services WHERE id = ?1", [&id], |r| {
                    r.get::<_, Option<String>>(0)
                })
                .ok()
                .flatten();
            set.insert(
                sid.filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "local".to_string()),
            );
        }
        set.into_iter().collect()
    };

    // Tear down the stack on every server the service occupies. Remote agents
    // get agent_teardown (compose down [-v] + stack dir + Traefik file); a local
    // node gets the in-process docker teardown.
    let mut had_local = false;
    for sid in &server_ids {
        let conn: Option<crate::api::servers::AgentConn> = if sid == "local" || sid.is_empty() {
            None
        } else {
            let is_remote = {
                let db = state
                    .db
                    .lock()
                    .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
                db.query_row("SELECT is_local FROM servers WHERE id = ?1", [sid], |r| {
                    r.get::<_, bool>(0)
                })
                .map(|local| !local)
                .unwrap_or(false)
            };
            if is_remote {
                crate::api::servers::get_server_info(&state, sid).ok()
            } else {
                None
            }
        };
        match conn {
            Some(c) => agent_teardown(&c, &stack_name, &id, delete_volumes).await,
            None => {
                had_local = true;
                let result = if delete_volumes {
                    docker::compose::down_stack_with_volumes(&stack_name, &state.config).await
                } else {
                    docker::compose::down_stack(&stack_name, &state.config).await
                };
                match &result {
                    Ok(out) => tracing::info!("Stack {stack_name} down (local): {out}"),
                    Err(e) => tracing::warn!("Stack {stack_name} local down failed: {e}"),
                }
            }
        }
    }

    // Remove the local stack directory if a local node existed (agents drop
    // their own dirs inside agent_teardown).
    if had_local {
        match docker::compose::remove_stack(&stack_name, &state.config).await {
            Ok(()) => tracing::info!("Stack {stack_name} directory removed"),
            Err(e) => tracing::warn!("Stack {stack_name} dir remove failed: {e}"),
        }
    }

    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    ports::free_ports(&db, &id)?;

    // Clean up related records
    let _ = db.execute("DELETE FROM canvas_positions WHERE service_id = ?1", [&id]);
    let _ = db.execute("DELETE FROM port_allocations WHERE service_id = ?1", [&id]);

    // Remove this service's Traefik dynamic config. The file is named by
    // service_id (see proxy::config), NOT domain_id. Remote services' configs
    // live on the agent and were already dropped by agent_teardown above.
    if had_local {
        let config_path = state
            .config
            .data_dir
            .join("traefik")
            .join("dynamic")
            .join(format!("{id}.yml"));
        let _ = std::fs::remove_file(&config_path);
    }
    let _ = db.execute("DELETE FROM domains WHERE service_id = ?1", [&id]);

    // Remove TCP proxy configs
    let tcp_config = state
        .config
        .data_dir
        .join("traefik")
        .join("dynamic")
        .join(format!("tcp-{id}.yml"));
    let _ = std::fs::remove_file(&tcp_config);

    db.execute("DELETE FROM services WHERE id = ?1", [&id])?;

    tracing::info!("Resource '{name}' ({id}) fully removed");
    Ok(Json(serde_json::json!({"ok": true})))
}

/// POST /api/v1/resources/{id}/stop
pub async fn stop(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Editor)?;
    let name = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row("SELECT name FROM services WHERE id = ?1", [&id], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.resources.resource_not_found",
                &[("id", &id)],
            ))
        })?
    };

    let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));
    let result = docker::compose::down_stack(&stack_name, &state.config).await;

    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let status_str = if result.is_ok() { "success" } else { "failed" };
    let log_output = match &result {
        Ok(o) => o.clone(),
        Err(e) => format!("{e}"),
    };
    record_deployment_log(&db, &id, "stop", status_str, &log_output);
    // Only a stop that worked makes the service stopped; a failed one leaves
    // it in whatever state it was really in.
    if result.is_ok() {
        let _ = db.execute(
            "UPDATE services SET status = 'stopped', updated_at = datetime('now') WHERE id = ?1",
            [&id],
        );
    }

    if let Err(e) = result {
        return Err(AppError::OperationFailed(action_failure_summary(&e)));
    }
    Ok(Json(serde_json::json!({"ok": true, "status": "stopped"})))
}

/// POST /api/v1/resources/{id}/start
pub async fn start(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Editor)?;
    let (name, yaml) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        crate::api::env::apply_pending_env(&db, &state.catalog, &id)?;
        db.query_row(
            "SELECT name, compose_content FROM services WHERE id = ?1",
            [&id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.resources.resource_not_found",
                &[("id", &id)],
            ))
        })?
    };

    let yaml = yaml.ok_or_else(|| {
        AppError::BadRequest(crate::i18n::te("errors.resources.no_compose_content"))
    })?;
    let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));

    let result = docker::deploy_service_stack(&state, &id, &stack_name, &yaml, None).await;

    let status = if result.is_ok() { "running" } else { "failed" };
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let log_output = match &result {
        Ok(o) => o.clone(),
        Err(e) => format!("{e}"),
    };
    record_deployment_log(
        &db,
        &id,
        "start",
        if result.is_ok() { "success" } else { "failed" },
        &log_output,
    );
    // Starting redeploys the stack with the current env, so clear env_dirty on
    // success — otherwise the "environment changes not applied" warning lingers.
    let dirty_reset = if status == "running" { 0 } else { 1 };
    let _ = db.execute(
        "UPDATE services SET status = ?1, env_dirty = ?2, updated_at = datetime('now') WHERE id = ?3",
        rusqlite::params![status, dirty_reset, id],
    );

    if let Err(e) = result {
        return Err(AppError::OperationFailed(action_failure_summary(&e)));
    }
    Ok(Json(serde_json::json!({"ok": true, "status": "running"})))
}

/// POST /api/v1/resources/{id}/restart
pub async fn restart(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Editor)?;
    let (name, yaml) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        crate::api::env::apply_pending_env(&db, &state.catalog, &id)?;
        db.query_row(
            "SELECT name, compose_content FROM services WHERE id = ?1",
            [&id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.resources.resource_not_found",
                &[("id", &id)],
            ))
        })?
    };

    let yaml = yaml.ok_or_else(|| {
        AppError::BadRequest(crate::i18n::te("errors.resources.no_compose_content"))
    })?;
    let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));

    let _ = docker::compose::down_stack(&stack_name, &state.config).await;
    let result = docker::deploy_service_stack(&state, &id, &stack_name, &yaml, None).await;

    let status = if result.is_ok() { "running" } else { "failed" };
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let log_output = match &result {
        Ok(o) => o.clone(),
        Err(e) => format!("{e}"),
    };
    record_deployment_log(
        &db,
        &id,
        "restart",
        if result.is_ok() { "success" } else { "failed" },
        &log_output,
    );
    // Restart tears down and redeploys with the current env, so clear env_dirty
    // on success — otherwise the "environment changes not applied" warning lingers.
    let dirty_reset = if status == "running" { 0 } else { 1 };
    let _ = db.execute(
        "UPDATE services SET status = ?1, env_dirty = ?2, updated_at = datetime('now') WHERE id = ?3",
        rusqlite::params![status, dirty_reset, id],
    );

    if let Err(e) = result {
        return Err(AppError::OperationFailed(action_failure_summary(&e)));
    }
    Ok(Json(serde_json::json!({"ok": true, "status": "running"})))
}

/// POST /api/v1/resources/{id}/redeploy
pub async fn redeploy(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Editor)?;
    let no_cache = params.get("no_cache").map(|v| v == "true").unwrap_or(false);
    let (name, yaml, git_repo_url, catalog_id) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        crate::api::env::apply_pending_env(&db, &state.catalog, &id)?;
        db.query_row(
            "SELECT name, compose_content, git_repo_url, catalog_id FROM services WHERE id = ?1",
            [&id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.resources.resource_not_found",
                &[("id", &id)],
            ))
        })?
    };

    // Git-based services: run full pipeline (clone + build + deploy)
    if let Some(repo_url) = &git_repo_url {
        if !repo_url.is_empty() {
            let commit = crate::deploy::CommitInfo {
                sha: "redeploy".to_string(),
                message: "Redeploy".to_string(),
                git_ref: super::deployments::configured_ref_or_error(&state, &id)?,
            };
            // Set deploying status
            {
                let db = state
                    .db
                    .lock()
                    .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
                let _ = db.execute("UPDATE services SET status = 'deploying', updated_at = datetime('now') WHERE id = ?1", [&id]);
            }
            let state_clone = std::sync::Arc::clone(&state);
            let sid = id.clone();
            let deploy_id = uuid::Uuid::new_v4().to_string();
            tokio::spawn(async move {
                crate::deploy::run_pipeline_with_id(
                    state_clone,
                    sid,
                    commit,
                    "redeploy",
                    deploy_id,
                    no_cache,
                )
                .await;
            });
            return Ok(Json(
                serde_json::json!({"ok": true, "message": "Redeploy pipeline started"}),
            ));
        }
    }

    // Catalog-based services: use saved compose YAML
    let yaml = yaml.ok_or_else(|| {
        AppError::BadRequest(crate::i18n::te("errors.resources.no_compose_content"))
    })?;
    let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));

    // Ensure Pier identity labels are present before deploy. Idempotent, so
    // it's a no-op for already-labeled catalog stacks and heals raw
    // docker-compose resources created before label injection existed.
    let yaml = crate::deploy::inject_pier_labels(
        &yaml,
        &id,
        catalog_id.as_deref().unwrap_or("docker-compose"),
    );

    // Set status to deploying
    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let _ = db.execute(
            "UPDATE services SET status = 'deploying', updated_at = datetime('now') WHERE id = ?1",
            [&id],
        );
    }

    // Tear-down + rebuild run detached from the request: a (no-cache) build can
    // take minutes, and when the client went away mid-way (tab closed, proxy
    // timeout) axum dropped this future after `down_stack`, leaving the service
    // removed and stuck in `deploying`. The UI polls status, so it does not
    // need the result inline.
    let state_clone = std::sync::Arc::clone(&state);
    tokio::spawn(async move {
        redeploy_catalog_stack(state_clone, id, stack_name, yaml, no_cache).await;
    });
    Ok(Json(serde_json::json!({"ok": true, "status": "deploying"})))
}

/// Background half of [`redeploy`] for catalog/compose services: stop the
/// stack, bring it back up (optionally without build cache), then record the
/// outcome in Action History and the service status.
async fn redeploy_catalog_stack(
    state: SharedState,
    id: String,
    stack_name: String,
    yaml: String,
    no_cache: bool,
) {
    // Stop existing stack
    let _ = docker::compose::down_stack(&stack_name, &state.config).await;

    // Registry auth scoped to this service's project.
    let auth_map = state
        .db
        .lock()
        .ok()
        .and_then(|db| docker::auth::auth_map_for_service(&db, &id).ok())
        .unwrap_or_default();
    let redeploy_auth = if auth_map.is_empty() {
        None
    } else {
        Some(auth_map)
    };

    // Redeploy (with optional --no-cache for force deploy)
    let result = if no_cache {
        docker::deploy_service_stack_no_cache(&state, &id, &stack_name, &yaml, redeploy_auth).await
    } else {
        docker::deploy_service_stack(&state, &id, &stack_name, &yaml, redeploy_auth).await
    };

    let status = if result.is_ok() { "running" } else { "failed" };
    let log_output = match &result {
        Ok(o) => o.clone(),
        Err(e) => format!("{e}"),
    };
    if result.is_ok() {
        // Refresh the stored container name after redeploy so the Logs tab
        // keeps resolving the real docker-compose container.
        crate::deploy::persist_container_name(&state, &id, &stack_name).await;
        // Re-sync port_allocations / services.port from the (possibly changed)
        // compose `ports:` so the API/UI reflect the live bindings.
        crate::deploy::update_ports_from_compose(&state, &id, &yaml);
        if crate::deploy::allocate_ports_from_image(&state, &id, None).await {
            if let Err(e) =
                docker::deploy_service_stack(&state, &id, &stack_name, &yaml, None).await
            {
                tracing::warn!("Publishing image-derived ports for {id}: {e}");
            } else {
                crate::deploy::persist_container_name(&state, &id, &stack_name).await;
            }
        }
        // The create path attaches the project network after a deploy; this one
        // never did, so a stack redeployed from before the compose-level
        // injection stayed on whatever networks it came up with.
        crate::proxy::reconcile_service_networks(&state, &id).await;
        // Rebuild the domain routes from the domains table, as the git
        // pipeline does after every deploy, so a route left pointing at a
        // stale port (the AmneziaWG VPN port) is corrected by a redeploy.
        if let Err(e) = crate::api::domains::regenerate_for_service_routed(&state, &id).await {
            tracing::warn!("Redeploy of {id}: regenerating Traefik routes failed: {e:?}");
        }
    }
    if let Err(e) = &result {
        tracing::warn!("Redeploy of {id} failed: {}", action_failure_summary(e));
    }
    let db = match state.db.lock() {
        Ok(db) => db,
        Err(e) => {
            tracing::error!("Redeploy of {id}: DB lock failed, status not recorded: {e}");
            return;
        }
    };
    record_deployment_log(
        &db,
        &id,
        "redeploy",
        if result.is_ok() { "success" } else { "failed" },
        &log_output,
    );
    // Clear env_dirty on a successful redeploy so the "environment changes not
    // applied" warning disappears; keep it set if the redeploy failed. Mirrors
    // the env-redeploy path in api::env (see `dirty_reset`).
    let dirty_reset = if status == "running" { 0 } else { 1 };
    let _ = db.execute(
        "UPDATE services SET status = ?1, env_dirty = ?2, updated_at = datetime('now') WHERE id = ?3",
        rusqlite::params![status, dirty_reset, id],
    );
}

/// GET /api/v1/resources/{id}/nodes — get cluster node info
pub async fn get_nodes(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Viewer)?;
    let (cluster_mode, cluster_config_json, catalog_id) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT cluster_mode, cluster_config_json, catalog_id FROM services WHERE id = ?1",
            [&id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.resources.resource_not_found",
                &[("id", &id)],
            ))
        })?
    };

    if cluster_mode.as_deref() != Some("cluster") {
        return Ok(Json(serde_json::json!({
            "cluster": false,
            "nodes": [],
        })));
    }

    let config: serde_json::Value = cluster_config_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(serde_json::json!({}));

    let nodes = config["nodes"].as_array().cloned().unwrap_or_default();

    // Failover-capable client connection info. Cluster nodes are reachable only
    // INSIDE the mesh (firewall opens the 10000-20000 band to 10.42.0.0/24 +
    // docker-bridge, not the public internet), so URIs use mesh addresses —
    // usable by in-mesh apps (the typical "DB backend for a Pier service" case).
    let mut connection_uri = serde_json::Value::Null;
    let mut sentinels = serde_json::Value::Null;
    let mut master_set = serde_json::Value::Null;
    match catalog_id.as_deref() {
        Some("mongodb") => {
            // mongodb://m1:p1,m2:p2,.../?replicaSet=rs0 — the driver tracks the
            // current primary across the listed members and survives failover.
            let hosts: Vec<String> = nodes
                .iter()
                .filter_map(|n| {
                    Some(format!(
                        "{}:{}",
                        n["mesh_addr"].as_str()?,
                        n["host_port"].as_u64()?
                    ))
                })
                .collect();
            if !hosts.is_empty() {
                connection_uri = serde_json::Value::String(format!(
                    "mongodb://{}/?replicaSet=rs0",
                    hosts.join(",")
                ));
            }
        }
        Some("redis") => {
            // Clients connect via Sentinel (mesh addr + sentinel port) and ask
            // for `master_set` to discover the current master after a failover.
            let s: Vec<String> = nodes
                .iter()
                .filter_map(|n| {
                    Some(format!(
                        "{}:{}",
                        n["mesh_addr"].as_str()?,
                        n["sentinel_port"].as_u64()?
                    ))
                })
                .collect();
            if !s.is_empty() {
                sentinels = serde_json::json!(s);
                master_set = config["master_set"].clone();
            }
        }
        _ => {}
    }

    Ok(Json(serde_json::json!({
        "cluster": true,
        "catalog_id": catalog_id,
        "node_count": config["node_count"],
        "nodes": config["nodes"],
        "connection_uri": connection_uri,
        "sentinels": sentinels,
        "master_set": master_set,
    })))
}

/// POST /api/v1/resources/{id}/scale — scale cluster up/down
pub async fn scale(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    Json(body): Json<ScaleRequest>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Editor)?;
    let (name, catalog_id, cluster_mode, cluster_config_json, env_json) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT name, catalog_id, cluster_mode, cluster_config_json, env_json FROM services WHERE id = ?1",
            [&id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .map_err(|_| AppError::NotFound(crate::i18n::te_args("errors.resources.resource_not_found", &[("id", &id)])))?
    };

    if cluster_mode.as_deref() != Some("cluster") {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.not_a_cluster",
        )));
    }

    let catalog_id =
        catalog_id.ok_or_else(|| AppError::Internal(anyhow::anyhow!("No catalog_id")))?;

    // Validate against catalog limits
    let cluster_cfg = state
        .catalog
        .iter()
        .find(|i| i.meta.id == catalog_id)
        .and_then(|i| i.cluster.as_ref())
        .ok_or_else(|| {
            AppError::BadRequest(crate::i18n::te(
                "errors.resources.catalog_no_cluster_support",
            ))
        })?;

    if body.node_count < cluster_cfg.min_nodes || body.node_count > cluster_cfg.max_nodes {
        return Err(AppError::BadRequest(crate::i18n::te_args(
            "errors.resources.node_count_range",
            &[
                ("min", &cluster_cfg.min_nodes.to_string()),
                ("max", &cluster_cfg.max_nodes.to_string()),
            ],
        )));
    }

    // Parse existing vars (may be encrypted — decrypt_env_json handles both)
    let decrypted = crate::crypto::decrypt_env_json(env_json.as_deref());
    let vars: HashMap<String, String> = serde_json::from_str(&decrypted).unwrap_or_default();

    // Generate new compose with updated node count
    let new_yaml = cluster_gen::build_cluster_compose(&catalog_id, body.node_count, &vars)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Cluster compose: {e}")))?;

    // Parse old config, update nodes
    let mut config: serde_json::Value = cluster_config_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(serde_json::json!({}));

    let old_count = config["node_count"].as_u64().unwrap_or(0) as usize;

    // Build new nodes list
    let mut nodes: Vec<serde_json::Value> = Vec::new();
    for i in 0..body.node_count {
        let role = if i == 0 { "primary" } else { "replica" };
        let server_id = if i < old_count {
            config["nodes"]
                .get(i)
                .and_then(|n| n["server_id"].as_str())
                .unwrap_or("localhost")
                .to_string()
        } else {
            body.server_id
                .clone()
                .unwrap_or_else(|| "localhost".to_string())
        };
        nodes.push(serde_json::json!({
            "index": i,
            "role": role,
            "server_id": server_id,
        }));
    }
    config["node_count"] = serde_json::json!(body.node_count);
    config["nodes"] = serde_json::json!(nodes);

    let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));

    // Redeploy with new compose
    let _ = docker::compose::down_stack(&stack_name, &state.config).await;
    let deploy_result =
        docker::deploy_service_stack(&state, &id, &stack_name, &new_yaml, None).await;

    let status = if deploy_result.is_ok() {
        "running"
    } else {
        "failed"
    };

    let cluster_json = config.to_string();
    let yaml_clone = new_yaml.clone();
    with_db(&state, |db| {
        let _ = db.execute(
            "UPDATE services SET status = ?1, compose_content = ?2, cluster_config_json = ?3, updated_at = datetime('now') WHERE id = ?4",
            rusqlite::params![status, yaml_clone, cluster_json, id],
        );
        Ok(())
    })?;

    deploy_result.map_err(|e| AppError::Internal(anyhow::anyhow!("Scale failed: {e}")))?;

    Ok(Json(serde_json::json!({
        "ok": true,
        "node_count": body.node_count,
        "status": "running",
    })))
}

// ── Load Balancing (Phase 11.2) ─────────────────────────────────────

const LB_MAX_REPLICAS_PER_SERVICE: i64 = 10;
const LB_PORT_RANGE_START: u16 = 10000;
const LB_PORT_RANGE_END: u16 = 20000;

/// GET /api/v1/resources/{id}/load-balance — current LB config + distribution.
pub async fn get_load_balance(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Viewer)?;
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

    let (replicas, lb_strategy, sticky_cookie, cluster_mode): (
        i64,
        String,
        Option<String>,
        Option<String>,
    ) = db
        .query_row(
            "SELECT replicas, lb_strategy, lb_sticky_cookie, cluster_mode
             FROM services WHERE id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.resources.resource_not_found",
                &[("id", &id)],
            ))
        })?;

    // Canonical local server (bootstrap guarantees one row with is_local=1).
    // Used to resolve NULL/empty server_id and any server_id that no longer
    // exists in `servers` (e.g., legacy service_replicas backfill).
    let local_srv: Option<(String, String)> = db
        .query_row(
            "SELECT id, name FROM servers WHERE is_local = 1 ORDER BY created_at ASC LIMIT 1",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .ok();

    let mut stmt = db.prepare(
        "SELECT r.server_id, r.replica_idx, r.host_port, r.status, r.weight, s.name
         FROM service_replicas r
         LEFT JOIN servers s ON s.id = r.server_id
         WHERE r.service_id = ?1
         ORDER BY r.server_id, r.replica_idx",
    )?;
    // `(server_id?, replica_idx, host_port, status, weight, server_name?)`
    type ReplicaRow = (Option<String>, i64, i64, String, i64, Option<String>);
    let rows: Vec<ReplicaRow> = stmt
        .query_map([&id], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?
        .filter_map(|r| r.ok())
        .collect();

    let mut by_server: std::collections::BTreeMap<String, (String, i64, Vec<serde_json::Value>)> =
        std::collections::BTreeMap::new();
    for (server_id, idx, host_port, status, weight, server_name) in rows {
        // Fall back to the canonical local server id/name when the replica
        // row has NULL/empty server_id or points at a now-deleted server.
        let raw = server_id.unwrap_or_default();
        let (key, display_name) = if let Some(name) = server_name.filter(|_| !raw.is_empty()) {
            (raw, name)
        } else if let Some((lid, lname)) = local_srv.clone() {
            (lid, lname)
        } else {
            (raw, "local".to_string())
        };
        let entry = by_server
            .entry(key)
            .or_insert_with(|| (display_name, weight, Vec::new()));
        entry.2.push(serde_json::json!({
            "idx": idx,
            "host_port": host_port,
            "status": status,
        }));
    }
    let distribution: Vec<serde_json::Value> = by_server
        .into_iter()
        .map(|(server_id, (server_name, weight, replicas))| {
            serde_json::json!({
                "server_id": server_id,
                "server_name": server_name,
                "weight": weight,
                "replicas": replicas,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "replicas": replicas,
        "strategy": lb_strategy,
        "sticky_cookie": sticky_cookie,
        "cluster_mode": cluster_mode,
        "distribution": distribution,
    })))
}

/// POST /api/v1/resources/{id}/load-balance — apply a new LB plan.
///
/// Body: see `LoadBalanceRequest`. Redeploys compose per affected server,
/// rewrites `service_replicas`, and regenerates Traefik dynamic config.
pub async fn load_balance(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    Json(body): Json<LoadBalanceRequest>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Editor)?;
    // ── Step 1. Read service row ──────────────────────────────────
    #[allow(clippy::type_complexity)]
    let (
        name,
        catalog_id,
        env_json,
        network_id,
        current_server_id,
        cluster_mode,
        git_repo_url,
        build_strategy,
        current_image,
    ) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT name, catalog_id, env_json, network_id, server_id, cluster_mode,
                    git_repo_url, build_strategy, image
             FROM services WHERE id = ?1",
            [&id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                ))
            },
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.resources.resource_not_found",
                &[("id", &id)],
            ))
        })?
    };

    if cluster_mode.as_deref() == Some("cluster") {
        return Err(AppError::Conflict(crate::i18n::te(
            "errors.resources.cluster_use_scale",
        )));
    }

    // A git repo deployed with its own compose file scales one of its
    // services inside that file; the rest of this handler is per-container.
    if crate::deploy::compose_scale::is_git_compose(
        git_repo_url.as_deref(),
        build_strategy.as_deref(),
    ) {
        return load_balance_compose(&state, &id, &name, &body).await;
    }

    // Where the replicas' image comes from: a catalog template, or the image
    // Pier built from the service's git repo (Dockerfile / Railpack build
    // pack). A git repo deployed with its own docker-compose file is neither.
    enum ScaleSource {
        Catalog(Box<crate::catalog::CatalogItem>),
        Built(String),
    }
    let builds_image = git_repo_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty())
        && matches!(
            build_strategy.as_deref().unwrap_or("dockerfile"),
            "dockerfile" | "railpack"
        );

    let (source, primary_port_name, primary_port) = if builds_image {
        // `image` reads `git: <url>` until the first build stores a tag.
        let tag = current_image
            .filter(|i| !i.is_empty() && !i.starts_with("git: "))
            .ok_or_else(|| {
                AppError::Conflict(crate::i18n::te("errors.resources.built_not_deployed"))
            })?;
        let port: Option<u16> = {
            let db = state
                .db
                .lock()
                .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
            db.query_row(
                "SELECT container_port FROM port_allocations
                 WHERE service_id = ?1 AND protocol != 'udp' ORDER BY rowid LIMIT 1",
                [&id],
                |row| row.get::<_, i64>(0),
            )
            .ok()
            .map(|p| p as u16)
        };
        let port = port.ok_or_else(|| {
            AppError::Conflict(crate::i18n::te("errors.resources.built_not_deployed"))
        })?;
        (ScaleSource::Built(tag), "primary".to_string(), port)
    } else {
        let catalog_id = catalog_id.ok_or_else(|| {
            AppError::BadRequest(crate::i18n::te(
                "errors.resources.no_catalog_id_lb_unsupported",
            ))
        })?;

        let item = state
            .catalog
            .iter()
            .find(|i| i.meta.id == catalog_id)
            .ok_or_else(|| {
                AppError::BadRequest(crate::i18n::te_args(
                    "errors.resources.catalog_template_not_found",
                    &[("name", &catalog_id)],
                ))
            })?
            .clone();

        // Reject volume-owning templates (v1: risk of corruption with N writers).
        if !item.volumes.is_empty() {
            return Err(AppError::Conflict(crate::i18n::te(
                "errors.resources.named_volumes_no_multireplica",
            )));
        }

        if item.docker.is_none() {
            return Err(AppError::BadRequest(crate::i18n::te(
                "errors.resources.scaling_unsupported_source",
            )));
        }

        // Pick primary container port (first catalog port, deterministic order).
        let mut port_entries: Vec<(&String, &crate::catalog::PortConfig)> =
            item.ports.iter().collect();
        port_entries.sort_by_key(|(k, _)| (*k).clone());
        let (primary_port_name, primary_port) = port_entries
            .first()
            .map(|(k, v)| ((*k).clone(), v.internal))
            .ok_or_else(|| {
                AppError::BadRequest(crate::i18n::te("errors.resources.catalog_no_ports_lb"))
            })?;
        (
            ScaleSource::Catalog(Box::new(item)),
            primary_port_name,
            primary_port,
        )
    };

    // ── Step 2. Parse & normalize request ─────────────────────────
    let strategy_str = body
        .strategy
        .as_deref()
        .unwrap_or("round-robin")
        .to_string();
    let strategy = crate::proxy::config::LbStrategy::parse(&strategy_str).ok_or_else(|| {
        AppError::BadRequest(crate::i18n::te_args(
            "errors.resources.unknown_lb_strategy",
            &[("strategy", &strategy_str)],
        ))
    })?;
    let sticky_cookie = if strategy == crate::proxy::config::LbStrategy::Sticky {
        let c = body
            .sticky_cookie
            .clone()
            .filter(|c| !c.trim().is_empty())
            .unwrap_or_else(|| "PIER_SESSION".to_string());
        Some(c)
    } else {
        None
    };

    let mut distribution: Vec<LoadBalanceSlot> = if body.distribution.is_empty() {
        let total = body.replicas.unwrap_or(1);
        if total < 1 {
            return Err(AppError::BadRequest(crate::i18n::te(
                "errors.resources.replicas_min_one",
            )));
        }
        // Resolve fallback server: services.server_id if it exists, otherwise
        // the canonical local server row. Never use the literal "localhost"
        // — the servers table uses `id='local'`, not `localhost`.
        let server_id = match current_server_id.clone().filter(|s| !s.is_empty()) {
            Some(id) => id,
            None => {
                let db = state
                    .db
                    .lock()
                    .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
                db.query_row(
                    "SELECT id FROM servers WHERE is_local = 1 ORDER BY created_at ASC LIMIT 1",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|_| {
                    AppError::Internal(anyhow::anyhow!(
                        "No local server found; cannot resolve default server_id"
                    ))
                })?
            }
        };
        vec![LoadBalanceSlot {
            server_id,
            replicas: total,
            weight: 1,
        }]
    } else {
        body.distribution.clone()
    };

    // Drop empty slots and validate
    distribution.retain(|s| s.replicas > 0);
    if distribution.is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.no_replicas_requested",
        )));
    }
    let total_replicas: i64 = distribution.iter().map(|s| s.replicas).sum();
    if total_replicas > LB_MAX_REPLICAS_PER_SERVICE {
        return Err(AppError::BadRequest(crate::i18n::te_args(
            "errors.resources.max_replicas_per_service",
            &[("max", &LB_MAX_REPLICAS_PER_SERVICE.to_string())],
        )));
    }

    // Resolve server info once per unique server_id
    let mut server_info: std::collections::HashMap<
        String,
        (String, i64, String, bool, Option<String>),
    > = std::collections::HashMap::new();
    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        for slot in &distribution {
            if server_info.contains_key(&slot.server_id) {
                continue;
            }
            let info = db
                .query_row(
                    "SELECT host, port, agent_token, is_local, agent_tls_fingerprint
                     FROM servers WHERE id = ?1",
                    [&slot.server_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, bool>(3)?,
                            row.get::<_, Option<String>>(4)?,
                        ))
                    },
                )
                .map_err(|_| {
                    AppError::BadRequest(crate::i18n::te_args(
                        "errors.resources.server_not_found",
                        &[("name", &slot.server_id)],
                    ))
                })?;
            server_info.insert(slot.server_id.clone(), info);
        }
    }

    // A built image exists only on the main server, where the pipeline built
    // it; another server could not start a replica of it.
    if matches!(source, ScaleSource::Built(_)) && server_info.values().any(|info| !info.3) {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.built_scale_local_only",
        )));
    }

    // ── Step 3. Reset port allocations + insert N replicas ────────
    let env_vars: HashMap<String, String> = {
        let decrypted = crate::crypto::decrypt_env_json(env_json.as_deref());
        serde_json::from_str(&decrypted).unwrap_or_default()
    };

    let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));
    let network_name = if let Some(net_id) = &network_id {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row("SELECT name FROM networks WHERE id = ?1", [net_id], |row| {
            row.get::<_, String>(0)
        })
        .ok()
    } else {
        None
    };

    let image = match &source {
        ScaleSource::Catalog(item) => {
            crate::catalog::resolve_image(item, &env_vars).unwrap_or_default()
        }
        ScaleSource::Built(tag) => tag.clone(),
    };

    // Allocate N fresh host ports for all replicas across all servers
    let port_specs: Vec<(String, u16)> = (1..=total_replicas)
        .map(|i| (format!("replica_{i}"), primary_port))
        .collect();

    // Snapshot the public-port state so we can restore it on the fresh
    // allocations; `free_ports` below would otherwise drop the is_public
    // + public_port flags entirely.
    let public_snapshot: Option<i64> = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT public_port FROM port_allocations
             WHERE service_id = ?1 AND is_public = 1 AND public_port IS NOT NULL
             LIMIT 1",
            [&id],
            |row| row.get::<_, i64>(0),
        )
        .ok()
    };

    // Ports this service already publishes, and whether it lives on this host.
    //
    // `free_ports` below drops the rows, but the service's containers are
    // still up and still holding those ports — so a host probe would read them
    // as taken and quietly move the service onto different ports every time it
    // is scaled. Exempting them is the same trick `docker::recreate` uses with
    // `our_host_ports`.
    let (own_host_ports, lb_target_is_local): (Vec<u16>, bool) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let mut stmt =
            db.prepare("SELECT host_port FROM port_allocations WHERE service_id = ?1")?;
        let held: Vec<u16> = stmt
            .query_map([&id], |row| row.get::<_, i64>(0).map(|p| p as u16))?
            .filter_map(|r| r.ok())
            .collect();
        let local = current_server_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none_or(|sid| {
                db.query_row("SELECT is_local FROM servers WHERE id = ?1", [sid], |r| {
                    r.get::<_, bool>(0)
                })
                .unwrap_or(true)
            });
        (held, local)
    };

    let allocated_ports: Vec<i64> = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        crate::db::ports::free_ports(&db, &id)
            .map_err(|e| AppError::Internal(anyhow::anyhow!("free_ports: {e}")))?;
        let lb_probe = if lb_target_is_local {
            Some(crate::db::ports::HostProbe {
                exempt: &own_host_ports,
            })
        } else {
            None
        };
        let allocs = crate::db::ports::allocate_ports(
            &db,
            &id,
            &port_specs,
            LB_PORT_RANGE_START,
            LB_PORT_RANGE_END,
            &[],
            true, // replicas must land in the mesh firewall band
            lb_probe,
        )
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
        // Re-apply public flag so the user's toggle survives a scale.
        if let Some(pub_port) = public_snapshot {
            let _ = db.execute(
                "UPDATE port_allocations SET is_public = 1, public_port = ?1
                 WHERE service_id = ?2",
                rusqlite::params![pub_port, id],
            );
        }
        allocs.iter().map(|a| a.host_port).collect()
    };

    // Assign ports to slots: first slot.replicas ports → slot 1, next → slot 2, …
    let mut cursor = 0usize;
    let mut per_server_plan: Vec<(LoadBalanceSlot, Vec<(i64, u16)>)> = Vec::new();
    for slot in &distribution {
        let mut replicas_for_slot: Vec<(i64, u16)> = Vec::new();
        for local_idx in 1..=slot.replicas {
            let host_port = allocated_ports[cursor] as u16;
            cursor += 1;
            replicas_for_slot.push((local_idx, host_port));
        }
        per_server_plan.push((slot.clone(), replicas_for_slot));
    }

    // ── Step 4. Build compose per server, then deploy ──────────────
    let mut deploy_errors: Vec<String> = Vec::new();
    let primary_public = public_snapshot.map(|p| p as u16);
    // The kernel won't allow two containers to bind the same host port, so the
    // public 0.0.0.0 mapping goes to the very first local replica only. HA
    // across replicas for raw TCP needs a real LB, which is out of scope.
    let mut public_pending = primary_public;
    for (slot_idx, (slot, replicas_for_server)) in per_server_plan.iter().enumerate() {
        let _ = slot_idx; // index reserved for future per-slot diagnostics
        let (host, port, agent_token, is_local, tls_fingerprint) = server_info
            .get(&slot.server_id)
            .cloned()
            .expect("server_info populated above");

        let replicas_arg: Vec<crate::catalog::ReplicaSlot> = replicas_for_server
            .iter()
            .map(|(idx, hp)| {
                let pp = if is_local && public_pending.is_some() {
                    public_pending.take()
                } else {
                    None
                };
                (
                    *idx,
                    vec![(primary_port_name.clone(), *hp, primary_port, pp)],
                )
            })
            .collect();

        let yaml = match &source {
            ScaleSource::Catalog(item) => crate::catalog::build_compose_yaml_scaled(
                item,
                &id,
                &name,
                &env_vars,
                &replicas_arg,
                network_name.as_deref(),
                !is_local,
            ),
            ScaleSource::Built(tag) => crate::deploy::build::compose_for_image_replicas(
                &stack_name,
                tag,
                &id,
                network_name.as_deref().unwrap_or("pier-net"),
                &replicas_arg,
            ),
        };

        if is_local {
            let _ = crate::docker::compose::down_stack(&stack_name, &state.config).await;
            match crate::docker::deploy_service_stack(&state, &id, &stack_name, &yaml, None).await {
                Ok(_) => {
                    // The previous container is gone; point the Logs tab and
                    // container discovery at one that exists.
                    crate::deploy::persist_container_name(&state, &id, &stack_name).await;
                }
                Err(e) => deploy_errors.push(format!("{}: {e}", slot.server_id)),
            }
        } else {
            let url = format!(
                "https://{}/api/v1/agent/deploy",
                crate::network::address::authority(&host, port)
            );
            let client = crate::network::agent_client::build_agent_client(
                tls_fingerprint.as_deref(),
                std::time::Duration::from_secs(120),
            )
            .map_err(AppError::Internal)?;
            let payload = serde_json::json!({
                "stack_name": stack_name,
                "compose_yaml": yaml,
            });
            match client
                .post(&url)
                .header("Authorization", format!("Bearer {agent_token}"))
                .json(&payload)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {}
                Ok(resp) => deploy_errors.push(format!(
                    "{}: agent responded {}",
                    slot.server_id,
                    resp.status()
                )),
                Err(e) => deploy_errors.push(format!("{}: {e}", slot.server_id)),
            }
        }
    }

    // ── Step 5. Persist service + replica rows ─────────────────────
    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.execute(
            "UPDATE services SET replicas = ?1, lb_strategy = ?2, lb_sticky_cookie = ?3,
                                 updated_at = datetime('now')
             WHERE id = ?4",
            rusqlite::params![total_replicas, strategy_str, sticky_cookie, id],
        )?;
        // `free_ports` released the old host port; keep the legacy single-port
        // field on one the service still holds.
        if let Some(first) = allocated_ports.first() {
            db.execute(
                "UPDATE services SET port = ?1 WHERE id = ?2",
                rusqlite::params![first, id],
            )?;
        }
        // Start and restart bring a service back from `compose_content`; for a
        // built service that has to be the replica compose just deployed, or
        // a restart would shrink it back to one container.
        if matches!(source, ScaleSource::Built(_)) && deploy_errors.is_empty() {
            let deployed = state
                .config
                .data_dir
                .join("stacks")
                .join(&stack_name)
                .join("docker-compose.yml");
            if let Ok(content) = std::fs::read_to_string(&deployed) {
                db.execute(
                    "UPDATE services SET compose_content = ?1 WHERE id = ?2",
                    rusqlite::params![content, id],
                )?;
            }
        }
        db.execute("DELETE FROM service_replicas WHERE service_id = ?1", [&id])?;
        for (slot, replicas_for_server) in &per_server_plan {
            for (local_idx, host_port) in replicas_for_server {
                let rid = uuid::Uuid::new_v4().to_string();
                let status = if deploy_errors.iter().any(|e| e.starts_with(&slot.server_id)) {
                    "failed"
                } else {
                    "running"
                };
                db.execute(
                    "INSERT INTO service_replicas
                        (id, service_id, server_id, replica_idx, host_port, weight, status)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        rid,
                        id,
                        slot.server_id,
                        local_idx,
                        *host_port as i64,
                        slot.weight,
                        status
                    ],
                )?;
            }
        }
    }

    // ── Step 6. Regenerate the Traefik route from the rows just written ──
    // The same routine runs after every redeploy and domain edit, so they
    // keep the load-balanced route instead of pointing at one container.
    if let Err(e) = crate::api::domains::regenerate_lb_for_service(&state, &id) {
        tracing::warn!("Failed to regenerate Traefik config: {e:?}");
    }

    // Public raw TCP (if any) now lives in each service container's compose
    // `ports:` as a direct Docker binding — the per-replica redeploy above
    // already published the operator-toggled public_port on the first local
    // replica. No Traefik TCP route to regenerate.
    //
    // Caveat: with scaled replicas + raw TCP public, traffic to the public
    // port hits only that one replica (kernel won't let two containers bind
    // the same host port). HA for raw TCP across replicas needs a real LB
    // and is out of scope for this migration.

    // ── Step 7. Log + respond ─────────────────────────────────────
    let output = if deploy_errors.is_empty() {
        format!(
            "LB applied: {} replicas across {} server(s), strategy={}",
            total_replicas,
            per_server_plan.len(),
            strategy_str
        )
    } else {
        format!("LB partial failure: {}", deploy_errors.join("; "))
    };
    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        record_deployment_log(
            &db,
            &id,
            "load_balance",
            if deploy_errors.is_empty() {
                "running"
            } else {
                "failed"
            },
            &output,
        );
    }

    if !deploy_errors.is_empty() {
        return Err(AppError::Internal(anyhow::anyhow!(
            "Scale completed with errors: {}",
            deploy_errors.join("; ")
        )));
    }

    let _ = image; // reserved for future use (image metadata in response)

    Ok(Json(serde_json::json!({
        "ok": true,
        "replicas_total": total_replicas,
        "strategy": strategy_str,
        "sticky_cookie": sticky_cookie,
        "distribution": per_server_plan.iter().map(|(slot, reps)| {
            serde_json::json!({
                "server_id": slot.server_id,
                "replicas": reps.iter().map(|(idx, hp)| serde_json::json!({
                    "idx": idx,
                    "host_port": hp,
                })).collect::<Vec<_>>(),
            })
        }).collect::<Vec<_>>(),
    })))
}

/// `load_balance` for a git service deployed with its own compose file.
///
/// The replicas copy the compose service its domain routes to, inside the
/// stack's own `docker-compose.yml` (see `deploy::compose_scale`), and run on
/// the main server where the stack is built. They publish no host port, so the
/// stack's port allocations stay as they are. Containers that do not change
/// keep running: only the replicas added or removed start or stop.
async fn load_balance_compose(
    state: &SharedState,
    id: &str,
    name: &str,
    body: &LoadBalanceRequest,
) -> AppResult<Json<serde_json::Value>> {
    use crate::deploy::compose_scale;

    let strategy_str = body
        .strategy
        .as_deref()
        .unwrap_or("round-robin")
        .to_string();
    let strategy = crate::proxy::config::LbStrategy::parse(&strategy_str).ok_or_else(|| {
        AppError::BadRequest(crate::i18n::te_args(
            "errors.resources.unknown_lb_strategy",
            &[("strategy", &strategy_str)],
        ))
    })?;
    let sticky_cookie = (strategy == crate::proxy::config::LbStrategy::Sticky).then(|| {
        body.sticky_cookie
            .clone()
            .filter(|c| !c.trim().is_empty())
            .unwrap_or_else(|| "PIER_SESSION".to_string())
    });

    let total: i64 = if body.distribution.is_empty() {
        body.replicas.unwrap_or(1)
    } else {
        body.distribution
            .iter()
            .map(|s| s.replicas)
            .filter(|r| *r > 0)
            .sum()
    };
    if total < 1 {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.replicas_min_one",
        )));
    }
    if total > LB_MAX_REPLICAS_PER_SERVICE {
        return Err(AppError::BadRequest(crate::i18n::te_args(
            "errors.resources.max_replicas_per_service",
            &[("max", &LB_MAX_REPLICAS_PER_SERVICE.to_string())],
        )));
    }

    let local_id: String = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        // The stack and its image are on the main server only.
        for slot in body.distribution.iter().filter(|s| s.replicas > 0) {
            let is_local = db
                .query_row(
                    "SELECT is_local FROM servers WHERE id = ?1",
                    [&slot.server_id],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap_or(false);
            if !is_local {
                return Err(AppError::BadRequest(crate::i18n::te(
                    "errors.resources.built_scale_local_only",
                )));
            }
        }
        db.query_row(
            "SELECT id FROM servers WHERE is_local = 1 ORDER BY created_at ASC LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .map_err(|_| anyhow::anyhow!("No local server found"))?
    };

    let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));
    let stack_dir = state.config.data_dir.join("stacks").join(&stack_name);
    let compose_file = stack_dir.join("docker-compose.yml");
    let current = tokio::fs::read_to_string(&compose_file)
        .await
        .map_err(|_| AppError::Conflict(crate::i18n::te("errors.resources.built_not_deployed")))?;
    let service = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        compose_scale::target_service(&db, id, &current)
    }
    .ok_or_else(|| {
        AppError::BadRequest(crate::i18n::te(
            "errors.resources.compose_scale_needs_domain",
        ))
    })?;

    let yaml = compose_scale::with_replicas(&current, &stack_name, &service, total);
    tokio::fs::write(&compose_file, &yaml)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Write compose file: {e}")))?;
    let up = tokio::process::Command::new("docker")
        .args([
            "compose",
            "-p",
            &stack_name,
            "-f",
            "docker-compose.yml",
            "up",
            "-d",
        ])
        .current_dir(&stack_dir)
        .output()
        .await;
    let failure = match &up {
        Ok(out) if out.status.success() => None,
        Ok(out) => Some(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        Err(e) => Some(e.to_string()),
    };
    if let Some(detail) = failure {
        // Leave the stack file as the running stack is.
        let _ = tokio::fs::write(&compose_file, &current).await;
        if let Ok(db) = state.db.lock() {
            record_deployment_log(&db, id, "load_balance", "failed", &detail);
        }
        return Err(AppError::Internal(anyhow::anyhow!(
            "Scale failed: {detail}"
        )));
    }

    // New replicas join the route only once they listen: routed earlier, they
    // answer 502 while the app starts.
    let replicas = compose_scale::replica_containers(&yaml, &stack_name, &service, total);
    let port = crate::api::domains::build_target_url(state, id, Some(&service), None)
        .ok()
        .and_then(|u| compose_scale::url_port(&u));
    let silent = match port {
        Some(port) => {
            compose_scale::wait_listening(&replicas, port, std::time::Duration::from_secs(90)).await
        }
        None => Vec::new(),
    };

    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.execute(
            "UPDATE services SET replicas = ?1, lb_strategy = ?2, lb_sticky_cookie = ?3,
                                 compose_content = ?4, updated_at = datetime('now')
             WHERE id = ?5",
            rusqlite::params![total, strategy_str, sticky_cookie, yaml, id],
        )?;
        db.execute("DELETE FROM service_replicas WHERE service_id = ?1", [id])?;
        for idx in 1..=total {
            db.execute(
                "INSERT INTO service_replicas
                    (id, service_id, server_id, replica_idx, host_port, weight, status)
                 VALUES (?1, ?2, ?3, ?4, 0, 1, 'running')",
                rusqlite::params![uuid::Uuid::new_v4().to_string(), id, local_id, idx],
            )?;
        }
    }

    if let Err(e) = crate::api::domains::regenerate_for_service(state, id) {
        tracing::warn!("Failed to regenerate Traefik config: {e:?}");
    }

    // Replicas scaled away leave the route first, then stop: Traefik reloads
    // its file within a second, and requests already inside them finish.
    if !compose_scale::stale_replicas(&stack_name, &yaml)
        .await
        .is_empty()
    {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        compose_scale::remove_stale_replicas(&stack_name, &yaml).await;
    }

    let mut output =
        format!("LB applied: {total} replicas of '{service}', strategy={strategy_str}");
    if !silent.is_empty() {
        output.push_str(&format!(
            "; not answering on their port yet: {}",
            silent.join(", ")
        ));
    }
    if let Ok(db) = state.db.lock() {
        record_deployment_log(&db, id, "load_balance", "running", &output);
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "replicas_total": total,
        "strategy": strategy_str,
        "sticky_cookie": sticky_cookie,
        "distribution": [{
            "server_id": local_id,
            "replicas": (1..=total)
                .map(|idx| serde_json::json!({ "idx": idx, "host_port": 0 }))
                .collect::<Vec<_>>(),
        }],
    })))
}

// ── Deployment Logs ─────────────────────────────────────────────────

/// Open a `deployment_logs` row for work that is about to start.
///
/// The table has always supported an in-progress row — `status` defaults to
/// `'pending'` and `finished_at` is nullable — but every writer went through
/// [`record_deployment_log`], which inserts a row that is *already finished*.
/// The consequence was an Action History panel that stayed empty for the whole
/// duration of a deploy: the only row appeared once there was nothing left to
/// watch. On a 15-second Redis pull nobody notices; on a 1.35 GB image it is
/// minutes of a UI that looks broken, and if the deploy never finishes the
/// operator is left with no record of it at all.
/// Condense a failed Docker action into something an operator can act on.
///
/// `docker compose` failures arrive with the whole pull/build transcript
/// attached. That belongs in `deployment_logs`, not in a toast — but the
/// alternative in place until now was `AppError::Internal`, which showed the
/// operator the words "Internal error" and nothing else. Keep the last few
/// non-empty lines, where the reason almost always sits, and cap the length.
fn action_failure_summary(err: &anyhow::Error) -> String {
    const MAX_LINES: usize = 6;
    const MAX_CHARS: usize = 600;

    let text = err.to_string();
    let mut lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.len() > MAX_LINES {
        lines = lines.split_off(lines.len() - MAX_LINES);
    }
    let out = lines.join("\n");

    let len = out.chars().count();
    if len > MAX_CHARS {
        format!("…{}", out.chars().skip(len - MAX_CHARS).collect::<String>())
    } else {
        out
    }
}

fn begin_deployment_log(db: &rusqlite::Connection, service_id: &str, action: &str) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let _ = db.execute(
        "INSERT INTO deployment_logs (id, service_id, action, status, output, started_at, finished_at)
         VALUES (?1, ?2, ?3, 'running', '', datetime('now'), NULL)",
        rusqlite::params![id, service_id, action],
    );
    id
}

/// Replace the output of an open log row, leaving it open.
///
/// Called repeatedly while a deploy streams, so the panel can render progress
/// as it happens. Cheap enough to do on a timer — the row is tiny and SQLite
/// is local — but callers should still throttle: `docker compose` emits many
/// lines per second during a pull.
fn append_deployment_log(db: &rusqlite::Connection, log_id: &str, output: &str) {
    let _ = db.execute(
        "UPDATE deployment_logs SET output = ?1 WHERE id = ?2",
        rusqlite::params![output, log_id],
    );
}

/// Close an open log row with its terminal status.
fn finish_deployment_log(db: &rusqlite::Connection, log_id: &str, status: &str, output: &str) {
    // Same mapping as record_deployment_log: a service that ended up 'running'
    // means the deploy succeeded.
    let deploy_status = match status {
        "running" => "success",
        other => other,
    };
    let _ = db.execute(
        "UPDATE deployment_logs SET status = ?1, output = ?2, finished_at = datetime('now')
         WHERE id = ?3",
        rusqlite::params![deploy_status, output, log_id],
    );
}

/// Record a completed deployment log entry in one shot.
///
/// Still used by every action that finishes fast enough to have nothing worth
/// watching (stop / start / restart / redeploy / load-balance). Deploys go
/// through [`begin_deployment_log`] + [`finish_deployment_log`] instead.
pub(crate) fn record_deployment_log(
    db: &rusqlite::Connection,
    service_id: &str,
    action: &str,
    status: &str,
    output: &str,
) {
    // Map service status to deployment status (running → success)
    let deploy_status = match status {
        "running" => "success",
        other => other,
    };
    let id = uuid::Uuid::new_v4().to_string();
    let _ = db.execute(
        "INSERT INTO deployment_logs (id, service_id, action, status, output, started_at, finished_at)
         VALUES (?1, ?2, ?3, ?4, ?5, datetime('now'), datetime('now'))",
        rusqlite::params![id, service_id, action, deploy_status, output],
    );
}

/// GET /api/v1/resources/{id}/deployment-logs
pub async fn deployment_logs(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Viewer)?;
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let mut stmt = db.prepare(
        "SELECT id, action, status, output, started_at, finished_at
         FROM deployment_logs WHERE service_id = ?1
         ORDER BY started_at DESC LIMIT 50",
    )?;
    let logs: Vec<serde_json::Value> = stmt
        .query_map([&id], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "action": row.get::<_, String>(1)?,
                "status": row.get::<_, String>(2)?,
                "output": row.get::<_, String>(3)?,
                "started_at": row.get::<_, String>(4)?,
                "finished_at": row.get::<_, Option<String>>(5)?,
            }))
        })?
        .filter_map(|r| r.ok())
        .collect();
    Ok(Json(logs))
}

// ── Git Configuration ───────────────────────────────────────────────

/// GET /api/v1/resources/{id}/git — get git config for a service.
pub async fn get_git_config(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Viewer)?;
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

    let config = db
        .query_row(
            "SELECT git_repo_url, git_branch, git_source_id, build_strategy, git_webhook_secret, root_path, watch_paths, compose_path, deploy_strategy, git_tag_pattern, last_deployed_tag
             FROM services WHERE id = ?1",
            [&id],
            |row| {
                Ok(serde_json::json!({
                    "git_repo_url": row.get::<_, Option<String>>(0)?,
                    "git_branch": row.get::<_, Option<String>>(1)?,
                    "git_source_id": row.get::<_, Option<String>>(2)?,
                    "build_strategy": row.get::<_, Option<String>>(3)?,
                    "webhook_secret": row.get::<_, Option<String>>(4)?,
                    "root_path": row.get::<_, Option<String>>(5)?,
                    "watch_paths": row.get::<_, Option<String>>(6)?,
                    "compose_path": row.get::<_, Option<String>>(7)?,
                    "deploy_strategy": row.get::<_, String>(8)?,
                    "git_tag_pattern": row.get::<_, Option<String>>(9)?,
                    "last_deployed_tag": row.get::<_, Option<String>>(10)?,
                }))
            },
        )
        .map_err(|_| AppError::NotFound(crate::i18n::te_args("errors.resources.service_not_found", &[("id", &id)])))?;

    Ok(Json(config))
}

/// GET /api/v1/resources/{id}/git/tags — tags of the service's repository,
/// newest version first. A tag service only gets those its pattern matches.
pub async fn list_git_tags(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Viewer)?;
    let (repo_url, strategy, pattern) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT git_repo_url, deploy_strategy, git_tag_pattern FROM services WHERE id = ?1",
            [&id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.resources.service_not_found",
                &[("id", &id)],
            ))
        })?
    };
    if repo_url.as_deref().unwrap_or("").is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.deployments.git_not_configured",
        )));
    }

    let mut tags = crate::deploy::list_remote_tags(&state, &id)
        .await
        .map_err(|e| AppError::OperationFailed(e.to_string()))?;
    if strategy == git_ref::STRATEGY_TAG {
        if let Some(matcher) = pattern.and_then(|p| git_ref::tag_matcher(&p).ok()) {
            tags.retain(|tag| matcher.is_match(tag));
        }
    }
    Ok(Json(serde_json::json!({ "tags": tags })))
}

/// Minimum length for an operator-supplied webhook secret. Auto-generated ones
/// are 64 hex chars; this floor only constrains values typed by hand, and is
/// set where a secret stops being guessable over a public, rate-limited route.
const MIN_WEBHOOK_SECRET_LEN: usize = 32;

/// PUT /api/v1/resources/{id}/git — configure git source for a service.
pub async fn update_git_config(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    Json(body): Json<UpdateGitConfigRequest>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Editor)?;
    // Webhook secret. A blank value means "not provided" — writing `Some("")`
    // here would land an empty secret in the DB, which the webhook handler
    // treats as "no secret configured" and stops verifying pushes entirely.
    // Anything the caller does supply has to be long enough to be worth
    // verifying, since the webhook route is public: without a floor a user can
    // set the secret to a single character.
    let webhook_secret = match body.webhook_secret.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() => {
            if s.chars().count() < MIN_WEBHOOK_SECRET_LEN {
                return Err(AppError::BadRequest(crate::i18n::te_args(
                    "errors.resources.webhook_secret_too_short",
                    &[("min", &MIN_WEBHOOK_SECRET_LEN.to_string())],
                )));
            }
            s.to_string()
        }
        // 32 random bytes as 64 hex chars.
        _ => {
            hex::encode(uuid::Uuid::new_v4().as_bytes().as_slice())
                + &hex::encode(uuid::Uuid::new_v4().as_bytes().as_slice())
        }
    };

    if let Some(strategy) = body.deploy_strategy.as_deref() {
        if ![git_ref::STRATEGY_BRANCH, git_ref::STRATEGY_TAG].contains(&strategy) {
            return Err(AppError::BadRequest(crate::i18n::te_args(
                "errors.resources.unknown_deploy_strategy",
                &[("v", strategy)],
            )));
        }
    }
    let tag_pattern = body
        .git_tag_pattern
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(pattern) = tag_pattern {
        if git_ref::tag_matcher(pattern).is_err() {
            return Err(AppError::BadRequest(crate::i18n::te_args(
                "errors.resources.invalid_tag_pattern",
                &[("v", pattern)],
            )));
        }
    }

    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

    // Strategy and pattern are kept when a caller does not send them, so a
    // script written before they existed cannot switch a service to branches.
    // Without a pattern a tag service would never deploy.
    let has_pattern = match &body.git_tag_pattern {
        Some(_) => tag_pattern.is_some(),
        None => db
            .query_row(
                "SELECT COALESCE(git_tag_pattern, '') != '' FROM services WHERE id = ?1",
                [&id],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false),
    };
    if body.deploy_strategy.as_deref() == Some(git_ref::STRATEGY_TAG) && !has_pattern {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.tag_pattern_required",
        )));
    }

    // Normalize blank → NULL so an empty root/watch means "repo root" and
    // "watch everything" (the back-compat defaults), not a literal empty path.
    let root_path = body
        .root_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let watch_paths = body
        .watch_paths
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    // Same normalization, and written whatever the strategy is: the pipeline
    // only reads it for `docker-compose`, so keeping it lets an operator flip
    // the strategy back and forth without losing the path they typed.
    let compose_path = body
        .compose_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    let rows = db.execute(
        "UPDATE services SET git_repo_url = ?1, git_branch = ?2, git_source_id = ?3, build_strategy = ?4, git_webhook_secret = ?5, root_path = ?6, watch_paths = ?7, compose_path = ?8,
                deploy_strategy = COALESCE(?10, deploy_strategy), git_tag_pattern = COALESCE(?11, git_tag_pattern),
                updated_at = datetime('now')
         WHERE id = ?9",
        rusqlite::params![
            body.git_repo_url,
            body.git_branch.unwrap_or_else(|| "main".to_string()),
            body.git_source_id,
            body.build_strategy.unwrap_or_else(|| "dockerfile".to_string()),
            webhook_secret,
            root_path,
            watch_paths,
            compose_path,
            id,
            body.deploy_strategy,
            tag_pattern,
        ],
    )?;

    if rows == 0 {
        return Err(AppError::NotFound(crate::i18n::te_args(
            "errors.resources.service_not_found",
            &[("id", &id)],
        )));
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "webhook_secret": webhook_secret,
    })))
}

#[derive(Deserialize)]
pub struct UpdateGitConfigRequest {
    pub git_repo_url: String,
    pub git_branch: Option<String>,
    pub git_source_id: Option<String>,
    pub build_strategy: Option<String>,
    pub webhook_secret: Option<String>,
    /// Monorepo: subdirectory within the repo that becomes the build context
    /// root. Blank/absent → repo root.
    pub root_path: Option<String>,
    /// Monorepo: newline-separated globset patterns; a push redeploys this
    /// service only if a changed file matches. Blank/absent → watch everything.
    pub watch_paths: Option<String>,
    /// Path to the compose file for the `docker-compose` strategy, resolved
    /// relative to `root_path`. May carry a leading `/`. Blank/absent →
    /// `docker-compose.yml` in the build context root.
    pub compose_path: Option<String>,
    /// `branch` (a push to `git_branch` deploys) or `tag` (a pushed tag that
    /// matches `git_tag_pattern` deploys). Absent → unchanged.
    pub deploy_strategy: Option<String>,
    /// Tag name or glob, e.g. `v*`. Absent → unchanged; the `tag` strategy
    /// rejects a blank one.
    pub git_tag_pattern: Option<String>,
}

/// PUT /api/v1/resources/{id}/port-public — toggle public exposure of one
/// service port via direct Bollard container recreate.
///
/// The tumbler no longer touches the docker-compose YAML. Phase 1 flips
/// `port_allocations.is_public/public_port` for the one targeted row; phase 2
/// asks `docker::recreate::recreate_with_port_bindings` to inspect every
/// container labeled `pier.service.id == id`, rebuild `HostConfig.PortBindings`
/// from the fresh DB state and recreate the container. Same ~3 s downtime as
/// before, but works universally for catalog / git+Dockerfile / git+compose /
/// compose-template services because the configuration is read from the live
/// container, not from `compose_content` in the DB.
///
/// Cascade-delete of attached domains is opt-in (`cascade_delete_domains`)
/// and only triggers when this is the *last* public port of the service —
/// i.e. the service is going fully private. While other public ports remain,
/// domains stay untouched.
/// Snapshot of a single `port_allocations` row used both as the target list
/// for the upcoming UPDATE and as the rollback record when the container
/// recreate fails. Captured before any mutation so we can put the DB back
/// into the exact state Bollard last knew about.
struct PortRowSnapshot {
    id: String,
    port_name: String,
    host_port: u16,
    prev_is_public: bool,
    prev_public_port: Option<u16>,
}

/// Compute the `public_port` to write when toggling `is_public` ON.
///
/// Default is the row's `host_port` (the port we allocated from the project's
/// pool), so a public toggle keeps the service reachable on the same port
/// everywhere — internal `127.0.0.1:host_port`, public `0.0.0.0:host_port`.
///
/// The previous behavior in per-port mode fell back to `container_port`,
/// which silently rebound the service to the catalog's standard port
/// (e.g. 6379 for Redis). That broke the project-range invariant and made
/// two same-catalog services across two projects fight over the same public
/// port. `host_port` is the correct fallback in every branch.
///
/// Explicit `ui_public_port > 0` always wins — that's the operator deliberately
/// overriding the default (e.g. publishing on the catalog standard).
fn compute_public_port(
    service_level: bool,
    port_name: &str,
    host_port: u16,
    prev_public_port: Option<u16>,
    ui_public_port: u16,
) -> u16 {
    if service_level {
        if port_name == "primary" && ui_public_port > 0 {
            ui_public_port
        } else if port_name == "primary" {
            host_port
        } else {
            prev_public_port.unwrap_or(host_port)
        }
    } else if ui_public_port > 0 {
        ui_public_port
    } else {
        host_port
    }
}

pub async fn set_port_public(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    Json(body): Json<SetPortPublicRequest>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Editor)?;
    let ui_public_port = body.public_port.unwrap_or(0) as u16;

    // Reconcile DB <-> Docker reality SYNCHRONOUSLY before we read the port
    // rows below. The read path (GET resource detail) now syncs in the
    // background, so this is the load-bearing spot: toggling on top of a
    // stale is_public flag is what crashed the recreate pre-flight on its own
    // docker-proxy. Cheap now that inspects run concurrently; this is a rare,
    // user-initiated path. Best-effort — Docker unreachable is logged only.
    if let Err(e) = crate::docker::port_sync::sync_ports_from_docker(&state, &id).await {
        tracing::warn!("set_port_public {id}: pre-toggle port sync skipped: {e}");
    }

    // ─── Resolve target rows ─────────────────────────────────────────────
    // Two paths:
    //  • `port_id` provided  → operate on that single row (back-compat for
    //    callers that want per-port control).
    //  • `port_id` absent    → service-level toggle: every port of the
    //    service is flipped together. The Public Port input in the UI
    //    targets the *primary* row's public_port; secondary rows get
    //    `public_port = host_port` (declared in compose), or carry over
    //    their previous public_port if the operator had set one.
    let (service_name, targets): (String, Vec<PortRowSnapshot>) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

        let svc_name: String = db
            .query_row("SELECT name FROM services WHERE id = ?1", [&id], |row| {
                row.get(0)
            })
            .map_err(|_| {
                AppError::NotFound(crate::i18n::te_args(
                    "errors.resources.service_not_found",
                    &[("id", &id)],
                ))
            })?;

        let load_row = |row_id: &str| -> AppResult<PortRowSnapshot> {
            db.query_row(
                "SELECT id, port_name, host_port, is_public, public_port \
                 FROM port_allocations WHERE id = ?1",
                [row_id],
                |row| {
                    Ok(PortRowSnapshot {
                        id: row.get(0)?,
                        port_name: row.get(1)?,
                        host_port: row.get::<_, i64>(2)? as u16,
                        prev_is_public: row.get::<_, i64>(3)? != 0,
                        prev_public_port: row.get::<_, Option<i64>>(4)?.map(|p| p as u16),
                    })
                },
            )
            .map_err(|_| {
                AppError::NotFound(crate::i18n::te_args(
                    "errors.resources.port_not_found",
                    &[("id", row_id)],
                ))
            })
        };

        let rows: Vec<PortRowSnapshot> = match body.port_id.as_deref() {
            Some(pid) => {
                let owner: Option<String> = db
                    .query_row(
                        "SELECT service_id FROM port_allocations WHERE id = ?1",
                        [pid],
                        |row| row.get(0),
                    )
                    .ok();
                match owner {
                    Some(svc) if svc == id => {}
                    Some(_) => {
                        return Err(AppError::BadRequest(crate::i18n::te(
                            "errors.resources.port_id_wrong_service",
                        )));
                    }
                    None => {
                        return Err(AppError::NotFound(crate::i18n::te_args(
                            "errors.resources.port_not_found",
                            &[("id", pid)],
                        )))
                    }
                }
                vec![load_row(pid)?]
            }
            None => {
                let ids: Vec<String> = {
                    let mut stmt = db.prepare(
                        "SELECT id FROM port_allocations WHERE service_id = ?1 ORDER BY rowid",
                    )?;
                    let collected: Vec<String> = stmt
                        .query_map([&id], |row| row.get::<_, String>(0))?
                        .filter_map(|r| r.ok())
                        .collect();
                    collected
                };
                if ids.is_empty() {
                    return Err(AppError::NotFound(crate::i18n::te_args(
                        "errors.resources.no_ports_for_resource",
                        &[("id", &id)],
                    )));
                }
                let mut snapshots: Vec<PortRowSnapshot> = Vec::with_capacity(ids.len());
                for pid in &ids {
                    snapshots.push(load_row(pid)?);
                }
                snapshots
            }
        };

        (svc_name, rows)
    };

    let service_level = body.port_id.is_none();
    let target_ids: Vec<String> = targets.iter().map(|r| r.id.clone()).collect();

    // ─── Compute the desired (is_public, public_port) per row ────────────
    // See `compute_public_port` for the rule. is_public=false → all → (0, NULL).
    let updates: Vec<(String, bool, Option<u16>)> = targets
        .iter()
        .map(|row| {
            if !body.is_public {
                return (row.id.clone(), false, None);
            }
            let target_pp = compute_public_port(
                service_level,
                &row.port_name,
                row.host_port,
                row.prev_public_port,
                ui_public_port,
            );
            (row.id.clone(), true, Some(target_pp))
        })
        .collect();

    // ─── Domain cascade check ────────────────────────────────────────────
    // is_public=false: if this op would leave the service with zero public
    // ports AND domains exist, demand explicit confirmation. For service-
    // level toggles we're switching everything off → always check. For
    // per-port toggles we only check when no other public port remains.
    if !body.is_public {
        let zero_publics_after: bool = if service_level {
            true
        } else {
            let pid = &target_ids[0];
            let other_publics: i64 = {
                let db = state
                    .db
                    .lock()
                    .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
                db.query_row(
                    "SELECT COUNT(*) FROM port_allocations \
                     WHERE service_id = ?1 AND is_public = 1 AND id != ?2",
                    rusqlite::params![id, pid],
                    |row| row.get(0),
                )?
            };
            other_publics == 0
        };
        if zero_publics_after {
            // Domains and raw TCP exposure are now independent layers (Coolify
            // model): turning TCP off no longer touches HTTPS routes. The
            // service stays reachable via its domains through Traefik. The
            // cascade_delete_domains flag is kept on the request for back-
            // compat with older clients, but is honoured only when explicitly
            // set — never via 409 prompt. Operators wanting to also tear down
            // domains do so explicitly in the Domains section (deactivate
            // keeps the cert, delete removes the row).
            if body.cascade_delete_domains == Some(true) {
                let domains: Vec<String> = {
                    let db = state
                        .db
                        .lock()
                        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
                    let mut stmt = db.prepare(
                        "SELECT domain FROM domains WHERE service_id = ?1 ORDER BY domain",
                    )?;
                    let rows: Vec<String> = stmt
                        .query_map([&id], |row| row.get::<_, String>(0))?
                        .filter_map(|r| r.ok())
                        .collect();
                    rows
                };
                if !domains.is_empty() {
                    {
                        let db = state
                            .db
                            .lock()
                            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
                        db.execute("DELETE FROM domains WHERE service_id = ?1", [&id])?;
                    }
                    if let Err(e) = crate::proxy::config::regenerate_service_config(
                        &state.config.data_dir,
                        &id,
                        &[],
                        "",
                    ) {
                        tracing::warn!("Failed to remove Traefik config for {id}: {e}");
                    }
                    tracing::info!(
                        "Cascade-deleted {} domain(s) for {id}: {:?}",
                        domains.len(),
                        domains
                    );
                }
            }
        } else {
            tracing::debug!(
                "Port-public toggle off for {id}/{}: other public port(s) remain, \
                 leaving domains untouched",
                target_ids[0]
            );
        }
    }

    // ─── Conflict check on every target public_port ──────────────────────
    // Reject if any port outside our target set already publishes the same
    // public_port. Two `0.0.0.0:N:*` bindings on the same N is exactly the
    // "address already in use" Docker would throw at recreate time.
    if body.is_public {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        // Collect target_ids placeholders for the NOT-IN list. We keep this
        // simple with a runtime-built SQL string; ids are uuids generated
        // by us, not user input, so concatenation is safe here.
        let placeholders: String = (0..target_ids.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(",");
        for (_, is_public, target_pp) in &updates {
            if !*is_public {
                continue;
            }
            let Some(pp) = *target_pp else { continue };
            let sql = format!(
                "SELECT service_id, id FROM port_allocations \
                 WHERE is_public = 1 AND public_port = ?1 AND id NOT IN ({placeholders}) \
                 LIMIT 1",
            );
            let mut stmt = db.prepare(&sql)?;
            let mut params: Vec<Box<dyn rusqlite::ToSql>> =
                Vec::with_capacity(target_ids.len() + 1);
            params.push(Box::new(pp as i64));
            for tid in &target_ids {
                params.push(Box::new(tid.clone()));
            }
            let conflict: Option<(String, String)> = stmt
                .query_row(
                    rusqlite::params_from_iter(params.iter().map(|p| &**p)),
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .ok();
            if let Some((other_svc, _)) = conflict {
                let msg = if other_svc == id {
                    crate::i18n::te_args(
                        "errors.resources.port_exposed_by_own_port",
                        &[("port", &pp.to_string())],
                    )
                } else {
                    crate::i18n::te_args(
                        "errors.resources.port_exposed_by_other_service",
                        &[("port", &pp.to_string()), ("service", &other_svc)],
                    )
                };
                return Err(AppError::Conflict(msg));
            }
        }
    }

    // ─── Flip DB rows ────────────────────────────────────────────────────
    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        for (pid, is_public, target_pp) in &updates {
            if *is_public {
                db.execute(
                    "UPDATE port_allocations SET is_public = 1, public_port = ?1 WHERE id = ?2",
                    rusqlite::params![target_pp.map(|p| p as i64), pid],
                )?;
            } else {
                // Preserve public_port across toggle OFF — operators expect
                // the input to remember what they typed so the next toggle
                // ON uses the same port. Round 6 fixed port_sync but this
                // path was still hardcoding NULL.
                db.execute(
                    "UPDATE port_allocations SET is_public = 0 WHERE id = ?1",
                    [pid],
                )?;
            }
        }
    }

    // ─── Recreate the container via Bollard ──────────────────────────────
    // Reads the live ContainerConfig + HostConfig via inspect, swaps in new
    // PortBindings/ExposedPorts derived from the freshly updated
    // port_allocations rows, then stop+remove+create+start.
    match crate::docker::recreate::recreate_with_port_bindings(&state, &id).await {
        Ok(()) => {
            // Sync the on-disk + DB-stored compose YAML to match the new
            // is_public state. Idempotent (deploy::inject_ports_into_yaml
            // strips any existing `ports:` block before re-injecting), so
            // safe to run for catalog AND git/compose services. Failure
            // here is non-fatal — the container is already recreated with
            // the right bindings; only the YAML drift gets logged.
            if let Err(e) = sync_compose_after_port_toggle(&state, &id).await {
                tracing::warn!("post-toggle compose sync failed for {id}: {e}");
            }
            let primary_pp: Option<u16> = updates
                .iter()
                .zip(targets.iter())
                .find_map(|((_, is_pub, pp), row)| {
                    if *is_pub && row.port_name == "primary" {
                        *pp
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    updates
                        .iter()
                        .find_map(|(_, is_pub, pp)| if *is_pub { *pp } else { None })
                });
            // Name the ports instead of counting rows. `updates` is built by
            // mapping over `targets` in order, so the zip lines each new state
            // up with the snapshot taken before the flip — which gives the
            // "was:" half for free and makes an operator-chosen public port
            // visible the moment it lands.
            let rows_desc: String = updates
                .iter()
                .zip(targets.iter())
                .map(|((_, is_pub, pp), row)| {
                    let now = match (*is_pub, pp) {
                        (true, Some(p)) => p.to_string(),
                        (true, None) => "?".to_string(),
                        (false, _) => "off".to_string(),
                    };
                    let was = match (row.prev_is_public, row.prev_public_port) {
                        (true, Some(p)) => p.to_string(),
                        (true, None) => "?".to_string(),
                        (false, _) => "off".to_string(),
                    };
                    format!(
                        "{} {now} (host_port {}, was: {was})",
                        row.port_name, row.host_port
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            if body.is_public {
                tracing::info!("Public port(s) enabled for {id} ({service_name}): {rows_desc}");
            } else {
                tracing::info!("Public port(s) disabled for {id} ({service_name}): {rows_desc}");
            }
            Ok(Json(serde_json::json!({
                "ok": true,
                "is_public": body.is_public,
                "public_port": primary_pp,
            })))
        }
        Err(e) => {
            // Recreate failed — restore every target row to the snapshot
            // we took before any UPDATE, so UI and reality stay in sync.
            if let Ok(db) = state.db.lock() {
                for row in &targets {
                    let _ = if row.prev_is_public {
                        db.execute(
                            "UPDATE port_allocations SET is_public = 1, public_port = ?1 \
                             WHERE id = ?2",
                            rusqlite::params![row.prev_public_port.map(|p| p as i64), row.id],
                        )
                    } else {
                        // Restore the snapshot's public_port too — hardcoding
                        // NULL here would erase the operator's saved choice
                        // even when the toggle attempt failed. prev_public_port
                        // is None when the service never had one (UPDATE
                        // writes NULL); Some(p) when the operator had
                        // previously chosen p (UPDATE preserves it).
                        db.execute(
                            "UPDATE port_allocations SET is_public = 0, public_port = ?1 \
                             WHERE id = ?2",
                            rusqlite::params![row.prev_public_port.map(|p| p as i64), &row.id],
                        )
                    };
                }
            }
            // A failure after stop+remove leaves the service down while the
            // row still says `running`. Pre-flight failures happen before the
            // container is touched, so ask Docker rather than assuming.
            if !service_has_running_container(&state, &id).await {
                if let Ok(db) = state.db.lock() {
                    let _ = db.execute(
                        "UPDATE services SET status = 'failed', updated_at = datetime('now') WHERE id = ?1",
                        [&id],
                    );
                }
                tracing::error!(
                    "Port-public toggle for {id} left the service without a running container"
                );
            }
            tracing::error!("Port-public toggle for {id} failed; DB rolled back: {e}");
            Err(AppError::Internal(anyhow::anyhow!(
                "Failed to apply public port: {e}"
            )))
        }
    }
}

#[derive(Deserialize)]
pub struct SetPortProtocolRequest {
    /// `port_allocations.id` of the port to change.
    pub port_id: String,
    /// `tcp`, `udp` or `both`.
    pub protocol: String,
}

/// PUT /api/v1/resources/{id}/port-protocol — publish a port over TCP, UDP
/// or both. Applied like the public toggle: rewrite the row, recreate the
/// container with the new bindings, then sync the stored compose YAML.
/// Ports declared by a catalog template keep the template's protocol.
pub async fn set_port_protocol(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    Json(body): Json<SetPortProtocolRequest>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Editor)?;
    let protocol = body.protocol.trim().to_ascii_lowercase();
    if !matches!(protocol.as_str(), "tcp" | "udp" | "both") {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.invalid_port_protocol",
        )));
    }

    let (port_name, container_port, prev_protocol, catalog_id) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT pa.port_name, pa.container_port, pa.protocol, s.catalog_id \
             FROM port_allocations pa JOIN services s ON s.id = pa.service_id \
             WHERE pa.id = ?1 AND pa.service_id = ?2",
            rusqlite::params![body.port_id, id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .map_err(|_| {
            AppError::BadRequest(crate::i18n::te("errors.resources.port_id_wrong_service"))
        })?
    };

    // A catalog template declares its own ports (e.g. the AmneziaWG VPN port
    // is UDP); changing them would fight every template-driven redeploy.
    let template_port = catalog_id
        .as_deref()
        .and_then(|cid| state.catalog.iter().find(|i| i.meta.id == cid))
        .is_some_and(|item| item.ports.contains_key(&port_name));
    if template_port {
        return Err(AppError::BadRequest(crate::i18n::te_args(
            "errors.resources.port_protocol_fixed",
            &[("port", &container_port.to_string())],
        )));
    }
    let on_remote = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        service_on_remote_server(&db, &id)
    };
    if on_remote {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.port_protocol_remote",
        )));
    }
    if prev_protocol == protocol {
        return Ok(Json(serde_json::json!({"ok": true, "protocol": protocol})));
    }

    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.execute(
            "UPDATE port_allocations SET protocol = ?1 WHERE id = ?2",
            rusqlite::params![protocol, body.port_id],
        )?;
    }

    match crate::docker::recreate::recreate_with_port_bindings(&state, &id).await {
        Ok(()) => {
            if let Err(e) = sync_compose_after_port_toggle(&state, &id).await {
                tracing::warn!("post-protocol compose sync failed for {id}: {e}");
            }
            tracing::info!(
                "Port protocol for {id} {port_name} ({container_port}): {prev_protocol} -> {protocol}"
            );
            Ok(Json(serde_json::json!({"ok": true, "protocol": protocol})))
        }
        Err(e) => {
            if let Ok(db) = state.db.lock() {
                let _ = db.execute(
                    "UPDATE port_allocations SET protocol = ?1 WHERE id = ?2",
                    rusqlite::params![prev_protocol, body.port_id],
                );
            }
            if !service_has_running_container(&state, &id).await {
                if let Ok(db) = state.db.lock() {
                    let _ = db.execute(
                        "UPDATE services SET status = 'failed', updated_at = datetime('now') WHERE id = ?1",
                        [&id],
                    );
                }
            }
            tracing::error!("Port protocol change for {id} failed; DB rolled back: {e}");
            Err(AppError::Internal(anyhow::anyhow!(
                "Failed to apply port protocol: {e}"
            )))
        }
    }
}

/// True when the service is placed on a remote (agent) server. The port
/// protocol switch and the pgvector switch work on the core's own Docker
/// (recreate, exec, env redeploy), so they would miss — or worse, redeploy
/// locally — a service that lives on an agent.
pub(crate) fn service_on_remote_server(db: &rusqlite::Connection, service_id: &str) -> bool {
    db.query_row(
        "SELECT srv.is_local FROM services s JOIN servers srv ON srv.id = s.server_id          WHERE s.id = ?1",
        [service_id],
        |r| r.get::<_, bool>(0),
    )
    .is_ok_and(|local| !local)
}

/// Re-inject ports into the stored compose YAML so the source of truth on
/// disk (and in `services.compose_content`) matches what the live container
/// is publishing after a public-toggle. Without this, the next deploy would
/// undo the toggle: `inject_ports_from_db` runs at deploy time but the
/// operator-authored ports block in YAML survived previous toggles and
/// `docker compose up` was non-deterministic about which block to honour.
///
/// For services without `compose_content` (rare) or where the rewrite is a
/// no-op, this returns Ok without touching anything. On-disk write is
/// best-effort — a missing stacks dir or write failure logs at warn and
/// doesn't propagate (the DB row carries the canonical YAML for the next
/// deploy anyway).
async fn sync_compose_after_port_toggle(
    state: &SharedState,
    service_id: &str,
) -> anyhow::Result<()> {
    let (compose_content_opt, svc_name): (Option<String>, String) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT compose_content, name FROM services WHERE id = ?1",
            [service_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
    };

    let Some(compose_content) = compose_content_opt.filter(|s| !s.is_empty()) else {
        return Ok(()); // No compose stored — nothing to sync.
    };

    let rows: Vec<crate::deploy::PortRow> = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let mut stmt = db.prepare(
            "SELECT compose_service, container_port, is_public, host_port, public_port, protocol \
             FROM port_allocations WHERE service_id = ?1 ORDER BY rowid",
        )?;
        let iter = stmt.query_map([service_id], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, i64>(1)? as u16,
                row.get::<_, i64>(2)? != 0,
                row.get::<_, i64>(3)? as u16,
                row.get::<_, Option<i64>>(4)?.map(|p| p as u16),
                row.get::<_, String>(5)?,
            ))
        })?;
        let out: Vec<crate::deploy::PortRow> = iter.filter_map(|r| r.ok()).collect();
        out
    };

    let new_yaml = crate::deploy::inject_ports_into_yaml(&compose_content, &rows);
    if new_yaml == compose_content {
        return Ok(()); // No-op — DB and inject already agree.
    }

    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.execute(
            "UPDATE services SET compose_content = ?1, updated_at = datetime('now') WHERE id = ?2",
            rusqlite::params![new_yaml, service_id],
        )?;
    }

    // Mirror to the on-disk stacks file (where `docker compose up` reads
    // from). Pier's convention: stacks/pier-{slug}/docker-compose.yml.
    let stack_name = format!("pier-{}", svc_name.to_lowercase().replace(' ', "-"));
    let compose_path = state
        .config
        .data_dir
        .join("stacks")
        .join(&stack_name)
        .join("docker-compose.yml");
    if compose_path.exists() {
        if let Err(e) = std::fs::write(&compose_path, &new_yaml) {
            tracing::warn!("compose sync: write to {compose_path:?} failed: {e}");
        }
    }

    // `rows` is exactly what `inject_ports_into_yaml` just wrote, so logging
    // it tells the operator what the compose file now claims — the place
    // where a stale ports: block used to silently disagree with Docker.
    let ports_desc: String = rows
        .iter()
        .map(
            |(compose_svc, container_port, is_public, _host_port, public_port, protocol)| {
                let prefix = compose_svc
                    .as_deref()
                    .map(|s| format!("{s}/"))
                    .unwrap_or_default();
                let proto = crate::db::ports::docker_protocols(protocol).join("+");
                match (*is_public, public_port) {
                    (true, Some(pp)) => {
                        format!("{prefix}0.0.0.0:{pp}->{container_port}/{proto}")
                    }
                    _ => format!("{prefix}private->{container_port}/{proto}"),
                }
            },
        )
        .collect::<Vec<_>>()
        .join(", ");
    tracing::info!(
        "post-toggle compose sync: rewrote ports: block for {service_id} ({svc_name}): {ports_desc}"
    );
    Ok(())
}

// `rebuild_and_redeploy_for_port_toggle` was removed in favour of
// `crate::docker::recreate::recreate_with_port_bindings` — the new path is
// Engine-API-only (no docker compose), works universally regardless of
// compose_content state in the DB, and was approved by the operator after
// the four-iteration strip+inject saga.

#[derive(Deserialize)]
pub struct SetPortPublicRequest {
    pub is_public: bool,
    pub public_port: Option<i64>,
    /// When `is_public=false` and the service has attached domains, the request
    /// is rejected with 409 unless this is `Some(true)`. If true, all domains
    /// for the service are deleted (and their Traefik routes torn down) before
    /// the public TCP port is disabled.
    #[serde(default)]
    pub cascade_delete_domains: Option<bool>,
    /// Target a specific `port_allocations.id`. Required for services with
    /// more than one port; for single-port services it may be omitted and the
    /// only port is used. Wrong service_id ⇒ 404; multi-port + missing ⇒ 400.
    #[serde(default)]
    pub port_id: Option<String>,
}

/// GET /api/v1/resources/{id}/git-compose — fetch the live docker-compose.yml
/// directly from the configured git repo (HEAD of the branch). The file is
/// returned verbatim — no `strip_compose_ports`, no version munging — so the
/// UI can show users exactly what they wrote.
pub async fn get_git_compose(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Viewer)?;
    let yaml = crate::deploy::fetch_compose_from_git(&state, &id)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Fetch compose: {e}")))?;
    Ok(Json(serde_json::json!({ "yaml": yaml })))
}

/// GET /api/v1/resources/{id}/compose-services — enumerate the compose
/// services declared in this resource's docker-compose.yml. Used by the UI
/// to render per-service "Domains for {service}" inputs when a stack hosts
/// multiple containers.
///
/// Reads from the live git file (so the UI reflects what's actually
/// deployable now, not what was deployed last). Falls back to the saved
/// compose_content for non-git resources.
pub async fn get_compose_services(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Viewer)?;
    // The compose that is deployed comes first: it names the containers that
    // actually run, and reading it is instant, where the git copy costs a full
    // clone on every open of the Logs or Domains tab. Git is only asked when
    // nothing was deployed yet.
    let stored: Option<String> = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT compose_content FROM services WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )
        .ok()
        .flatten()
    };
    let yaml = match stored.filter(|y| !y.trim().is_empty()) {
        Some(y) => y,
        None => crate::deploy::fetch_compose_from_git(&state, &id)
            .await
            .unwrap_or_default(),
    };

    // Resource name → compose project slug. Used to synthesize the real
    // docker-compose container name (`pier-{slug}-{service}-1`) for services
    // that don't declare an explicit `container_name:`, so the Logs tab's
    // per-service selector resolves a name Docker actually created.
    let stack_slug: String = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row("SELECT name FROM services WHERE id = ?1", [&id], |row| {
            row.get::<_, String>(0)
        })
        .ok()
        .map(|n| format!("pier-{}", n.to_lowercase().replace(' ', "-")))
        .unwrap_or_default()
    };

    // Resolve `${VAR}` in compose ports using the service's stored env_json,
    // matching deploy-time substitution. Otherwise the UI shows ports as
    // missing for services declared as `${PORT}:3401` etc.
    let env = crate::deploy::load_env_map(&state, &id);
    // Replicas of a scaled service are copies, not services of the stack.
    let yaml = crate::deploy::compose_scale::without_replicas(&yaml);
    let services = crate::deploy::parse_compose_services(&yaml, &env);
    let items: Vec<serde_json::Value> = services
        .into_iter()
        .map(|s| {
            let container_name = if !s.container_name.is_empty() {
                serde_json::Value::String(s.container_name)
            } else if !stack_slug.is_empty() {
                serde_json::Value::String(format!("{stack_slug}-{}-1", s.name))
            } else {
                serde_json::Value::Null
            };
            serde_json::json!({
                "name": s.name,
                "container_name": container_name,
                "ports": s.ports.iter().map(|(h, c)| serde_json::json!({ "host": h, "container": c })).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(Json(items))
}

/// POST /api/v1/resources/{id}/reload-compose — re-read the compose file from
/// git, refresh `port_allocations`, and reconcile Traefik TCP routes. Does
/// NOT rebuild the container — only the port topology + proxy config are
/// updated. Useful when only `ports:` changed in git and the user wants the
/// new mapping reflected without a full redeploy.
pub async fn reload_compose(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Editor)?;
    let yaml = crate::deploy::reload_compose_ports(&state, &id)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Reload compose: {e}")))?;
    Ok(Json(serde_json::json!({ "ok": true, "yaml": yaml })))
}

/// PUT /api/v1/resources/{id}/network — change network assignment.
pub async fn set_network(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    Json(body): Json<SetNetworkRequest>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Editor)?;
    // Resolve network name
    let network_name = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let name: String = db
            .query_row(
                "SELECT name FROM networks WHERE id = ?1",
                [&body.network_id],
                |row| row.get(0),
            )
            .map_err(|_| {
                AppError::NotFound(crate::i18n::te_args(
                    "errors.resources.network_not_found",
                    &[("name", &body.network_id)],
                ))
            })?;
        db.execute(
            "UPDATE services SET network_id = ?1, updated_at = datetime('now') WHERE id = ?2",
            rusqlite::params![body.network_id, id],
        )?;
        name
    };

    // Regenerate compose YAML with new network
    let (name, yaml, _catalog_id) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT name, compose_content, catalog_id FROM services WHERE id = ?1",
            [&id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.resources.resource_not_found",
                &[("id", &id)],
            ))
        })?
    };

    if let Some(yaml) = yaml {
        // Replace network references in compose YAML
        let new_yaml = replace_network_in_compose(&yaml, &network_name);

        // Save and redeploy
        {
            let db = state
                .db
                .lock()
                .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
            db.execute(
                "UPDATE services SET compose_content = ?1, updated_at = datetime('now') WHERE id = ?2",
                rusqlite::params![new_yaml, id],
            )?;
        }

        let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));
        let _ = docker::compose::down_stack(&stack_name, &state.config).await;
        let result = docker::deploy_service_stack(&state, &id, &stack_name, &new_yaml, None).await;

        let status = if result.is_ok() { "running" } else { "failed" };
        {
            let db = state
                .db
                .lock()
                .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
            let _ = db.execute(
                "UPDATE services SET status = ?1, updated_at = datetime('now') WHERE id = ?2",
                rusqlite::params![status, id],
            );
        }
        result?;
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "network_id": body.network_id,
        "network_name": network_name,
    })))
}

/// Replace network references in compose YAML with a new network name.
fn replace_network_in_compose(yaml: &str, new_network: &str) -> String {
    // Rebuild the networks section at the end of the YAML
    let lines: Vec<&str> = yaml.lines().collect();

    // Find where top-level "networks:" starts and remove everything after it
    let mut cut_at = lines.len();
    let mut in_service_networks = false;
    let mut service_net_start = 0;
    let mut service_net_end = 0;

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        // Top-level networks: section (not indented)
        if trimmed == "networks:" && !line.starts_with(' ') {
            cut_at = i;
            break;
        }
        // Service-level networks: (indented with 4 spaces)
        if trimmed == "networks:" && line.starts_with("    ") && !line.starts_with("      ") {
            in_service_networks = true;
            service_net_start = i;
        } else if in_service_networks {
            if trimmed.starts_with("- ") {
                service_net_end = i + 1;
            } else {
                in_service_networks = false;
            }
        }
    }

    // Rebuild service-level networks
    if service_net_start > 0 {
        let mut new_lines: Vec<String> = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if i == service_net_start {
                new_lines.push("    networks:".to_string());
                new_lines.push(format!("      - {new_network}"));
                if new_network != "pier-net" {
                    new_lines.push("      - pier-net".to_string());
                }
            } else if i > service_net_start && i < service_net_end {
                continue; // skip old network lines
            } else if i >= cut_at {
                continue; // skip old top-level networks section
            } else {
                new_lines.push(line.to_string());
            }
        }

        // Add top-level networks section
        new_lines.push("networks:".to_string());
        new_lines.push(format!("  {new_network}:"));
        new_lines.push("    external: true".to_string());
        if new_network != "pier-net" {
            new_lines.push("  pier-net:".to_string());
            new_lines.push("    external: true".to_string());
        }

        return new_lines.join("\n");
    }

    // Fallback: just append networks section
    let mut result: String = lines[..cut_at].join("\n");
    result.push_str(&format!(
        "\nnetworks:\n  {new_network}:\n    external: true\n"
    ));
    if new_network != "pier-net" {
        result.push_str("  pier-net:\n    external: true\n");
    }
    result
}

#[derive(Deserialize)]
pub struct SetNetworkRequest {
    pub network_id: String,
}

#[derive(Deserialize)]
pub struct UpdateSettingsRequest {
    pub auto_deploy: Option<bool>,
    pub force_https: Option<bool>,
    pub inject_init: Option<bool>,
}

/// PUT /api/v1/resources/{id}/settings — update advanced settings.
pub async fn update_settings(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    Json(body): Json<UpdateSettingsRequest>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Editor)?;
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

    if let Some(auto_deploy) = body.auto_deploy {
        db.execute(
            "UPDATE services SET auto_deploy = ?1 WHERE id = ?2",
            rusqlite::params![auto_deploy, id],
        )?;
    }
    if let Some(force_https) = body.force_https {
        db.execute(
            "UPDATE services SET force_https = ?1 WHERE id = ?2",
            rusqlite::params![force_https, id],
        )?;
    }
    if let Some(inject_init) = body.inject_init {
        db.execute(
            "UPDATE services SET inject_init = ?1 WHERE id = ?2",
            rusqlite::params![inject_init, id],
        )?;
    }

    Ok(Json(serde_json::json!({"ok": true})))
}

#[derive(Deserialize)]
pub struct RenameRequest {
    pub name: String,
}

/// PUT /api/v1/resources/{id}/rename — rename a service (restarts container).
pub async fn rename(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    Json(body): Json<RenameRequest>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Editor)?;
    let new_name = body.name.trim().to_lowercase().replace(' ', "-");

    if new_name.is_empty()
        || !new_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.name_invalid_chars",
        )));
    }

    let old_name = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row("SELECT name FROM services WHERE id = ?1", [&id], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.resources.resource_not_found",
                &[("id", &id)],
            ))
        })?
    };

    if old_name == new_name {
        return Ok(Json(serde_json::json!({"ok": true, "name": new_name})));
    }

    let old_stack = format!("pier-{}", old_name.to_lowercase().replace(' ', "-"));
    let new_stack = format!("pier-{new_name}");

    tracing::info!(
        "Renaming resource '{old_name}' → '{new_name}' (stack: {old_stack} → {new_stack})"
    );

    // 1. Stop old stack
    let _ = docker::compose::down_stack(&old_stack, &state.config).await;

    // 2. Read compose YAML and update container_name
    let stack_dir = state.config.data_dir.join("stacks").join(&old_stack);
    let compose_file = stack_dir.join("docker-compose.yml");
    let mut yaml = if compose_file.exists() {
        std::fs::read_to_string(&compose_file).unwrap_or_default()
    } else {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT compose_content FROM services WHERE id = ?1",
            [&id],
            |row| row.get::<_, Option<String>>(0),
        )
        .unwrap_or(None)
        .unwrap_or_default()
    };

    if yaml.is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.no_compose_content_for_service",
        )));
    }

    // Replace container_name
    yaml = yaml.replace(
        &format!("container_name: {old_stack}"),
        &format!("container_name: {new_stack}"),
    );

    // 3. Move stack directory
    let new_stack_dir = state.config.data_dir.join("stacks").join(&new_stack);
    if stack_dir.exists() {
        if let Err(e) = std::fs::rename(&stack_dir, &new_stack_dir) {
            tracing::warn!("Could not rename stack dir: {e}, will create new");
            let _ = std::fs::create_dir_all(&new_stack_dir);
        }
    } else {
        let _ = std::fs::create_dir_all(&new_stack_dir);
    }

    // 4. Update DB
    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.execute(
            "UPDATE services SET name = ?1, compose_content = ?2, updated_at = datetime('now') WHERE id = ?3",
            rusqlite::params![new_name, yaml, id],
        )?;
    }

    // 5. Deploy with new name
    match docker::deploy_service_stack(&state, &id, &new_stack, &yaml, None).await {
        Ok(out) => tracing::info!("Stack {new_stack} deployed: {out}"),
        Err(e) => {
            tracing::error!("Failed to deploy renamed stack {new_stack}: {e}");
            return Err(AppError::Internal(anyhow::anyhow!(
                "Deploy after rename failed: {e}"
            )));
        }
    }

    Ok(Json(serde_json::json!({"ok": true, "name": new_name})))
}

#[cfg(test)]
mod tests {

    // ─── compose_networks_blocks ─────────────────────────────────────────
    //
    // A container joins a network only when the network is listed under its
    // OWN `networks:`. Declaring it at the top level attaches nothing — which
    // is how services built from a Dockerfile or a git repo ended up alone on
    // their compose default network, invisible to Traefik, serving 502 from
    // their own domain until the next restart of Pier.

    use super::compose_networks_blocks;

    #[test]
    fn networks_default_lists_pier_net_on_the_service() {
        let (service, top) = compose_networks_blocks("pier-net");
        assert_eq!(service, "    networks:\n      - pier-net\n");
        assert_eq!(top, "networks:\n  pier-net:\n    external: true\n");
        // No duplicate entry when the project network *is* pier-net.
        assert_eq!(service.matches("pier-net").count(), 1);
    }

    #[test]
    fn networks_project_net_still_attaches_pier_net() {
        let (service, top) = compose_networks_blocks("proj-alpha");
        assert!(
            service.contains("      - proj-alpha\n") && service.contains("      - pier-net\n"),
            "the service must join both, got: {service}"
        );
        assert!(top.contains("  proj-alpha:\n    external: true\n"));
        assert!(top.contains("  pier-net:\n    external: true\n"));
    }
    use super::compute_public_port;

    // Per-port toggle with no UI public port specified must default to the
    // allocated host_port — not to the container's standard port. This is
    // the regression test for the redis-stuck-on-6379 bug.
    #[test]
    fn per_port_no_ui_public_defaults_to_host_port() {
        let pp = compute_public_port(false, "primary", 3051, None, 0);
        assert_eq!(pp, 3051);
    }

    #[test]
    fn per_port_with_ui_public_uses_ui_value() {
        let pp = compute_public_port(false, "primary", 3051, None, 8080);
        assert_eq!(pp, 8080);
    }

    #[test]
    fn per_port_ignores_prev_public_port() {
        // Per-port mode rewrites whatever is asked for; prev value is not
        // a fallback because the caller is targeting this row explicitly.
        let pp = compute_public_port(false, "secondary", 3051, Some(9999), 0);
        assert_eq!(pp, 3051);
    }

    #[test]
    fn service_level_primary_no_ui_uses_host_port() {
        let pp = compute_public_port(true, "primary", 3051, None, 0);
        assert_eq!(pp, 3051);
    }

    #[test]
    fn service_level_primary_with_ui_uses_ui_value() {
        let pp = compute_public_port(true, "primary", 3051, None, 6379);
        assert_eq!(pp, 6379);
    }

    #[test]
    fn service_level_secondary_uses_prev_public_port() {
        // Carry over a previously-set value so multi-port stacks don't lose
        // their per-port public ports when the operator flips service-level.
        let pp = compute_public_port(true, "api", 3052, Some(8080), 0);
        assert_eq!(pp, 8080);
    }

    #[test]
    fn service_level_secondary_no_prev_uses_host_port() {
        let pp = compute_public_port(true, "api", 3052, None, 0);
        assert_eq!(pp, 3052);
    }

    #[test]
    fn service_level_secondary_ignores_ui_public_port() {
        // The UI "Public Port" input targets the primary row only;
        // secondary rows are unaffected by it at service-level scope.
        let pp = compute_public_port(true, "api", 3052, Some(8080), 9000);
        assert_eq!(pp, 8080);
    }

    #[test]
    fn service_on_remote_server_only_for_agent_servers() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE servers (id TEXT PRIMARY KEY, is_local INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE services (id TEXT PRIMARY KEY, server_id TEXT);
             INSERT INTO servers VALUES ('local', 1), ('agent-1', 0);
             INSERT INTO services VALUES ('on-core', 'local'), ('on-agent', 'agent-1'),
                                         ('no-server', NULL), ('gone', 'deleted');",
        )
        .unwrap();
        assert!(!super::service_on_remote_server(&db, "on-core"));
        assert!(super::service_on_remote_server(&db, "on-agent"));
        assert!(!super::service_on_remote_server(&db, "no-server"));
        assert!(!super::service_on_remote_server(&db, "gone"));
        assert!(!super::service_on_remote_server(&db, "missing"));
    }
}
