//! Promotion bundle — Mode 3 (pier-agent → pier-core).
//!
//! For a given `server_id` (typically a remote agent), collects every row
//! this Core knows about that relates to that server, plus global configuration
//! tables whose data the standalone instance will need, and serializes it as
//! a single JSON document.
//!
//! The bundle is designed to be fed into a fresh `pier-core` via the
//! `--import-bundle` CLI flag, giving the newly-promoted instance the same
//! view it had as an agent — minus users/sessions (so the new operator
//! creates their own admin) and minus federation state.

use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::Json;
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::auth::audit::{self, AuthEvent};
use crate::auth::middleware::AuthUser;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use crate::transfer;

/// In a bundle, a secret stands as `{"__pier_secret": "<plain value>"}`. The
/// importing panel encrypts it with its own key; see [`reveal_secrets`].
const SECRET_FIELD: &str = "__pier_secret";

#[derive(Debug, Serialize, Deserialize)]
pub struct PromoteBundle {
    pub schema_version: u32,
    pub pier_version: String,
    pub exported_at: String,
    pub source_server_id: String,
    pub source_server_name: String,
    /// Each entry: `table_name` → list of rows (row = JSON object, keys = column names).
    /// Order within the top-level map is significant: tables referenced by foreign keys
    /// come before their referents. `serde_json::Map` preserves insertion order.
    pub tables: Map<String, Value>,
}

/// Current bundle schema version. Bumped when the set of tables or column
/// semantics changes in a way the importer must detect.
pub const BUNDLE_SCHEMA_VERSION: u32 = 1;

#[derive(Deserialize)]
pub struct BundleRequest {
    /// Transfer password the bundle is sealed with.
    #[serde(default)]
    pub transfer_password: String,
}

/// POST /api/v1/servers/{id}/promote-bundle — build the bundle, seal it with
/// the transfer password and return it as JSON.
pub async fn bundle(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    Json(body): Json<BundleRequest>,
) -> AppResult<impl IntoResponse> {
    check_transfer_password(&body.transfer_password)?;
    let (bundle, server_name) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

        let (server_name, is_local): (String, bool) = db
            .query_row(
                "SELECT name, is_local FROM servers WHERE id = ?1",
                [&id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
            )
            .map_err(|_| {
                AppError::NotFound(crate::i18n::te_args(
                    "errors.promote.server_not_found",
                    &[("v", &id)],
                ))
            })?;
        if is_local {
            return Err(AppError::BadRequest(crate::i18n::te(
                "errors.promote.local_server_full_core",
            )));
        }
        (build_bundle(&db, &id, &server_name)?, server_name)
    };

    let sealed = seal_bundle(bundle, body.transfer_password).await?;
    audit_export(&state, &user.id, &server_name, "download");
    Ok(Json(sealed))
}

/// The transfer password must be as strong as an account password: the
/// sealed bundle holds every secret the server's services use.
fn check_transfer_password(pw: &str) -> AppResult<()> {
    if pw.is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.transfer.password_required",
        )));
    }
    crate::auth::password::validate_password_strength(pw, &[]).map_err(AppError::BadRequest)
}

/// Put the secrets in plain form and seal the bundle with `password`.
/// Key derivation takes a moment, so it runs off the async runtime.
async fn seal_bundle(mut bundle: PromoteBundle, password: String) -> AppResult<transfer::Sealed> {
    reveal_secrets(&mut bundle.tables, &crate::crypto::get_secret_key());
    let plain = serde_json::to_vec(&bundle).map_err(anyhow::Error::from)?;
    let sealed = tokio::task::spawn_blocking(move || {
        transfer::seal(
            &plain,
            &password,
            &bundle.source_server_name,
            &bundle.exported_at,
        )
    })
    .await
    .map_err(anyhow::Error::from)??;
    Ok(sealed)
}

fn audit_export(state: &SharedState, user_id: &str, server_name: &str, how: &str) {
    audit::log(
        state,
        AuthEvent::SecretsExported,
        Some(user_id),
        None,
        None,
        Some(serde_json::json!({ "scope": "promote_bundle", "server": server_name, "how": how })),
    );
}

