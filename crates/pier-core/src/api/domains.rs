use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;

use crate::auth::middleware::AuthUser;
use crate::auth::rbac::{enforce_resource_role, GlobalRole, ProjectRole};
use crate::deploy::ComposeService;
use crate::error::{AppError, AppResult};
use crate::proxy::config::{self, DomainTarget};
use crate::state::{AppState, SharedState};

#[derive(Deserialize)]
pub struct CreateDomainRequest {
    pub domain: String,
    pub service_id: String,
    /// When set, the domain routes to this specific compose-service inside
    /// a multi-service docker-compose deployment (e.g. one of N containers
    /// in the stack). `None` keeps the legacy single-target behavior.
    #[serde(default)]
    pub compose_service: Option<String>,
    /// Container port to route to. `None` lets Pier pick the web port.
    #[serde(default)]
    pub target_port: Option<u16>,
    /// Forward the path prefix to the upstream when `false`. Default `true`
    /// matches historical behavior: Pier emits a Traefik `stripPrefix`
    /// middleware so e.g. `example.com/api/x` becomes `/x` at the backend.
    /// Set `false` for backends whose own router expects the same prefix
    /// (Telegram-style webhooks, sub-mounted APIs).
    #[serde(default = "default_strip_prefix")]
    pub strip_prefix: bool,
}

fn default_strip_prefix() -> bool {
    true
}

/// GET /api/v1/domains
///
/// Global Admin+ and peers see every domain. Plain Users see only domains
/// whose service belongs to a project they're a member of.
pub async fn list(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
) -> AppResult<impl IntoResponse> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let see_all = user.is_peer || user.global_role.at_least(GlobalRole::Admin);
    let row_to_json = |row: &rusqlite::Row<'_>| -> rusqlite::Result<serde_json::Value> {
        Ok(serde_json::json!({
            "id": row.get::<_, String>(0)?,
            "domain": row.get::<_, String>(1)?,
            "service_id": row.get::<_, String>(2)?,
            "ssl_status": row.get::<_, String>(3)?,
            "ssl_expires_at": row.get::<_, Option<String>>(4)?,
            "ssl_provider": row.get::<_, String>(5)?,
            "is_generated": row.get::<_, i32>(6)? != 0,
            "created_at": row.get::<_, String>(7)?,
            "compose_service": row.get::<_, Option<String>>(8)?,
            "strip_prefix": row.get::<_, i32>(9)? != 0,
            "is_active": row.get::<_, i32>(10)? != 0,
            "service_name": row.get::<_, Option<String>>(11)?,
            "dns_status": row.get::<_, String>(12)?,
            "dns_ips": row.get::<_, String>(13)?,
        }))
    };
    let items: Vec<serde_json::Value> = if see_all {
        let mut stmt = db.prepare(
            "SELECT d.id, d.domain, d.service_id, d.ssl_status, d.ssl_expires_at,
                    d.ssl_provider, d.is_generated, d.created_at, d.compose_service,
                    d.strip_prefix, d.is_active, s.name as service_name,
                    d.dns_status, d.dns_ips
             FROM domains d
             LEFT JOIN services s ON d.service_id = s.id
             ORDER BY d.created_at DESC",
        )?;
        let rows: Vec<serde_json::Value> = stmt
            .query_map([], row_to_json)?
            .filter_map(|r| r.ok())
            .collect();
        rows
    } else {
        let mut stmt = db.prepare(
            "SELECT d.id, d.domain, d.service_id, d.ssl_status, d.ssl_expires_at,
                    d.ssl_provider, d.is_generated, d.created_at, d.compose_service,
                    d.strip_prefix, d.is_active, s.name as service_name,
                    d.dns_status, d.dns_ips
             FROM domains d
             JOIN services s ON d.service_id = s.id
             JOIN project_members pm ON pm.project_id = s.project_id
             WHERE pm.user_id = ?1
             ORDER BY d.created_at DESC",
        )?;
        let rows: Vec<serde_json::Value> = stmt
            .query_map([&user.id], row_to_json)?
            .filter_map(|r| r.ok())
            .collect();
        rows
    };
    Ok(Json(items))
}

/// POST /api/v1/domains
pub async fn create(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Json(body): Json<CreateDomainRequest>,
) -> AppResult<impl IntoResponse> {
    // Need Editor on the service's project before we even touch DB.
    enforce_resource_role(&state, &user, &body.service_id, ProjectRole::Editor)?;
    // Parse full URL: extract hostname and optional path prefix
    // Input examples: "https://api.example.com/v1", "api.example.com", "http://example.com/api/v2"
    let mut raw = body.domain.trim().to_lowercase();
    raw = raw.strip_prefix("https://").unwrap_or(&raw).to_string();
    raw = raw.strip_prefix("http://").unwrap_or(&raw).to_string();
    raw = raw.trim_end_matches('/').to_string();

    let (domain, path_prefix) = if let Some(slash_pos) = raw.find('/') {
        (raw[..slash_pos].to_string(), raw[slash_pos..].to_string())
    } else {
        (raw.clone(), String::new())
    };
    let domain = domain.trim_end_matches('.').to_string();

    if domain.is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.domains.domain_required",
        )));
    }

    // Validate the service exists.
    let service_name: String = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT name FROM services WHERE id = ?1",
            [&body.service_id],
            |row| row.get(0),
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.domains.service_not_found",
                &[("name", body.service_id.as_str())],
            ))
        })?
    };

    // Build the upstream URL for THIS domain so we can fail fast if the
    // requested compose_service is unknown / has no port.
    let target_port = body.target_port.filter(|p| *p != 0);
    if let Some(port) = target_port {
        check_target_port(
            &state,
            &body.service_id,
            body.compose_service.as_deref(),
            port,
        )?;
    }
    let target_url = build_target_url(
        &state,
        &body.service_id,
        body.compose_service.as_deref(),
        target_port,
    )?;

    let id = uuid::Uuid::new_v4().to_string();

    // Insert as DRAFT: is_active = 0 (default in migration 61 is 1 for
    // back-compat with existing rows; new rows go in inactive). No Traefik
    // route is written and no SSL is requested until the operator explicitly
    // toggles the activate switch in the UI. This matches the Coolify model
    // and prevents an Add-Domain click from immediately consuming an LE
    // certificate slot for a domain the operator might still be configuring.
    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let domain_with_path = if path_prefix.is_empty() {
            domain.clone()
        } else {
            format!("{domain}{path_prefix}")
        };
        db.execute(
            "INSERT INTO domains (id, domain, service_id, ssl_provider, path_prefix, compose_service, strip_prefix, is_active, target_port)
             VALUES (?1, ?2, ?3, 'letsencrypt', ?4, ?5, ?6, 0, ?7)",
            rusqlite::params![
                id,
                domain_with_path,
                body.service_id,
                path_prefix,
                body.compose_service,
                body.strip_prefix as i64,
                target_port,
            ],
        )
        .map_err(|e| {
            if e.to_string().contains("UNIQUE") {
                AppError::Conflict(crate::i18n::te_args(
                    "errors.domains.already_registered",
                    &[("name", format!("{domain}{path_prefix}").as_str())],
                ))
            } else {
                AppError::Database(e)
            }
        })?;
    }

    // Pre-validate routing without writing any Traefik file: build_target_url
    // already ran above (line 138) and returned Ok, so we know the upstream
    // resolves. Fail-fast on a bad compose_service here, before the operator
    // even sees the draft row.
    let _ = target_url;

    let svc_tag = body
        .compose_service
        .as_deref()
        .map(|s| format!(" / {s}"))
        .unwrap_or_default();
    tracing::info!("Domain draft created: {domain} → service {service_name}{svc_tag} (inactive, awaiting activate)");
    crate::proxy::dns_check::spawn_check_one(state.clone(), id.clone());

    Ok(Json(serde_json::json!({
        "ok": true,
        "id": id,
        "domain": domain,
        "is_active": false,
    })))
}

