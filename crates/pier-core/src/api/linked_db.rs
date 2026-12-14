//! Catalog fields of `type = "database"`: link a new service to PostgreSQL.
//!
//! The form sends one value per such field, and [`prepare`] turns it into the
//! env var the field `maps_to` (`DATABASE_URL`):
//!
//! - `""` — no linked database; the app uses its built-in storage (SQLite).
//! - `postgres://…` / `postgresql://…` — an external server, passed through.
//! - `service:<id>` — a running PostgreSQL service in Pier: a role and a
//!   database it owns are created in it right away.
//! - `new:<version>` — a new PostgreSQL service `<name>-db` is created first;
//!   the role and database are created once it accepts connections, and only
//!   then is the app itself deployed ([`wait_and_provision`]).
//!
//! The last two run `psql` in the database container through the local Docker
//! daemon, so they work only when both services live on this server.

use std::collections::HashMap;

use crate::auth::middleware::AuthUser;
use crate::auth::rbac::{enforce_resource_role, ProjectRole};
use crate::catalog::{self, CatalogItem};
use crate::error::{AppError, AppResult};
use crate::state::SharedState;

use super::databases::provision_pg_database;
use super::resources::CreateResourceRequest;

/// The PostgreSQL database a new service was linked to.
pub(crate) struct LinkedDb {
    /// The PostgreSQL service that holds the database.
    pub pg_service_id: String,
    /// Its container — also the host name the linked service connects to.
    pub container: String,
    pub superuser: String,
    /// Role and database name (the same).
    pub name: String,
    pub password: String,
    /// The PostgreSQL service was created by this request and is still
    /// starting: the role and database do not exist yet.
    pub pending: bool,
}

/// How long [`wait_and_provision`] waits for a new PostgreSQL to accept
/// connections. Covers the image pull on a slow link.
const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// A PostgreSQL role/database name for the service called `service_name`:
/// lower case, `[a-z0-9_]` only, starting with a letter, at most 63 bytes.
pub(crate) fn db_name_for(service_name: &str) -> String {
    let mut s: String = service_name
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '_'
            }
        })
        .collect();
    if !s.starts_with(|c: char| c.is_ascii_lowercase()) {
        s.insert_str(0, "db_");
    }
    s.truncate(63);
    s
}

fn pg_url(name: &str, password: &str, host: &str) -> String {
    format!("postgresql://{name}:{password}@{host}:5432/{name}")
}

fn container_for(service_name: &str) -> String {
    format!("pier-{}", service_name.to_lowercase().replace(' ', "-"))
}

fn bad(key: &str) -> AppError {
    AppError::BadRequest(crate::i18n::te(key))
}