/// Replace every value encrypted with this panel's key (`ENC:…`) by
/// `{"__pier_secret": "<plain>"}`, so the importing panel, which has its own
/// key, can encrypt it again. A value that does not decrypt is left as it is.
pub fn reveal_secrets(tables: &mut Map<String, Value>, key: &[u8; 32]) {
    for v in tables
        .values_mut()
        .filter_map(Value::as_array_mut)
        .flatten()
        .filter_map(Value::as_object_mut)
        .flat_map(|row| row.values_mut())
    {
        let Value::String(s) = &*v else { continue };
        if !s.starts_with("ENC:") {
            continue;
        }
        match crate::crypto::decrypt(s, key) {
            Ok(plain) => *v = serde_json::json!({ SECRET_FIELD: plain }),
            Err(e) => {
                tracing::warn!("Transfer bundle: a secret did not decrypt ({e}), copied as is")
            }
        }
    }
}

#[derive(Deserialize, Default)]
pub struct PromoteRequest {
    #[serde(default)]
    pub core_download_url: Option<String>,
    #[serde(default)]
    pub core_port: Option<u16>,
    /// If true, remove the server from the local `servers` table after the
    /// agent accepted the promotion — the server will continue with its own
    /// pier-core panel and this Core will no longer know about it.
    #[serde(default = "default_true")]
    pub detach_after: bool,
    /// Transfer password the bundle is sealed with; the new panel asks for it
    /// on `/setup`.
    #[serde(default)]
    pub transfer_password: String,
}

fn default_true() -> bool {
    true
}

/// POST /api/v1/servers/{id}/promote — build bundle, push to agent, optionally detach.
pub async fn trigger(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    Json(body): Json<PromoteRequest>,
) -> AppResult<impl IntoResponse> {
    check_transfer_password(&body.transfer_password)?;
    // 1. Resolve server connection info + build bundle under a scoped lock.
    let (bundle, host, port, agent_token, tls_fingerprint) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

        let (name, host, port, agent_token, is_local, tls_fingerprint) = db
            .query_row(
                "SELECT name, host, port, agent_token, is_local, agent_tls_fingerprint
                 FROM servers WHERE id = ?1",
                [&id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, bool>(4)?,
                        row.get::<_, Option<String>>(5)?,
                    ))
                },
            )
            .map_err(|_| {
                AppError::NotFound(crate::i18n::te_args(
                    "errors.promote.server_not_found",
                    &[("id", &id)],
                ))
            })?;
        if is_local {
            return Err(AppError::BadRequest(crate::i18n::te(
                "errors.promote.local_server",
            )));
        }
        let bundle = build_bundle(&db, &id, &name)?;
        (bundle, host, port, agent_token, tls_fingerprint)
    };

    // 2. Seal with the transfer password and POST to the agent.
    let server_name = bundle.source_server_name.clone();
    let bundle = seal_bundle(bundle, body.transfer_password).await?;
    let url = format!(
        "https://{}/api/v1/agent/promote",
        crate::network::address::authority(&host, port)
    );
    let payload = serde_json::json!({
        "bundle": bundle,
        "core_download_url": body.core_download_url,
        "core_port": body.core_port,
    });
    let client = crate::network::agent_client::build_agent_client(
        tls_fingerprint.as_deref(),
        std::time::Duration::from_secs(60),
    )
    .map_err(AppError::Internal)?;
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {agent_token}"))
        .json(&payload)
        .send()
        .await
        .map_err(|e| {
            AppError::BadRequest(crate::i18n::te_args(
                "errors.promote.agent_unreachable",
                &[("v", &e.to_string())],
            ))
        })?;

    let status = resp.status();
    let body_val: serde_json::Value = resp.json().await.unwrap_or(serde_json::json!({}));
    if !status.is_success() {
        let err = body_val
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("agent rejected promotion")
            .to_string();
        return Err(AppError::BadRequest(crate::i18n::te_args(
            "errors.promote.agent_rejected",
            &[("v", &err)],
        )));
    }
    audit_export(&state, &user.id, &server_name, "agent");

    // 3. Optionally detach — drop the server record so this Core stops managing it.
    //    Deployed containers on the remote host continue running; the new pier-core
    //    will own them via the imported bundle.
    if body.detach_after {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.execute("DELETE FROM servers WHERE id = ?1 AND is_local = 0", [&id])?;
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "detached": body.detach_after,
        "agent_response": body_val,
    })))
}

