use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;

use crate::error::{AppError, AppResult};
use crate::state::SharedState;

#[derive(Deserialize)]
pub struct CreateS3Request {
    pub name: String,
    #[serde(default = "default_s3_type")]
    pub storage_type: String,
    pub endpoint: String,
    #[serde(default)]
    pub region: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
    #[serde(default)]
    pub key_prefix: Option<String>,
    /// `https://host/bucket` (true) or `https://bucket.host` (false).
    #[serde(default = "default_true")]
    pub path_style: bool,
}

#[derive(Deserialize)]
pub struct UpdateS3Request {
    pub name: String,
    #[serde(default = "default_s3_type")]
    pub storage_type: String,
    pub endpoint: String,
    #[serde(default)]
    pub region: String,
    pub bucket: String,
    pub access_key: String,
    #[serde(default)]
    pub secret_key: String,
    #[serde(default)]
    pub key_prefix: Option<String>,
    /// `https://host/bucket` (true) or `https://bucket.host` (false).
    #[serde(default = "default_true")]
    pub path_style: bool,
}

fn default_s3_type() -> String {
    "s3".to_string()
}

fn default_true() -> bool {
    true
}

/// Strip leading/trailing slashes and whitespace; the join in build_s3_key
/// adds the separator itself, so the stored value never includes them.
fn normalize_prefix(p: &str) -> String {
    p.trim().trim_matches('/').to_string()
}

/// GET /api/v1/s3
pub async fn list(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let mut stmt = db.prepare(
        "SELECT id, name, storage_type, endpoint, region, bucket, access_key, key_prefix, created_at,
                path_style
         FROM s3_storages WHERE is_active = 1 ORDER BY created_at DESC",
    )?;
    let items: Vec<serde_json::Value> = stmt
        .query_map([], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "name": row.get::<_, String>(1)?,
                "storage_type": row.get::<_, String>(2)?,
                "endpoint": row.get::<_, String>(3)?,
                "region": row.get::<_, String>(4)?,
                "bucket": row.get::<_, String>(5)?,
                "access_key": crate::s3::credential(row, 6)?,
                "key_prefix": row.get::<_, String>(7)?,
                "created_at": row.get::<_, String>(8)?,
                "path_style": row.get::<_, bool>(9)?,
            }))
        })?
        .filter_map(|r| r.ok())
        .collect();
    Ok(Json(items))
}

/// POST /api/v1/s3
pub async fn create(
    State(state): State<SharedState>,
    Json(body): Json<CreateS3Request>,
) -> AppResult<impl IntoResponse> {
    if body.name.trim().is_empty()
        || body.endpoint.trim().is_empty()
        || body.bucket.trim().is_empty()
    {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.s3.required_fields",
        )));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let key_prefix = body
        .key_prefix
        .as_deref()
        .map(normalize_prefix)
        .unwrap_or_else(|| "pier-backups".to_string());
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    db.execute(
        "INSERT INTO s3_storages (id, name, storage_type, endpoint, region, bucket, access_key, secret_key, key_prefix, path_style)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        rusqlite::params![
            id,
            body.name.trim(),
            body.storage_type,
            body.endpoint.trim(),
            body.region,
            body.bucket.trim(),
            body.access_key,
            body.secret_key,
            key_prefix,
            body.path_style,
        ],
    )?;
    Ok(Json(serde_json::json!({"ok": true, "id": id})))
}