/// Resolve the template's `type = "database"` field into `vars`.
///
/// Returns the linked database when one was created (or will be, for a new
/// PostgreSQL), so the caller can drop it if the service itself fails to be
/// created, or wait for it before deploying.
pub(crate) async fn prepare(
    state: &SharedState,
    user: &AuthUser,
    body: &CreateResourceRequest,
    item: &CatalogItem,
    name: &str,
    vars: &mut HashMap<String, String>,
) -> AppResult<Option<LinkedDb>> {
    let Some((key, field)) = item
        .ui
        .as_ref()
        .and_then(|ui| ui.fields.iter().find(|(_, f)| f.field_type == "database"))
    else {
        return Ok(None);
    };
    let target = field
        .maps_to
        .clone()
        .unwrap_or_else(|| "DATABASE_URL".to_string());
    let choice = body
        .config
        .get(key)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    // The generic field handling copied the raw choice into `vars`; replace it.
    vars.remove(&target);
    vars.remove(key);

    if choice.is_empty() {
        return Ok(None);
    }
    if choice.starts_with("postgres://") || choice.starts_with("postgresql://") {
        vars.insert(target, choice);
        return Ok(None);
    }

    let (service_ref, version) =
        match (choice.strip_prefix("service:"), choice.strip_prefix("new:")) {
            (Some(id), _) => (Some(id.trim().to_string()), None),
            (_, Some(v)) => (None, Some(v.trim().to_string())),
            _ => return Err(bad("errors.resources.linked_db_invalid")),
        };

    // Both modes run psql through the local Docker daemon.
    if body.deployment_mode.as_deref() == Some("cluster") || !target_is_local(state, body) {
        return Err(bad("errors.resources.linked_db_local_only"));
    }

    let password = catalog::generate_password(32);
    let db_name = db_name_for(name);

    if let Some(pg_id) = service_ref {
        // The caller must be allowed to manage that database's service —
        // otherwise a member of one project could create roles in the
        // PostgreSQL of another.
        enforce_resource_role(state, user, &pg_id, ProjectRole::Editor)?;
        let row = {
            let db = state
                .db
                .lock()
                .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
            let remote = super::resources::service_on_remote_server(&db, &pg_id);
            db.query_row(
                "SELECT catalog_id, name, status, cluster_mode, env_json FROM services WHERE id = ?1",
                [&pg_id],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .ok()
            .map(|row| (row, remote))
        };
        let Some(((catalog_id, pg_name, status, cluster_mode, env_json), remote)) = row else {
            return Err(bad("errors.resources.linked_db_not_found"));
        };
        if !field.engines.contains(&catalog_id) {
            return Err(bad("errors.resources.linked_db_wrong_engine"));
        }
        if remote || cluster_mode.as_deref() == Some("cluster") {
            return Err(bad("errors.resources.linked_db_local_only"));
        }
        if status != "running" {
            return Err(bad("errors.resources.linked_db_not_running"));
        }
        let env: HashMap<String, String> =
            serde_json::from_str(&crate::crypto::decrypt_env_json(env_json.as_deref()))
                .unwrap_or_default();
        let superuser = env
            .get("POSTGRES_USER")
            .filter(|u| !u.is_empty())
            .cloned()
            .unwrap_or_else(|| "postgres".to_string());
        let container = container_for(&pg_name);

        provision_pg_database(state, &pg_id, &container, &superuser, &db_name, &password).await?;
        vars.insert(target, pg_url(&db_name, &password, &container));
        return Ok(Some(LinkedDb {
            pg_service_id: pg_id,
            container,
            superuser,
            name: db_name,
            password,
            pending: false,
        }));
    }

    // new:<version> — a separate, ordinary PostgreSQL service.
    let version = version.unwrap_or_default();
    if !field.new_versions.contains(&version) {
        return Err(bad("errors.resources.linked_db_invalid"));
    }
    let pg_name = format!("{name}-db");
    if super::resources::check_name_available(state, body.project_id.as_deref(), &pg_name).is_err()
    {
        return Err(AppError::BadRequest(crate::i18n::te_args(
            "errors.resources.linked_db_name_taken",
            &[("name", &pg_name)],
        )));
    }
    let pg_body = CreateResourceRequest {
        catalog_id: "postgresql".to_string(),
        name: pg_name.clone(),
        project_id: body.project_id.clone(),
        network_id: body.network_id.clone(),
        server_id: body.server_id.clone(),
        config: HashMap::from([("version".to_string(), version)]),
        source_id: None,
        deployment_mode: None,
        node_count: None,
        node_distribution: Vec::new(),
        host_port: None,
    };
    let created = super::resources::create_resource(state.clone(), user.clone(), pg_body).await?;
    let pg_id = created
        .0
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let container = container_for(&pg_name);
    vars.insert(target, pg_url(&db_name, &password, &container));
    Ok(Some(LinkedDb {
        pg_service_id: pg_id,
        container,
        superuser: "postgres".to_string(),
        name: db_name,
        password,
        pending: true,
    }))
}

/// Same rule as the create handler: an absent id, or one that does not
/// resolve, means this server.
fn target_is_local(state: &SharedState, body: &CreateResourceRequest) -> bool {
    let Some(sid) = body
        .server_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return true;
    };
    state.db.lock().is_ok_and(|db| {
        db.query_row("SELECT is_local FROM servers WHERE id = ?1", [sid], |r| {
            r.get::<_, bool>(0)
        })
        .unwrap_or(true)
    })
}

/// For a `pending` link: wait until the new PostgreSQL accepts TCP
/// connections, then create the role and database. Returns a message for the
/// deployment log either way.
///
/// TCP, not the socket: during first boot the image runs a temporary server
/// that listens on the socket only, and stops it again once init is done.
pub(crate) async fn wait_and_provision(
    state: &SharedState,
    linked: &LinkedDb,
) -> Result<String, String> {
    let deadline = std::time::Instant::now() + READY_TIMEOUT;
    loop {
        let pg_status: Option<String> = state.db.lock().ok().and_then(|db| {
            db.query_row(
                "SELECT status FROM services WHERE id = ?1",
                [&linked.pg_service_id],
                |r| r.get(0),
            )
            .ok()
        });
        match pg_status.as_deref() {
            None => {
                return Err(format!(
                    "PostgreSQL service {} was removed",
                    linked.container
                ))
            }
            Some("failed") => {
                return Err(format!(
                    "PostgreSQL {} failed to deploy — see its Deployments tab",
                    linked.container
                ))
            }
            _ => {}
        }
        let ready = super::databases::exec_checked(
            &state.docker,
            &linked.container,
            &[
                "pg_isready",
                "-h",
                "127.0.0.1",
                "-U",
                &linked.superuser,
                "-d",
                "postgres",
            ],
        )
        .await
        .is_ok();
        if ready {
            break;
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "PostgreSQL {} did not accept connections within {} minutes",
                linked.container,
                READY_TIMEOUT.as_secs() / 60
            ));
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }

    provision_pg_database(
        state,
        &linked.pg_service_id,
        &linked.container,
        &linked.superuser,
        &linked.name,
        &linked.password,
    )
    .await
    .map_err(|e| format!("Creating database {}: {e}", linked.name))?;
    Ok(format!(
        "PostgreSQL {} is ready; created database and role {}",
        linked.container, linked.name
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_names_are_plain_postgres_identifiers() {
        assert_eq!(db_name_for("bugsink"), "bugsink");
        assert_eq!(db_name_for("My Bugsink-1"), "my_bugsink_1");
        assert_eq!(db_name_for("1st"), "db_1st");
        assert_eq!(db_name_for("Ёж"), "db___");
        assert_eq!(db_name_for(&"a".repeat(80)).len(), 63);
    }

    #[test]
    fn url_points_at_the_container() {
        assert_eq!(
            pg_url("bugsink", "pw", "pier-pg"),
            "postgresql://bugsink:pw@pier-pg:5432/bugsink"
        );
        assert_eq!(container_for("My PG"), "pier-my-pg");
    }
}