/// Build the bundle. Split out so the same logic can be reused by a future
/// `POST /servers/{id}/promote` endpoint that pushes the bundle to the agent.
pub fn build_bundle(
    db: &Connection,
    server_id: &str,
    server_name: &str,
) -> AppResult<PromoteBundle> {
    let mut tables: Map<String, Value> = Map::new();

    // ── Projects that contain services on this server (parents must come first). ──
    tables.insert(
        "projects".into(),
        dump_rows(
            db,
            "SELECT * FROM projects WHERE id IN (
                SELECT DISTINCT project_id FROM services WHERE server_id = ?1 AND project_id IS NOT NULL
            )",
            &[server_id],
        )?,
    );

    // ── Global configuration. Copied in full so the standalone has everything. ──
    for table in [
        "s3_storages",
        "git_sources",
        "source_repos",
        "registry_credentials",
        "networks",
        "notification_channels",
        "alert_rules",
    ] {
        tables.insert(
            table.into(),
            dump_rows(db, &format!("SELECT * FROM {table}"), &[])?,
        );
    }

    // ── Per-server entities. Order respects FKs. ──
    tables.insert(
        "services".into(),
        dump_rows(
            db,
            "SELECT * FROM services WHERE server_id = ?1",
            &[server_id],
        )?,
    );
    tables.insert(
        "service_replicas".into(),
        dump_rows(
            db,
            "SELECT * FROM service_replicas
             WHERE server_id = ?1
                OR service_id IN (SELECT id FROM services WHERE server_id = ?1)",
            &[server_id],
        )?,
    );
    tables.insert(
        "port_allocations".into(),
        dump_rows(
            db,
            "SELECT * FROM port_allocations
             WHERE service_id IN (SELECT id FROM services WHERE server_id = ?1)",
            &[server_id],
        )?,
    );
    tables.insert(
        "domains".into(),
        dump_rows(
            db,
            "SELECT * FROM domains
             WHERE service_id IN (SELECT id FROM services WHERE server_id = ?1)",
            &[server_id],
        )?,
    );
    tables.insert(
        "backup_schedules".into(),
        dump_rows(
            db,
            "SELECT * FROM backup_schedules
             WHERE service_id IN (SELECT id FROM services WHERE server_id = ?1)",
            &[server_id],
        )?,
    );
    tables.insert(
        "backups".into(),
        dump_rows(
            db,
            "SELECT * FROM backups
             WHERE service_id IN (SELECT id FROM services WHERE server_id = ?1)",
            &[server_id],
        )?,
    );
    tables.insert(
        "deployments".into(),
        dump_rows(
            db,
            "SELECT * FROM deployments
             WHERE service_id IN (SELECT id FROM services WHERE server_id = ?1)",
            &[server_id],
        )?,
    );
    tables.insert(
        "deployment_logs".into(),
        dump_rows(
            db,
            "SELECT * FROM deployment_logs
             WHERE service_id IN (SELECT id FROM services WHERE server_id = ?1)",
            &[server_id],
        )?,
    );
    tables.insert(
        "database_credentials".into(),
        dump_rows(
            db,
            "SELECT * FROM database_credentials
             WHERE service_id IN (SELECT id FROM services WHERE server_id = ?1)",
            &[server_id],
        )?,
    );

    // Subset of settings that make sense to carry (whitelist — avoid dragging
    // infrastructure-specific keys like server.public_ip or cleanup schedules).
    tables.insert(
        "settings".into(),
        dump_rows(
            db,
            "SELECT * FROM settings WHERE key LIKE 'notifications.%' OR key LIKE 'alerts.%'",
            &[],
        )?,
    );

    Ok(PromoteBundle {
        schema_version: BUNDLE_SCHEMA_VERSION,
        pier_version: env!("CARGO_PKG_VERSION").to_string(),
        exported_at: chrono::Utc::now().to_rfc3339(),
        source_server_id: server_id.to_string(),
        source_server_name: server_name.to_string(),
        tables,
    })
}