/// PUT /api/v1/domains/{id}
///
/// Edit fields of an existing domain: `path_prefix`, `strip_prefix`,
/// `compose_service`. The `domain` host itself is NOT mutable here
/// (UNIQUE constraint + Traefik file path naming would require additional
/// migration; do Delete + Add for that). If the domain is currently active,
/// regenerate its Traefik config so the change takes effect immediately.
pub async fn update(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    Json(body): Json<UpdateDomainRequest>,
) -> AppResult<impl IntoResponse> {
    let (service_id, current_domain, is_active, bound): (String, String, bool, Option<String>) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT service_id, domain, is_active, compose_service FROM domains WHERE id = ?1",
            [&id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i32>(2)? != 0,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.domains.domain_not_found",
                &[("name", id.as_str())],
            ))
        })?
    };
    enforce_resource_role(&state, &user, &service_id, ProjectRole::Editor)?;

    if let Some(port) = body.target_port.filter(|p| *p != 0) {
        let service = body.compose_service.clone().or(bound);
        let service = service.as_deref().filter(|s| !s.is_empty());
        check_target_port(&state, &service_id, service, port)?;
    }

    // Apply update only to fields the operator actually sent. path_prefix
    // also rewrites the stored `domain` so the hostname-portion is preserved
    // and the path part is kept in sync (Migration 60 invariant).
    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

        if let Some(ref new_path) = body.path_prefix {
            // Normalize: leading slash unless empty.
            let normalized = if new_path.is_empty() || new_path.starts_with('/') {
                new_path.clone()
            } else {
                format!("/{new_path}")
            };
            let hostname = match current_domain.find('/') {
                Some(pos) => &current_domain[..pos],
                None => current_domain.as_str(),
            };
            let new_domain_with_path = if normalized.is_empty() {
                hostname.to_string()
            } else {
                format!("{hostname}{normalized}")
            };
            db.execute(
                "UPDATE domains SET path_prefix = ?1, domain = ?2 WHERE id = ?3",
                rusqlite::params![normalized, new_domain_with_path, id],
            )
            .map_err(|e| {
                if e.to_string().contains("UNIQUE") {
                    AppError::Conflict(crate::i18n::te_args(
                        "errors.domains.row_already_uses",
                        &[("name", new_domain_with_path.as_str())],
                    ))
                } else {
                    AppError::Database(e)
                }
            })?;
        }
        if let Some(strip) = body.strip_prefix {
            db.execute(
                "UPDATE domains SET strip_prefix = ?1 WHERE id = ?2",
                rusqlite::params![strip as i64, id],
            )?;
        }
        if let Some(ref cs) = body.compose_service {
            let cs_opt: Option<String> = if cs.is_empty() {
                None
            } else {
                Some(cs.clone())
            };
            db.execute(
                "UPDATE domains SET compose_service = ?1 WHERE id = ?2",
                rusqlite::params![cs_opt, id],
            )?;
        }
        if let Some(port) = body.target_port {
            db.execute(
                "UPDATE domains SET target_port = ?1 WHERE id = ?2",
                rusqlite::params![(port != 0).then_some(port), id],
            )?;
        }
    }

    // Live-apply the change only if the domain is currently active. Drafts
    // stay quiet — regenerate_for_service filters by is_active anyway, so a
    // call would be a no-op for inactive rows; we just save the round-trip.
    if is_active {
        regenerate_for_service_routed(&state, &service_id).await?;
    }

    crate::proxy::dns_check::spawn_check_one(state.clone(), id.clone());
    Ok(Json(serde_json::json!({"ok": true, "id": id})))
}

#[derive(Deserialize)]
pub struct UpdateDomainRequest {
    /// New path prefix (e.g. "/api/v1" or "" to drop the path). When sent,
    /// the row's `domain` column is also rewritten so hostname + path stay
    /// in sync (Migration 60 invariant).
    #[serde(default)]
    pub path_prefix: Option<String>,
    /// Toggle whether Traefik strips the prefix before forwarding.
    #[serde(default)]
    pub strip_prefix: Option<bool>,
    /// Empty string clears the compose_service binding (single-service /
    /// shared-target mode); any non-empty value sets it.
    #[serde(default)]
    pub compose_service: Option<String>,
    /// Container port to route to; `0` gives the choice back to Pier.
    #[serde(default)]
    pub target_port: Option<u16>,
}

/// POST /api/v1/domains/{id}/activate
///
/// Flip a draft (or previously deactivated) domain into the live Traefik
/// dynamic config. Triggers Let's Encrypt cert issuance via the SSL monitor.
/// Idempotent: calling on an already-active domain just re-emits the config.
pub async fn activate(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let service_id: String = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT service_id FROM domains WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.domains.domain_not_found",
                &[("name", id.as_str())],
            ))
        })?
    };
    enforce_resource_role(&state, &user, &service_id, ProjectRole::Editor)?;

    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.execute(
            "UPDATE domains SET is_active = 1, ssl_status = 'provisioning' WHERE id = ?1",
            [&id],
        )?;
    }

    regenerate_for_service(&state, &service_id)?;

    // Same staggered notify pattern as create — gives Traefik a moment to
    // pick up the new dynamic config before we ask the SSL monitor to
    // check status.
    {
        let notify = state.ssl_notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            notify.notify_one();
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            notify.notify_one();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            notify.notify_one();
        });
    }
    crate::proxy::dns_check::spawn_check_one(state.clone(), id.clone());

    Ok(Json(
        serde_json::json!({"ok": true, "id": id, "is_active": true}),
    ))
}