/// PUT /api/v1/s3/{id}
pub async fn update(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateS3Request>,
) -> AppResult<impl IntoResponse> {
    if body.name.trim().is_empty()
        || body.endpoint.trim().is_empty()
        || body.bucket.trim().is_empty()
    {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.s3.required_fields",
        )));
    }
    let key_prefix = body.key_prefix.as_deref().map(normalize_prefix);
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let rows = match (body.secret_key.is_empty(), key_prefix) {
        (true, None) => db.execute(
            "UPDATE s3_storages
             SET name = ?1, storage_type = ?2, endpoint = ?3, region = ?4,
                 bucket = ?5, access_key = ?6
             WHERE id = ?7",
            rusqlite::params![
                body.name.trim(),
                body.storage_type,
                body.endpoint.trim(),
                body.region,
                body.bucket.trim(),
                body.access_key,
                id,
            ],
        )?,
        (true, Some(prefix)) => db.execute(
            "UPDATE s3_storages
             SET name = ?1, storage_type = ?2, endpoint = ?3, region = ?4,
                 bucket = ?5, access_key = ?6, key_prefix = ?7
             WHERE id = ?8",
            rusqlite::params![
                body.name.trim(),
                body.storage_type,
                body.endpoint.trim(),
                body.region,
                body.bucket.trim(),
                body.access_key,
                prefix,
                id,
            ],
        )?,
        (false, None) => db.execute(
            "UPDATE s3_storages
             SET name = ?1, storage_type = ?2, endpoint = ?3, region = ?4,
                 bucket = ?5, access_key = ?6, secret_key = ?7
             WHERE id = ?8",
            rusqlite::params![
                body.name.trim(),
                body.storage_type,
                body.endpoint.trim(),
                body.region,
                body.bucket.trim(),
                body.access_key,
                body.secret_key,
                id,
            ],
        )?,
        (false, Some(prefix)) => db.execute(
            "UPDATE s3_storages
             SET name = ?1, storage_type = ?2, endpoint = ?3, region = ?4,
                 bucket = ?5, access_key = ?6, secret_key = ?7, key_prefix = ?8
             WHERE id = ?9",
            rusqlite::params![
                body.name.trim(),
                body.storage_type,
                body.endpoint.trim(),
                body.region,
                body.bucket.trim(),
                body.access_key,
                body.secret_key,
                prefix,
                id,
            ],
        )?,
    };
    if rows == 0 {
        return Err(AppError::NotFound(crate::i18n::te_args(
            "errors.s3.storage_not_found",
            &[("v", &id)],
        )));
    }
    db.execute(
        "UPDATE s3_storages SET path_style = ?1 WHERE id = ?2",
        rusqlite::params![body.path_style, id],
    )?;
    Ok(Json(serde_json::json!({"ok": true})))
}

/// DELETE /api/v1/s3/{id}
pub async fn remove(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let rows = db.execute("DELETE FROM s3_storages WHERE id = ?1", [&id])?;
    if rows == 0 {
        return Err(AppError::NotFound(crate::i18n::te_args(
            "errors.s3.storage_not_found",
            &[("v", &id)],
        )));
    }
    Ok(Json(serde_json::json!({"ok": true})))
}

/// POST /api/v1/s3/{id}/test
pub async fn test(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let (storage_type, endpoint, region, bucket, access_key, secret_key, path_style) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT storage_type, endpoint, region, bucket, access_key, secret_key, path_style
             FROM s3_storages WHERE id = ?1",
            [&id],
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
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.s3.storage_not_found",
                &[("v", &id)],
            ))
        })?
    };

    match storage_type.as_str() {
        "bunny" => {
            crate::s3::bunny::test_connection(&bucket, &access_key, &endpoint)
                .await
                .map_err(|e| {
                    AppError::BadRequest(crate::i18n::te_args(
                        "errors.s3.bunny_test_failed",
                        &[("v", &e.to_string())],
                    ))
                })?;
        }
        _ => {
            crate::s3::test_connection(
                &endpoint,
                &region,
                &bucket,
                &access_key,
                &secret_key,
                path_style,
            )
            .await
            .map_err(|e| {
                AppError::BadRequest(crate::i18n::te_args(
                    "errors.s3.test_failed",
                    &[("v", &e.to_string())],
                ))
            })?;
        }
    }

    Ok(Json(
        serde_json::json!({"ok": true, "message": "Connection successful"}),
    ))
}
