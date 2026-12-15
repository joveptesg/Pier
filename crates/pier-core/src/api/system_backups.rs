//! System → Backups → Pier: the archives of Pier's own state made by
//! [`crate::system_backup`]. Owner only: an archive holds `PIER_SECRET`, which
//! decrypts every secret in the panel, and the panel's TLS key.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use tokio_util::io::ReaderStream;

use crate::auth::audit::{self, AuthEvent};
use crate::auth::middleware::AuthUser;
use crate::auth::password;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use crate::system_backup::{self, Sources};

/// "Create now" is refused while the newest archive is younger than this, so a
/// few clicks cannot push the week of daily copies out of the kept seven.
const MIN_INTERVAL_SECS: u64 = 5 * 60;

#[derive(Serialize)]
pub struct Entry {
    name: String,
    size_bytes: u64,
    /// RFC 3339, from the file's modification time.
    created_at: String,
}

#[derive(Deserialize)]
pub struct DownloadRequest {
    password: Option<String>,
}

fn entry(p: &std::path::Path) -> Option<Entry> {
    let meta = std::fs::metadata(p).ok()?;
    let created: chrono::DateTime<chrono::Utc> = meta.modified().ok()?.into();
    Some(Entry {
        name: p.file_name()?.to_string_lossy().into_owned(),
        size_bytes: meta.len(),
        created_at: created.to_rfc3339(),
    })
}

/// GET /api/v1/system-backups — newest first.
pub async fn list(State(state): State<SharedState>) -> AppResult<Json<Vec<Entry>>> {
    let dir = Sources::from_config(&state.config).backup_dir();
    let mut out: Vec<Entry> = system_backup::archives(&dir)
        .iter()
        .filter_map(|p| entry(p))
        .collect();
    out.reverse();
    Ok(Json(out))
}

/// POST /api/v1/system-backups — make an archive now.
pub async fn create(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
) -> AppResult<Json<Entry>> {
    let src = Sources::from_config(&state.config);
    if let Some(age) = system_backup::newest_archive_age(&src.backup_dir()) {
        if age.as_secs() < MIN_INTERVAL_SECS {
            let wait = (MIN_INTERVAL_SECS - age.as_secs()).div_ceil(60);
            return Err(AppError::Conflict(crate::i18n::te_args(
                "errors.system_backup.too_soon",
                &[("m", &wait.to_string())],
            )));
        }
    }
    let path = tokio::task::spawn_blocking(move || system_backup::create_now(&src))
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("backup task: {e}")))?
        .map_err(AppError::Internal)?;
    tracing::info!(
        "System backup created by {}: {}",
        user.username,
        path.file_name().unwrap_or_default().to_string_lossy()
    );
    entry(&path)
        .map(Json)
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("archive vanished after creation")))
}

/// POST /api/v1/system-backups/{name}/download — the archive itself.
///
/// Always asks for the account password, whatever the "password on delete"
/// setting says: the archive is enough to decrypt everything in the panel.
pub async fn download(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(name): Path<String>,
    Json(body): Json<DownloadRequest>,
) -> AppResult<Response> {
    if !system_backup::is_archive_name(&name) {
        return Err(AppError::NotFound(crate::i18n::te(
            "errors.system_backup.not_found",
        )));
    }
    {
        let db = state
            .db
            .lock()
            .map_err(|e| AppError::Internal(anyhow::anyhow!("DB lock: {e}")))?;
        let provided = body.password.as_deref().unwrap_or("").trim();
        if provided.is_empty() {
            return Err(AppError::Unauthorized);
        }
        let hash: String = db
            .query_row(
                "SELECT password FROM users WHERE id = ?1",
                [&user.id],
                |r| r.get(0),
            )
            .map_err(|_| AppError::Unauthorized)?;
        if !password::verify_password(provided, &hash)? {
            return Err(AppError::Unauthorized);
        }
    }

    let path = Sources::from_config(&state.config).backup_dir().join(&name);
    let file = std::fs::File::open(&path)
        .map_err(|_| AppError::NotFound(crate::i18n::te("errors.system_backup.not_found")))?;
    let size = file.metadata().map_err(anyhow::Error::from)?.len();

    audit::log(
        &state,
        AuthEvent::SecretsExported,
        Some(&user.id),
        None,
        None,
        Some(serde_json::json!({ "scope": "system_backup", "file": name })),
    );

    let body = Body::from_stream(ReaderStream::new(tokio::fs::File::from_std(file)));
    Ok((
        StatusCode::OK,
        [
            (CONTENT_TYPE, "application/gzip".to_string()),
            (CONTENT_LENGTH, size.to_string()),
            (
                CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
            (CACHE_CONTROL, "no-store".to_string()),
        ],
        body,
    )
        .into_response())
}