/// POST /api/v1/domains/{id}/deactivate
///
/// Pull the domain out of the live Traefik dynamic config — Traefik stops
/// routing it within seconds. The DB row stays (status: inactive) and the
/// Let's Encrypt cert remains in `acme.json` so reactivation is instant.
/// To purge the row entirely, use `DELETE /api/v1/domains/{id}`.
pub async fn deactivate(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let service_id: String = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT service_id FROM domains WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.domains.domain_not_found",
                &[("name", id.as_str())],
            ))
        })?
    };
    enforce_resource_role(&state, &user, &service_id, ProjectRole::Editor)?;

    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.execute("UPDATE domains SET is_active = 0 WHERE id = ?1", [&id])?;
    }

    if let Err(e) = regenerate_for_service_routed(&state, &service_id).await {
        tracing::warn!(
            "Failed to regenerate Traefik config for {service_id} after deactivate: {e}"
        );
    }

    Ok(Json(
        serde_json::json!({"ok": true, "id": id, "is_active": false}),
    ))
}

/// DELETE /api/v1/domains/{id}
pub async fn remove(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    // Resolve the domain's service first so we can enforce on the right project.
    let service_id_for_check: String = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT service_id FROM domains WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.domains.domain_not_found",
                &[("name", id.as_str())],
            ))
        })?
    };
    enforce_resource_role(&state, &user, &service_id_for_check, ProjectRole::Editor)?;

    let service_id: String = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let sid: String = db
            .query_row(
                "SELECT service_id FROM domains WHERE id = ?1",
                [&id],
                |row| row.get(0),
            )
            .map_err(|_| {
                AppError::NotFound(crate::i18n::te_args(
                    "errors.domains.domain_not_found",
                    &[("name", id.as_str())],
                ))
            })?;
        db.execute("DELETE FROM domains WHERE id = ?1", [&id])?;
        sid
    };

    if let Err(e) = regenerate_for_service_routed(&state, &service_id).await {
        tracing::warn!("Failed to regenerate Traefik config for {service_id}: {e}");
    }

    Ok(Json(serde_json::json!({"ok": true})))
}

/// POST /api/v1/domains/dns-check — re-check every domain's DNS right now
/// (after changing an A record, instead of waiting for the 6-hourly sweep).
pub async fn dns_check(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let checked = crate::proxy::dns_check::check_all(&state).await?;
    Ok(Json(serde_json::json!({"ok": true, "checked": checked})))
}

/// GET /api/v1/resources/{id}/domains — list domains for a specific service
pub async fn list_for_service(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(service_id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &service_id, ProjectRole::Viewer)?;
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let mut stmt = db.prepare(
        "SELECT id, domain, ssl_status, ssl_expires_at, ssl_provider, is_generated, created_at, compose_service, strip_prefix, is_active, COALESCE(path_prefix, ''), dns_status, dns_ips, target_port
         FROM domains WHERE service_id = ?1
         ORDER BY is_generated DESC, created_at ASC",
    )?;
    let items: Vec<serde_json::Value> = stmt
        .query_map([&service_id], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "domain": row.get::<_, String>(1)?,
                "ssl_status": row.get::<_, String>(2)?,
                "ssl_expires_at": row.get::<_, Option<String>>(3)?,
                "ssl_provider": row.get::<_, String>(4)?,
                "is_generated": row.get::<_, i32>(5)? != 0,
                "created_at": row.get::<_, String>(6)?,
                "compose_service": row.get::<_, Option<String>>(7)?,
                "strip_prefix": row.get::<_, i32>(8)? != 0,
                "is_active": row.get::<_, i32>(9)? != 0,
                "path_prefix": row.get::<_, String>(10)?,
                "dns_status": row.get::<_, String>(11)?,
                "dns_ips": row.get::<_, String>(12)?,
                "target_port": row.get::<_, Option<u16>>(13)?,
            }))
        })?
        .filter_map(|r| r.ok())
        .collect();
    Ok(Json(items))
}

/// Refuse a port the service (or the compose service the domain is bound to)
/// does not have.
fn check_target_port(
    state: &AppState,
    service_id: &str,
    compose_service: Option<&str>,
    port: u16,
) -> AppResult<()> {
    let known = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        http_port_rows(&db, service_id)?.iter().any(|(_, p, cs)| {
            *p == port
                && (compose_service.is_none() || cs.is_none() || cs.as_deref() == compose_service)
        })
    };
    if known {
        return Ok(());
    }
    Err(AppError::BadRequest(crate::i18n::te_args(
        "errors.domains.unknown_target_port",
        &[("port", port.to_string().as_str())],
    )))
}

// ──────────────────────────── helpers ────────────────────────────