/// Apply a previously-exported `PromoteBundle` to a freshly-initialised database.
///
/// Preconditions enforced here:
/// * Schema version of the bundle must match `BUNDLE_SCHEMA_VERSION`.
/// * The target DB must not already contain services (guards against importing
///   into a live instance and clobbering its data).
///
/// Rows are inserted with `INSERT OR IGNORE`; conflicts on primary keys or
/// unique indexes are skipped rather than aborting the whole import. A summary
/// of inserted/skipped counts is returned.
///
/// Secrets the exporting panel revealed (see [`reveal_secrets`]) are encrypted
/// with `key`, this panel's secret key.
pub fn import_bundle(
    db: &Connection,
    bundle: &PromoteBundle,
    key: &[u8; 32],
) -> anyhow::Result<ImportSummary> {
    if bundle.schema_version != BUNDLE_SCHEMA_VERSION {
        anyhow::bail!(
            "bundle schema version {} does not match importer version {}",
            bundle.schema_version,
            BUNDLE_SCHEMA_VERSION
        );
    }

    let existing_services: i64 = db.query_row("SELECT COUNT(*) FROM services", [], |r| r.get(0))?;
    if existing_services > 0 {
        anyhow::bail!(
            "target database already contains {existing_services} services; \
             import-bundle refuses to run on a populated instance"
        );
    }

    let mut summary = ImportSummary::default();
    for (table, rows_value) in &bundle.tables {
        let rows = rows_value
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("table '{table}' is not a JSON array"))?;
        for row in rows {
            let mut obj = row
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("row in '{table}' is not an object"))?
                .clone();
            // The promoted server is this panel's own (local) server now,
            // which the panel records as no server at all.
            if let Some(v) = obj.get_mut("server_id") {
                if v.as_str() == Some(bundle.source_server_id.as_str()) {
                    *v = Value::Null;
                }
            }
            let inserted = match insert_row(db, table, &obj, key) {
                Ok(n) => n,
                // A row that points at something the bundle does not carry
                // (another project's registry login, a replica on another
                // server) has nothing to belong to here.
                Err(e) if is_foreign_key_error(&e) => {
                    tracing::warn!(
                        "Import: skipped a row of {table} that refers to data not in the bundle"
                    );
                    *summary.skipped.entry(table.clone()).or_insert(0) += 1;
                    0
                }
                Err(e) => return Err(e),
            };
            *summary.per_table.entry(table.clone()).or_insert(0) += inserted as u64;
            summary.total_rows += inserted as u64;
        }
    }
    Ok(summary)
}

fn is_foreign_key_error(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(f, _))
            if f.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
    )
}

#[derive(Debug, Default, Serialize)]
pub struct ImportSummary {
    pub total_rows: u64,
    pub per_table: std::collections::BTreeMap<String, u64>,
    /// Rows left out because they refer to data the bundle does not carry.
    pub skipped: std::collections::BTreeMap<String, u64>,
}

/// Insert a single JSON row into `table` using INSERT OR IGNORE.
/// Returns the number of rows actually inserted (0 if the row was skipped).
fn insert_row(
    db: &Connection,
    table: &str,
    row: &Map<String, Value>,
    key: &[u8; 32],
) -> anyhow::Result<usize> {
    if row.is_empty() {
        return Ok(0);
    }
    let cols: Vec<&str> = row.keys().map(String::as_str).collect();
    let placeholders: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
    let sql = format!(
        "INSERT OR IGNORE INTO {table} ({}) VALUES ({})",
        cols.iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(","),
        placeholders.join(",")
    );

    let params: Vec<Box<dyn rusqlite::ToSql>> = cols
        .iter()
        .map(|c| json_to_sql(&row[*c], key))
        .collect::<anyhow::Result<_>>()?;
    let params_refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
    let affected = db.execute(&sql, params_refs.as_slice())?;
    Ok(affected)
}

fn json_to_sql(v: &Value, key: &[u8; 32]) -> anyhow::Result<Box<dyn rusqlite::ToSql>> {
    if let Some(plain) = v
        .as_object()
        .filter(|o| o.len() == 1)
        .and_then(|o| o.get(SECRET_FIELD))
        .and_then(Value::as_str)
    {
        return Ok(Box::new(
            crate::crypto::encrypt(plain, key).map_err(anyhow::Error::msg)?,
        ));
    }
    Ok(match v {
        Value::Null => Box::new(Option::<String>::None),
        Value::Bool(b) => Box::new(*b as i64),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Box::new(i)
            } else if let Some(f) = n.as_f64() {
                Box::new(f)
            } else {
                Box::new(n.to_string())
            }
        }
        Value::String(s) => {
            if let Some(b64) = s.strip_prefix("__blob_b64:") {
                use base64::Engine;
                Box::new(
                    base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map_err(|e| anyhow::anyhow!("blob decode: {e}"))?,
                )
            } else {
                Box::new(s.clone())
            }
        }
        Value::Array(_) | Value::Object(_) => Box::new(serde_json::to_string(v)?),
    })
}