/// Resolve the upstream URL for a service+compose_service pair.
///
/// Source of truth = the docker-compose YAML stored on the service. Both the
/// container hostname AND the container port are read straight from there:
/// `port_allocations` is a UI cache and must not gate routing decisions
/// (otherwise legacy rows with NULL `compose_service` block per-service
/// resolution).
///
/// Fallback (template / dockerfile services with no compose at all):
/// service's stored `container_id` + first non-management row in
/// `port_allocations`.
pub(crate) fn build_target_url(
    state: &AppState,
    service_id: &str,
    compose_service: Option<&str>,
    target_port: Option<u16>,
) -> AppResult<String> {
    #[allow(clippy::type_complexity)]
    let (svc_name, container_id, compose_yaml, catalog_id): (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT name, container_id, compose_content, catalog_id FROM services WHERE id = ?1",
            [service_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.domains.service_not_found",
                &[("name", service_id)],
            ))
        })?
    };

    let services = compose_yaml
        .as_deref()
        .map(|yaml| {
            let env = crate::deploy::load_env_map(state, service_id);
            crate::deploy::parse_compose_services(yaml, &env)
        })
        .unwrap_or_default();
    let catalog_web = compose_service.is_none()
        && catalog_id
            .as_deref()
            .and_then(|cid| state.catalog.iter().find(|i| i.meta.id == cid))
            .is_some_and(|item| !item.ports.is_empty());

    // Port comes strictly from port_allocations: the compose YAML stored on
    // the service carries the `ports:` Pier wrote, not the author's.
    let rows = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        http_port_rows(&db, service_id)?
    };
    let (row, owner) = resolve_route(&rows, &services, compose_service, target_port, catalog_web)
        .ok_or_else(|| {
        let label = compose_service.unwrap_or("(default)");
        AppError::BadRequest(crate::i18n::te_args(
            "errors.domains.no_port_for_compose_service",
            &[("name", svc_name.as_str()), ("service", label)],
        ))
    })?;
    let container_name = route_container(
        &services,
        owner,
        container_id.as_deref(),
        &svc_name,
        compose_service,
        row,
    );
    let (port_name, port, _) = row;

    // A handful of images terminate TLS themselves on their own port with a
    // self-signed cert (KasmVNC on 6901). Their catalog template marks the
    // port `scheme = "https"`; the proxy config then pairs this upstream with
    // an `insecureSkipVerify` serversTransport. Anything else stays `http`.
    let scheme = catalog_id
        .as_deref()
        .and_then(|cid| state.catalog.iter().find(|i| i.meta.id == cid))
        .and_then(|item| item.ports.get(port_name.as_str()))
        .map(|pc| pc.scheme.as_str())
        .filter(|s| *s == "https")
        .unwrap_or("http");

    Ok(format!("{scheme}://{container_name}:{port}"))
}

/// A row of `port_allocations`: (port name, container port, compose service).
type HttpPort = (String, u16, Option<String>);

/// Where a domain goes: the port, and the compose service that owns it.
///
/// Both come out of one choice. They used to be picked apart — the port here,
/// the container as the first one `docker compose ps` lists, which is the first
/// by alphabet — so in a stack of several services a domain could reach the
/// right port number on the wrong container.
///
/// Matching priority:
///   1. `wanted` (the service the domain is bound to): its own rows, else rows
///      without a service, which single-service stacks store.
///   2. No service wanted: every row of a service that is in the file, in the
///      order of the file.
///
/// Among those, `chosen` (the port the operator set on the domain) wins while
/// the service still has it, else `route_port` picks the web port. The owner is
/// `None` when nothing says which service of several the port belongs to.
fn resolve_route<'a>(
    rows: &'a [HttpPort],
    services: &'a [ComposeService],
    wanted: Option<&str>,
    chosen: Option<u16>,
    catalog_web: bool,
) -> Option<(&'a HttpPort, Option<&'a ComposeService>)> {
    let position = |row: &HttpPort| {
        let name = row.2.as_deref()?;
        services.iter().position(|s| s.name == name)
    };
    let candidates: Vec<&HttpPort> = match wanted {
        Some(name) => {
            let exact: Vec<_> = rows
                .iter()
                .filter(|r| r.2.as_deref() == Some(name))
                .collect();
            if exact.is_empty() {
                rows.iter().filter(|r| r.2.is_none()).collect()
            } else {
                exact
            }
        }
        None => {
            let mut live: Vec<_> = rows
                .iter()
                .filter(|r| r.2.is_none() || position(r).is_some())
                .collect();
            if live.is_empty() {
                live = rows.iter().collect();
            }
            live.sort_by_key(|r| position(r).unwrap_or(usize::MAX));
            live
        }
    };
    let row = chosen
        .and_then(|port| candidates.iter().find(|r| r.1 == port).copied())
        .or_else(|| route_port(&candidates, catalog_web))?;

    let owner = match wanted.or(row.2.as_deref()) {
        Some(name) => services.iter().find(|s| s.name == name),
        None if services.len() == 1 => services.first(),
        None => {
            let mut declaring = services
                .iter()
                .filter(|s| s.ports.iter().any(|(_, container)| *container == row.1));
            declaring.next().filter(|_| declaring.next().is_none())
        }
    };
    Some((row, owner))
}

/// Name of the container a domain is sent to.
///
/// `owner` is the compose service picked by [`resolve_route`]. Its
/// `container_name:` wins. In a stack of several services the rest follow
/// Compose's own `{project}-{service}-1`. `recorded` (`services.container_id`)
/// names one container of the stack, so on its own it only answers for a stack
/// of one service.
fn route_container(
    services: &[ComposeService],
    owner: Option<&ComposeService>,
    recorded: Option<&str>,
    svc_name: &str,
    wanted: Option<&str>,
    row: &HttpPort,
) -> String {
    let slug = |name: &str| format!("pier-{}", name.to_lowercase().replace(' ', "-"));
    let recorded = recorded.filter(|c| !c.is_empty());
    let in_stack = |service: &str| {
        let project = compose_project(services, recorded, &slug(svc_name));
        format!("{project}-{service}-1")
    };
    // The port row still names the service the domain is bound to, the file no
    // longer has it.
    let removed = owner.is_none() && !services.is_empty() && wanted.is_some() && row.2.is_some();
    match owner {
        Some(svc) if !svc.container_name.is_empty() => svc.container_name.clone(),
        Some(svc) if services.len() > 1 => in_stack(&svc.name),
        // Bound to a service that was removed from the file: its own container,
        // which is gone, rather than whichever one is left.
        None if removed => in_stack(wanted.unwrap_or_default()),
        _ => recorded.map(str::to_string).unwrap_or_else(|| {
            let name = owner.map(|s| s.name.as_str()).or(wanted);
            slug(name.unwrap_or(svc_name))
        }),
    }
}

/// Compose project the stack runs under: the stack name, unless the file's
/// top-level `name:` made it another one, which `recorded` then shows.
fn compose_project(services: &[ComposeService], recorded: Option<&str>, stack: &str) -> String {
    recorded
        .filter(|c| !c.starts_with(&format!("{stack}-")))
        .and_then(|c| {
            services
                .iter()
                .filter(|s| s.container_name.is_empty())
                .filter_map(|s| c.strip_suffix(&format!("-{}-1", s.name)))
                .min_by_key(|project| project.len())
        })
        .unwrap_or(stack)
        .to_string()
}