/// Run a SELECT and return each row as a JSON object keyed by column name.
/// Supports parameterised queries with string parameters (sufficient for our joins on server_id).
fn dump_rows(db: &Connection, sql: &str, params: &[&str]) -> AppResult<Value> {
    let mut stmt = db.prepare(sql)?;
    let column_names: Vec<String> = stmt.column_names().map(String::from).collect();
    let params_dyn: Vec<&dyn rusqlite::ToSql> =
        params.iter().map(|p| p as &dyn rusqlite::ToSql).collect();
    let mut rows = stmt.query(params_dyn.as_slice())?;
    let mut out: Vec<Value> = Vec::new();
    while let Some(row) = rows.next()? {
        let mut obj = Map::new();
        for (idx, name) in column_names.iter().enumerate() {
            let v = match row.get_ref(idx)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(i) => Value::Number(i.into()),
                ValueRef::Real(f) => serde_json::Number::from_f64(f)
                    .map(Value::Number)
                    .unwrap_or(Value::Null),
                ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
                ValueRef::Blob(b) => {
                    use base64::Engine;
                    Value::String(format!(
                        "__blob_b64:{}",
                        base64::engine::general_purpose::STANDARD.encode(b)
                    ))
                }
            };
            obj.insert(name.clone(), v);
        }
        out.push(Value::Object(obj));
    }
    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{decrypt, encrypt};

    #[test]
    fn secrets_move_from_the_old_panel_key_to_the_new_one() {
        let old_key: [u8; 32] = rand::random();
        let new_key: [u8; 32] = rand::random();
        let stranger: [u8; 32] = rand::random();
        let env = encrypt(r#"{"DB_PASSWORD":"s3cret"}"#, &old_key).unwrap();
        let unreadable = encrypt("lost", &stranger).unwrap();

        let mut tables = Map::new();
        tables.insert(
            "services".into(),
            serde_json::json!([
                {"id": "svc-1", "name": "api", "env_json": env, "labels": "{\"a\":1}", "server_id": "srv"},
                {"id": "svc-2", "name": "old", "env_json": unreadable.clone(), "labels": null},
            ]),
        );
        reveal_secrets(&mut tables, &old_key);
        let text = serde_json::to_string(&tables).unwrap();
        assert!(text.contains("s3cret"));
        assert_eq!(
            text.matches("ENC:").count(),
            1,
            "only the unreadable value stays encrypted"
        );

        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE servers (id TEXT PRIMARY KEY);
             CREATE TABLE projects (id TEXT PRIMARY KEY);
             CREATE TABLE services (id TEXT PRIMARY KEY, name TEXT, env_json TEXT, labels TEXT,
                 server_id TEXT REFERENCES servers(id), project_id TEXT REFERENCES projects(id));
             CREATE TABLE registry_credentials (id TEXT PRIMARY KEY,
                 project_id TEXT REFERENCES projects(id), password_enc TEXT);",
        )
        .unwrap();
        tables.insert(
            "registry_credentials".into(),
            serde_json::json!([
                {"id": "reg-global", "project_id": null, "password_enc": "x"},
                {"id": "reg-other", "project_id": "project-not-moved", "password_enc": "y"},
            ]),
        );
        let bundle = PromoteBundle {
            schema_version: BUNDLE_SCHEMA_VERSION,
            pier_version: "test".into(),
            exported_at: "2026-12-15T00:00:00Z".into(),
            source_server_id: "srv".into(),
            source_server_name: "node-1".into(),
            tables,
        };
        let summary = import_bundle(&db, &bundle, &new_key).unwrap();
        assert_eq!(summary.total_rows, 3);
        assert_eq!(summary.skipped.get("registry_credentials"), Some(&1));
        let server: Option<String> = db
            .query_row(
                "SELECT server_id FROM services WHERE id = 'svc-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(server, None, "the promoted server becomes the local one");

        let get = |id: &str| -> (String, Option<String>) {
            db.query_row(
                "SELECT env_json, labels FROM services WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        let (env1, labels1) = get("svc-1");
        assert!(env1.starts_with("ENC:"));
        assert_eq!(
            decrypt(&env1, &new_key).unwrap(),
            r#"{"DB_PASSWORD":"s3cret"}"#
        );
        assert!(decrypt(&env1, &old_key).is_err());
        assert_eq!(labels1.as_deref(), Some("{\"a\":1}"));
        assert_eq!(get("svc-2").0, unreadable);
    }
}