/// A service's ports that can carry HTTP. UDP ports (e.g. a WireGuard VPN
/// port) never can.
fn http_port_rows(db: &rusqlite::Connection, service_id: &str) -> rusqlite::Result<Vec<HttpPort>> {
    let mut stmt = db.prepare(
        "SELECT port_name, container_port, compose_service \
         FROM port_allocations WHERE service_id = ?1 AND protocol != 'udp' ORDER BY rowid",
    )?;
    let rows = stmt
        .query_map([service_id], |row| {
            let port_name: String = row.get(0)?;
            let container_port: i64 = row.get(1)?;
            let cs: Option<String> = row.get(2)?;
            Ok((port_name, container_port as u16, cs))
        })?
        .filter_map(|r| r.ok())
        .collect();
    Ok(rows)
}

/// Where a domain without a compose service goes: its container port and the
/// compose service, `None` in a stack of one. The panel shows such domains
/// there, and scaling copies that service. Same choice as `build_target_url`;
/// `catalog_web` is true for a catalog template that declares its ports.
pub(crate) fn default_route(
    db: &rusqlite::Connection,
    service_id: &str,
    services: &[ComposeService],
    catalog_web: bool,
) -> Option<(u16, Option<String>)> {
    let rows = http_port_rows(db, service_id).ok()?;
    let (row, owner) = resolve_route(&rows, services, None, None, catalog_web)?;
    let service = owner.filter(|_| services.len() > 1).map(|s| s.name.clone());
    Some((row.1, service))
}

/// Port names that mark a catalog service's web port, also used to pick the
/// port of its automatic domain.
pub(crate) const WEB_PORT_KEYWORDS: [&str; 6] =
    ["management", "http", "web", "ui", "dashboard", "console"];

/// Standard ports of servers that do not speak HTTP: ssh, mail, DNS, databases,
/// caches and brokers. A domain never goes there while there is another port.
const NON_HTTP_PORTS: [u16; 15] = [
    21, 22, 25, 53, 1433, 1521, 1883, 3306, 5432, 5672, 6379, 9042, 9092, 11211, 27017,
];

/// The port a domain routes to, among `candidates`.
///
/// A service from a catalog template that declares its ports (`catalog_web`)
/// routes to its web port: RabbitMQ to `management`, not to `amqp`. Any other
/// service routes to its first port that is not a management or metrics
/// endpoint nor a database's, which for a compose app is its own port rather
/// than a sidecar's.
fn route_port<'a>(candidates: &[&'a HttpPort], catalog_web: bool) -> Option<&'a HttpPort> {
    let has = |row: &HttpPort, keywords: &[&str]| {
        let name = row.0.to_lowercase();
        keywords.iter().any(|k| name.contains(k))
    };
    let side = |row: &HttpPort| has(row, &["management", "metrics", "prometheus"]);
    let find = |wanted: &dyn Fn(&HttpPort) -> bool| candidates.iter().find(|r| wanted(r)).copied();
    catalog_web
        .then(|| find(&|r| has(r, &WEB_PORT_KEYWORDS)))
        .flatten()
        .or_else(|| find(&|r| !side(r) && !NON_HTTP_PORTS.contains(&r.1)))
        .or_else(|| find(&|r| !side(r)))
        .or(candidates.first().copied())
}

/// Rebuild the Traefik dynamic config for a service from the current set of
/// domains in the DB. Each row's `compose_service` (NULL or string) determines
/// which upstream URL it gets routed to.
/// Build the Traefik `DomainTarget` list for a service's ACTIVE domains.
/// Inactive rows (is_active = 0) are drafts: no route, no SSL issuance.
pub(crate) fn build_domain_targets(
    state: &AppState,
    service_id: &str,
) -> AppResult<Vec<DomainTarget>> {
    type DomainRow = (String, String, Option<String>, bool, Option<u16>);
    let domain_rows: Vec<DomainRow> = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let mut stmt = db.prepare(
            "SELECT domain, COALESCE(path_prefix, ''), compose_service, strip_prefix, target_port \
             FROM domains WHERE service_id = ?1 AND is_active = 1",
        )?;
        let rows: Vec<DomainRow> = stmt
            .query_map([service_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i32>(3)? != 0,
                    row.get::<_, Option<u16>>(4)?,
                ))
            })?
            .filter_map(|r| r.ok())
            .collect();
        rows
    };

    let mut url_cache: std::collections::HashMap<(Option<String>, Option<u16>), String> =
        std::collections::HashMap::new();
    let mut targets: Vec<DomainTarget> = Vec::new();
    for (domain, path_prefix, compose_svc, strip_prefix, target_port) in &domain_rows {
        let key = (compose_svc.clone(), *target_port);
        let url = if let Some(u) = url_cache.get(&key) {
            u.clone()
        } else {
            let u = build_target_url(state, service_id, key.0.as_deref(), key.1)?;
            url_cache.insert(key.clone(), u.clone());
            u
        };
        let hostname = match domain.find('/') {
            Some(pos) => &domain[..pos],
            None => domain.as_str(),
        };
        let domain_for_router = if path_prefix.is_empty() {
            hostname.to_string()
        } else {
            format!("{hostname}{path_prefix}")
        };
        targets.push(DomainTarget {
            domain: domain_for_router,
            use_tls: true,
            compose_service: compose_svc.clone(),
            target_url: url,
            strip_prefix: *strip_prefix,
            extra_upstreams: Vec::new(),
            sticky_cookie: None,
        });
    }

    // A scaled git compose service: its domains balance over every replica.
    if let Some(plan) = crate::deploy::compose_scale::lb_plan(state, service_id) {
        for t in &mut targets {
            let routes_to = t
                .compose_service
                .as_deref()
                .unwrap_or(&plan.default_service);
            if routes_to == plan.service {
                t.extra_upstreams = plan
                    .replica_containers
                    .iter()
                    .map(|c| crate::deploy::compose_scale::with_host(&t.target_url, c))
                    .collect();
                t.sticky_cookie = plan.sticky_cookie.clone();
            }
        }
    }

    // A replica being replaced by a rolling update is out of the route.
    for t in &mut targets {
        if t.extra_upstreams.is_empty() {
            continue;
        }
        let mut all = vec![std::mem::take(&mut t.target_url)];
        all.append(&mut t.extra_upstreams);
        let mut kept =
            crate::deploy::rolling::without_draining(service_id, all, |u| u.as_str()).into_iter();
        t.target_url = kept.next().unwrap_or_default();
        t.extra_upstreams = kept.collect();
    }
    Ok(targets)
}

/// Write the Traefik route of a service scaled through the load balancer:
/// every replica in `service_replicas` becomes an upstream, balanced with the
/// stored strategy.
///
/// Returns `Ok(false)` and writes nothing for a service that was never scaled
/// (no `replica_N` port rows), for a database cluster, and for a service with
/// no active domains — the caller then writes the ordinary route.
pub(crate) fn regenerate_lb_for_service(state: &AppState, service_id: &str) -> AppResult<bool> {
    let (name, strategy, sticky_cookie, container_port, replicas, domains) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let (name, cluster_mode, strategy, sticky_cookie): (
            String,
            Option<String>,
            String,
            Option<String>,
        ) = db
            .query_row(
                "SELECT name, cluster_mode, lb_strategy, lb_sticky_cookie
                 FROM services WHERE id = ?1",
                [service_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(|_| {
                AppError::NotFound(crate::i18n::te_args(
                    "errors.domains.service_not_found",
                    &[("name", service_id)],
                ))
            })?;
        if cluster_mode.as_deref() == Some("cluster") {
            return Ok(false);
        }
        let Some(slots) = crate::deploy::build::scaled_replica_slots(&db, service_id) else {
            return Ok(false);
        };
        let Some(container_port) = slots
            .first()
            .and_then(|(_, ports)| ports.first())
            .map(|p| p.2)
        else {
            return Ok(false);
        };

        // (server_id, replica_idx, host_port, weight, is_local, host)
        let mut stmt = db.prepare(
            "SELECT COALESCE(r.server_id, ''), r.replica_idx, r.host_port, r.weight,
                    COALESCE(s.is_local, 1), COALESCE(s.host, '')
             FROM service_replicas r LEFT JOIN servers s ON s.id = r.server_id
             WHERE r.service_id = ?1 ORDER BY r.rowid",
        )?;
        let replicas: Vec<(String, i64, i64, i64, bool, String)> = stmt
            .query_map([service_id], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .filter_map(|r| r.ok())
            .collect();

        let mut stmt = db.prepare(
            "SELECT domain, COALESCE(path_prefix, ''), strip_prefix
             FROM domains WHERE service_id = ?1 AND is_active = 1",
        )?;
        let domains: Vec<(String, bool, bool)> = stmt
            .query_map([service_id], |row| {
                let domain: String = row.get(0)?;
                let path_prefix: String = row.get(1)?;
                let strip: i32 = row.get(2)?;
                let hostname = domain.split('/').next().unwrap_or_default().to_string();
                let routed = if path_prefix.is_empty() {
                    domain
                } else {
                    format!("{hostname}{path_prefix}")
                };
                Ok((routed, true, strip != 0))
            })?
            .filter_map(|r| r.ok())
            .collect();
        (
            name,
            strategy,
            sticky_cookie,
            container_port,
            replicas,
            domains,
        )
    };
    if replicas.is_empty() || domains.is_empty() {
        return Ok(false);
    }

    // Upstream naming matches the containers `load_balance` deploys: a lone
    // replica on a server keeps the stack's name, several get `-<idx>`, and a
    // replica on another server is reached through its published port.
    let name_slug = name.to_lowercase().replace(' ', "-");
    let upstreams: Vec<config::LbUpstream> = replicas
        .iter()
        .map(|(server_id, idx, host_port, weight, is_local, host)| {
            let url = if *is_local {
                let alone = replicas.iter().filter(|r| &r.0 == server_id).count() == 1;
                if alone {
                    format!("http://pier-{name_slug}:{container_port}")
                } else {
                    format!("http://pier-{name_slug}-{idx}:{container_port}")
                }
            } else {
                format!("http://{host}:{host_port}")
            };
            config::LbUpstream {
                url,
                weight: (*weight).max(1) as u32,
            }
        })
        .collect();
    let upstreams =
        crate::deploy::rolling::without_draining(service_id, upstreams, |u| u.url.as_str());

    let strategy = config::LbStrategy::parse(&strategy).unwrap_or(config::LbStrategy::RoundRobin);
    let lb = config::LbConfig {
        strategy,
        sticky_cookie: if strategy == config::LbStrategy::Sticky {
            sticky_cookie.or_else(|| Some("PIER_SESSION".to_string()))
        } else {
            None
        },
    };
    config::regenerate_service_config_lb(
        &state.config.data_dir,
        service_id,
        &domains,
        &upstreams,
        &lb,
    )
    .map_err(|e| anyhow::anyhow!("Write Traefik config: {e}"))?;
    Ok(true)
}

/// Write the local core's Traefik dynamic config for a service. For services
/// deployed on a REMOTE agent, use [`regenerate_for_service_routed`] instead —
/// the config belongs on that agent's own Traefik.
///
/// A scaled service gets its load-balanced route back rather than a route to
/// a single container, so a redeploy or a domain edit keeps every replica.
pub(crate) fn regenerate_for_service(state: &AppState, service_id: &str) -> AppResult<()> {
    if regenerate_lb_for_service(state, service_id)? {
        return Ok(());
    }
    let targets = build_domain_targets(state, service_id)?;
    config::regenerate_service_config_multi(&state.config.data_dir, service_id, &targets)
        .map_err(|e| anyhow::anyhow!("Write Traefik config: {e}"))?;
    Ok(())
}

/// `(server_id, is_local, public_host)` for the server a service runs on.
fn service_server(state: &AppState, service_id: &str) -> (String, bool, String) {
    let Ok(db) = state.db.lock() else {
        return ("local".into(), true, String::new());
    };
    let sid: String = db
        .query_row(
            "SELECT COALESCE(server_id, 'local') FROM services WHERE id = ?1",
            [service_id],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| "local".into());
    if sid.is_empty() || sid == "local" {
        return ("local".into(), true, String::new());
    }
    let (is_local, host): (bool, String) = db
        .query_row(
            "SELECT is_local, host FROM servers WHERE id = ?1",
            [&sid],
            |r| Ok((r.get::<_, bool>(0)?, r.get::<_, String>(1)?)),
        )
        .unwrap_or((true, String::new()));
    (sid, is_local, host)
}

/// Server-aware Traefik regenerate. Local services write the core's Traefik
/// dynamic config; services on a remote agent push their config to THAT
/// agent's own Traefik (provisioning it on first use).
pub(crate) async fn regenerate_for_service_routed(
    state: &SharedState,
    service_id: &str,
) -> AppResult<()> {
    let (server_id, is_local, _host) = service_server(state, service_id);
    if is_local {
        return regenerate_for_service(state, service_id);
    }
    let conn = crate::api::servers::get_server_info(state, &server_id)?;
    ensure_agent_traefik(state, &conn).await?;
    let targets = build_domain_targets(state, service_id)?;
    let path = format!("traefik/dynamic/{service_id}.yml");
    if targets.is_empty() {
        agent_file_op(&conn, &path, "", true).await?;
    } else {
        let yaml = config::generate_dynamic_config_multi_target(service_id, &targets);
        agent_file_op(&conn, &path, &yaml, false).await?;
    }
    Ok(())
}

/// Write or delete a file on a remote agent via its `/api/v1/agent/files`
/// endpoint (pinned-TLS channel).
async fn agent_file_op(
    conn: &crate::api::servers::AgentConn,
    path: &str,
    content: &str,
    delete: bool,
) -> AppResult<()> {
    let url = format!(
        "https://{}/api/v1/agent/files",
        crate::network::address::authority(&conn.host, conn.port)
    );
    let client = crate::network::agent_client::build_agent_client(
        conn.tls_fingerprint.as_deref(),
        std::time::Duration::from_secs(15),
    )
    .map_err(AppError::Internal)?;
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", conn.token))
        .json(&serde_json::json!({ "path": path, "content": content, "delete": delete }))
        .send()
        .await
        .map_err(|e| AppError::BadRequest(format!("agent files unreachable: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status();
        return Err(AppError::BadRequest(format!(
            "agent files {status}: {}",
            resp.text().await.unwrap_or_default()
        )));
    }
    Ok(())
}

/// Idempotently provision a Traefik instance on the agent: push the static
/// config + (re)deploy the Traefik stack. Requires a `pier-net` docker network
/// on the agent (created by the installer).
async fn ensure_agent_traefik(
    state: &SharedState,
    conn: &crate::api::servers::AgentConn,
) -> AppResult<()> {
    let email = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        crate::proxy::read_acme_email(&db)
    };
    let static_cfg = config::generate_static_config(&email, false);
    agent_file_op(conn, "traefik/traefik.yml", &static_cfg, false).await?;
    // Traefik's file provider errors out (and won't watch) if its dynamic
    // directory is missing at startup — on a FRESH agent the dir doesn't exist
    // yet (it's created when the first router config is pushed, AFTER Traefik
    // launches), leaving routing dead until a restart. Create it up front.
    agent_file_op(conn, "traefik/dynamic/.keep", "", false).await?;

    let compose = format!(
        "services:\n  pier-traefik:\n    image: traefik:{ver}\n    container_name: pier-traefik\n    command: --configFile=/data/traefik/traefik.yml\n    ports:\n      - \"0.0.0.0:80:80\"\n      - \"0.0.0.0:443:443\"\n    volumes:\n      - {data}/traefik:/data/traefik\n    networks:\n      - pier-net\n    restart: unless-stopped\nnetworks:\n  pier-net:\n    external: true\n",
        ver = crate::proxy::DEFAULT_TRAEFIK_VERSION,
        data = "/var/lib/pier-agent",
    );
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
        .json(&serde_json::json!({ "stack_name": "pier-traefik", "compose_yaml": compose }))
        .send()
        .await
        .map_err(|e| AppError::BadRequest(format!("agent traefik deploy: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status();
        return Err(AppError::BadRequest(format!(
            "agent traefik deploy {status}: {}",
            resp.text().await.unwrap_or_default()
        )));
    }
    Ok(())
}

/// Create an auto-generated sslip.io domain for a service. Called internally
/// when a resource is first deployed and the proxy is enabled.
pub async fn create_service_domain(
    state: &SharedState,
    service_id: &str,
    service_name: &str,
    port: i32,
) -> Result<String, AppError> {
    let proxy_enabled = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT value FROM settings WHERE key = 'proxy.enabled'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default()
            == "true"
    };
    if !proxy_enabled {
        return Ok(String::new());
    }

    // For a service on a remote agent, the public domain points at the AGENT's
    // IP (its own Traefik serves it), not the core's.
    let (_, is_local, public_host) = service_server(state, service_id);
    let server_ip = if !is_local && !public_host.is_empty() {
        public_host
    } else {
        get_server_ip(state).await?
    };
    let domain = config::generate_service_domain(service_name, service_id, &server_ip);
    let id = uuid::Uuid::new_v4().to_string();

    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let existing: i32 = db
            .query_row(
                "SELECT COUNT(*) FROM domains WHERE service_id = ?1 AND is_generated = 1",
                [service_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        if existing > 0 {
            let existing_domain: String = db.query_row(
                "SELECT domain FROM domains WHERE service_id = ?1 AND is_generated = 1",
                [service_id],
                |row| row.get(0),
            )?;
            return Ok(existing_domain);
        }
        db.execute(
            "INSERT INTO domains (id, domain, service_id, ssl_provider, is_generated)
             VALUES (?1, ?2, ?3, 'letsencrypt', 1)",
            rusqlite::params![id, domain, service_id],
        )?;
    }

    regenerate_for_service_routed(state, service_id).await?;

    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let _ = db.execute(
            "UPDATE domains SET ssl_status = 'provisioning' WHERE id = ?1",
            [&id],
        );
    }

    tracing::info!("Auto-generated domain: {domain} → :{port}");
    Ok(domain)
}

async fn get_server_ip(state: &SharedState) -> Result<String, AppError> {
    let cached = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT value FROM settings WHERE key = 'server.public_ip'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
    };
    // Only trust a cached value that is really an IPv4 address. The detector
    // used to be able to store a v6 one here, and the cache is sticky: once
    // written it was returned forever, and every sslip.io hostname built from
    // it — `<name>.<ip>.sslip.io` — came out with colons in it and could never
    // resolve. Re-detecting is cheap next to leaving that in place.
    if let Some(ip) = cached {
        if ip.parse::<std::net::Ipv4Addr>().is_ok() {
            return Ok(ip);
        }
        if !ip.is_empty() {
            tracing::warn!("Cached server.public_ip '{ip}' is not IPv4 — re-detecting");
        }
    }
    let ip = config::detect_public_ip()
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Detect IP: {e}")))?;
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    db.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES ('server.public_ip', ?1)",
        [&ip],
    )?;
    Ok(ip)
}

#[cfg(test)]
mod route_port_tests {
    use super::{compose_project, resolve_route, route_container, HttpPort};
    use crate::deploy::{parse_compose_services, ComposeService};

    fn ports(list: &[(&str, u16)]) -> Vec<HttpPort> {
        list.iter()
            .map(|(n, p)| (n.to_string(), *p, None))
            .collect()
    }

    fn route_port(rows: &[HttpPort], catalog_web: bool) -> Option<(String, u16)> {
        super::route_port(&rows.iter().collect::<Vec<_>>(), catalog_web)
            .map(|(name, port, _)| (name.clone(), *port))
    }

    fn compose(yaml: &str) -> Vec<ComposeService> {
        parse_compose_services(yaml, &std::collections::HashMap::new())
    }

    fn tagged(list: &[(u16, &str)]) -> Vec<HttpPort> {
        list.iter()
            .map(|(p, s)| ("primary".to_string(), *p, Some(s.to_string())))
            .collect()
    }

    /// `container:port` a domain bound to `wanted` goes to.
    fn target(
        rows: &[HttpPort],
        services: &[ComposeService],
        recorded: &str,
        wanted: Option<&str>,
    ) -> String {
        let (row, owner) = resolve_route(rows, services, wanted, None, false).unwrap();
        let host = route_container(services, owner, Some(recorded), "shop", wanted, row);
        format!("{host}:{}", row.1)
    }

    const STACK: &str =
        "services:\n  web:\n    image: a\n  admin:\n    image: b\n  db:\n    image: postgres\n";

    /// `docker compose ps` lists `admin` first, so that is what is recorded.
    #[test]
    fn domain_reaches_the_container_that_owns_the_port() {
        let services = compose(STACK);
        let rows = tagged(&[(8080, "admin"), (3000, "web"), (5432, "db")]);
        let to = |wanted| target(&rows, &services, "pier-shop-admin-1", wanted);
        assert_eq!(to(Some("web")), "pier-shop-web-1:3000");
        assert_eq!(to(Some("admin")), "pier-shop-admin-1:8080");
        // Not bound to a service: the first web service of the file.
        assert_eq!(to(None), "pier-shop-web-1:3000");
    }

    #[test]
    fn port_chosen_for_the_domain_wins_while_the_service_has_it() {
        let services = compose(STACK);
        let mut rows = tagged(&[(3000, "web"), (8080, "admin")]);
        rows.push(("port-1".into(), 9000, Some("web".into())));
        let to = |wanted, port| {
            let (row, owner) = resolve_route(&rows, &services, wanted, Some(port), false).unwrap();
            (row.1, owner.unwrap().name.as_str())
        };
        assert_eq!(to(Some("web"), 9000), (9000, "web"));
        assert_eq!(to(None, 8080), (8080, "admin"));
        // Gone, or another service's: back to the automatic choice.
        assert_eq!(to(Some("web"), 8080), (3000, "web"));
        assert_eq!(to(None, 1234), (3000, "web"));
    }

    #[test]
    fn domain_skips_databases_and_services_without_ports() {
        let services = compose("services:\n  db:\n    image: postgres\n  worker:\n    image: a\n  web:\n    image: a\n");
        let rows = tagged(&[(5432, "db"), (3000, "web")]);
        assert_eq!(
            target(&rows, &services, "pier-shop-db-1", None),
            "pier-shop-web-1:3000"
        );
    }

    #[test]
    fn rows_of_a_service_gone_from_the_file_are_not_routed_to() {
        let services = compose(STACK);
        let rows = tagged(&[(80, "old"), (3000, "web")]);
        assert_eq!(
            target(&rows, &services, "pier-shop-admin-1", None),
            "pier-shop-web-1:3000"
        );
    }

    /// The domain of a removed site must not open the admin panel that is left.
    #[test]
    fn domain_of_a_removed_service_opens_no_other_container() {
        let rows = tagged(&[(80, "web"), (80, "admin")]);
        for left in [
            "services:
  admin:
    image: b
",
            "services:
  admin:
    image: b
  db:
    image: postgres
",
        ] {
            assert_eq!(
                target(&rows, &compose(left), "pier-shop-admin-1", Some("web")),
                "pier-shop-web-1:80"
            );
        }
    }

    #[test]
    fn untagged_port_goes_to_the_service_that_declares_it() {
        let services = compose("services:\n  admin:\n    image: b\n  web:\n    image: a\n    ports:\n      - \"3000:3000\"\n");
        let rows = ports(&[("primary", 3000)]);
        assert_eq!(
            target(&rows, &services, "pier-shop-admin-1", None),
            "pier-shop-web-1:3000"
        );
    }

    #[test]
    fn container_names_and_single_services_stay_as_recorded() {
        let named = compose(
            "services:\n  a:\n    image: a\n  web:\n    image: b\n    container_name: my-web\n",
        );
        let rows = tagged(&[(3000, "web")]);
        assert_eq!(target(&rows, &named, "pier-shop-a-1", None), "my-web:3000");
        let one = compose("services:\n  web:\n    image: a\n");
        let rows = ports(&[("primary", 80)]);
        assert_eq!(target(&rows, &one, "own-web-1", None), "own-web-1:80");
        assert_eq!(target(&rows, &one, "", None), "pier-web:80");
    }

    #[test]
    fn project_name_set_in_the_file_is_read_from_the_recorded_container() {
        let services = compose(STACK);
        let project = |c| compose_project(&services, c, "pier-shop");
        assert_eq!(project(Some("acme-admin-1")), "acme");
        assert_eq!(project(Some("pier-shop-admin-1")), "pier-shop");
        assert_eq!(project(Some("pier-shop")), "pier-shop");
        assert_eq!(project(None), "pier-shop");
    }

    #[test]
    fn catalog_service_routes_to_its_web_port() {
        let rabbit = ports(&[("amqp", 5672), ("management", 15672)]);
        assert_eq!(
            route_port(&rabbit, true),
            Some(("management".into(), 15672))
        );
        let clickhouse = ports(&[("native", 9000), ("http", 8123)]);
        assert_eq!(route_port(&clickhouse, true), Some(("http".into(), 8123)));
        let gitea = ports(&[("primary", 3000), ("ssh", 22)]);
        assert_eq!(route_port(&gitea, true), Some(("primary".into(), 3000)));
    }

    #[test]
    fn other_services_skip_management_and_metrics_ports() {
        let app = ports(&[("management", 9000), ("primary", 8080)]);
        assert_eq!(route_port(&app, false), Some(("primary".into(), 8080)));
        let only = ports(&[("metrics", 9100)]);
        assert_eq!(route_port(&only, false), Some(("metrics".into(), 9100)));
        assert_eq!(route_port(&[], false), None);
    }
}
