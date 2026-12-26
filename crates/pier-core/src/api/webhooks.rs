use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::Json;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::deploy::{self, git_ref, CommitInfo, GitRef};
use crate::error::{AppError, AppResult};
use crate::state::SharedState;

type HmacSha256 = Hmac<Sha256>;

/// How long the diff-fallback git fetch may run before we give up and treat the
/// push as "everything changed" (fail-safe). Keeps the webhook handler well
/// inside provider delivery timeouts even when the payload was truncated.
const DIFF_FALLBACK_TIMEOUT: Duration = Duration::from_secs(8);

/// POST /api/v1/webhooks/github — receive GitHub push webhook.
pub async fn github(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> AppResult<impl IntoResponse> {
    // Parse event type
    let event = headers
        .get("X-GitHub-Event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    // Handle installation events (GitHub App installed/updated)
    if event == "installation" || event == "installation_repositories" {
        let payload: serde_json::Value = serde_json::from_slice(&body).map_err(|e| {
            AppError::BadRequest(crate::i18n::te_args(
                "errors.webhooks.invalid_json",
                &[("error", &e.to_string())],
            ))
        })?;

        let action = payload["action"].as_str().unwrap_or("");
        if action == "created" || action == "added" {
            let installation_id = payload["installation"]["id"].as_i64().unwrap_or(0);
            let app_id = payload["installation"]["app_id"].as_i64().unwrap_or(0);

            if installation_id > 0 && app_id > 0 {
                if let Ok(db) = state.db.lock() {
                    let rows = db.execute(
                        "UPDATE git_sources SET installation_id = ?1 WHERE app_id = ?2 AND source_type = 'github-app'",
                        rusqlite::params![installation_id, app_id.to_string()],
                    ).unwrap_or(0);
                    if rows > 0 {
                        tracing::info!(
                            "GitHub App installation_id {installation_id} saved for app {app_id}"
                        );
                    }
                }
            }
        }

        return Ok(Json(
            serde_json::json!({"ok": true, "event": "installation"}),
        ));
    }

    if event != "push" {
        return Ok(Json(
            serde_json::json!({"ok": true, "skipped": "not a push event"}),
        ));
    }

    let signature = headers
        .get("X-Hub-Signature-256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    // Parse payload
    let payload: serde_json::Value = serde_json::from_slice(&body).map_err(|e| {
        AppError::BadRequest(crate::i18n::te_args(
            "errors.webhooks.invalid_json",
            &[("error", &e.to_string())],
        ))
    })?;

    let repo_url = payload["repository"]["html_url"]
        .as_str()
        .or_else(|| payload["repository"]["clone_url"].as_str())
        .unwrap_or("");

    let Some(pushed) = pushed_ref(&payload) else {
        return Ok(Json(
            serde_json::json!({"ok": true, "skipped": "nothing to deploy for this ref"}),
        ));
    };

    let commit_sha = payload["after"].as_str().unwrap_or("");
    let before = payload["before"].as_str();
    let commit_message = payload["head_commit"]["message"].as_str().unwrap_or("push");

    if repo_url.is_empty() || commit_sha.is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.webhooks.missing_repo_or_sha",
        )));
    }

    let changed_from_payload = changed_paths_from_github(&payload);
    let sig = SignatureCheck::GitHub {
        body: &body,
        signature,
    };

    let resp = dispatch_push(
        &state,
        repo_url,
        &pushed,
        commit_sha,
        before,
        commit_message,
        changed_from_payload,
        sig,
    )
    .await?;
    Ok(Json(resp))
}

/// POST /api/v1/webhooks/gitlab — receive GitLab push webhook.
pub async fn gitlab(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> AppResult<impl IntoResponse> {
    let event = headers
        .get("X-Gitlab-Event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    if event != "Push Hook" && event != "Tag Push Hook" {
        return Ok(Json(
            serde_json::json!({"ok": true, "skipped": "not a push event"}),
        ));
    }

    let gitlab_token = headers
        .get("X-Gitlab-Token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    // Parse payload
    let payload: serde_json::Value = serde_json::from_slice(&body).map_err(|e| {
        AppError::BadRequest(crate::i18n::te_args(
            "errors.webhooks.invalid_json",
            &[("error", &e.to_string())],
        ))
    })?;

    let repo_url = payload["project"]["web_url"].as_str().unwrap_or("");

    let Some(pushed) = pushed_ref(&payload) else {
        return Ok(Json(
            serde_json::json!({"ok": true, "skipped": "nothing to deploy for this ref"}),
        ));
    };

    let commit_sha = payload["after"].as_str().unwrap_or("");
    let before = payload["before"].as_str();
    let commit_message = payload["commits"]
        .as_array()
        .and_then(|c| c.last())
        .and_then(|c| c["message"].as_str())
        .unwrap_or("push");

    if repo_url.is_empty() || commit_sha.is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.webhooks.missing_repo_or_sha",
        )));
    }

    let changed_from_payload = changed_paths_from_gitlab(&payload);
    let sig = SignatureCheck::GitLab {
        token: gitlab_token,
    };

    let resp = dispatch_push(
        &state,
        repo_url,
        &pushed,
        commit_sha,
        before,
        commit_message,
        changed_from_payload,
        sig,
    )
    .await?;
    Ok(Json(resp))
}

/// The branch or tag a push created or moved. `None` when there is nothing to
/// deploy: the ref was deleted (GitHub and GitLab send an all-zero `after`), or
/// it is neither a branch nor a tag.
fn pushed_ref(payload: &serde_json::Value) -> Option<GitRef> {
    let after = payload["after"].as_str().unwrap_or("");
    let deleted = payload["deleted"].as_bool().unwrap_or(false)
        || (!after.is_empty() && after.bytes().all(|b| b == b'0'));
    if deleted {
        return None;
    }
    GitRef::from_full(payload["ref"].as_str().unwrap_or("")).filter(GitRef::is_valid)
}

/// Per-service webhook authenticity check. Under monorepo fan-out we verify the
/// SAME push body/token against the secrets of EACH candidate service — its own
/// and that of its git source — and only services that accept it (or have no
/// secret configured) are eligible to deploy.
enum SignatureCheck<'a> {
    GitHub { body: &'a [u8], signature: &'a str },
    GitLab { token: &'a str },
}

impl SignatureCheck<'_> {
    fn verify(&self, secret: &str) -> bool {
        match self {
            SignatureCheck::GitHub { body, signature } => {
                verify_github_signature(secret, body, signature).is_ok()
            }
            // Constant-time, matching what `verify_github_signature` gets for
            // free from `Mac::verify_slice`. GitLab hands us the shared secret
            // verbatim rather than an HMAC, so the comparison is ours to make:
            // `==` would short-circuit at the first differing byte.
            SignatureCheck::GitLab { token } => {
                bool::from(token.as_bytes().ct_eq(secret.as_bytes()))
            }
        }
    }
}

/// The set of repo-relative paths a push changed. `Everything` is the fail-safe
/// value used whenever we can't positively determine the change set (truncated
/// payload, force-push, missing diff base, fetch failure) — it makes every
/// matched service deploy, so we never silently skip a needed redeploy.
enum ChangedPaths {
    Known(HashSet<String>),
    Everything,
}

/// One service matched to an incoming push (by repo URL + branch or tag).
struct ServiceMatch {
    id: String,
    webhook_secret: Option<String>,
    /// Secret of the git source the service is deployed from. A repository's
    /// webhook has one secret, so this is what lets it reach every service of
    /// that repository.
    source_secret: Option<String>,
    auto_deploy: bool,
    root_path: Option<String>,
    watch_paths: Option<String>,
    last_deployed_sha: Option<String>,
    git_branch: Option<String>,
}

impl ServiceMatch {
    /// Whether the push is signed with the service's own secret or its source's.
    fn accepts(&self, sig: &SignatureCheck<'_>) -> bool {
        [&self.webhook_secret, &self.source_secret]
            .into_iter()
            .flatten()
            .any(|secret| !secret.is_empty() && sig.verify(secret))
    }
}

/// Fan out one push to every service following that branch or tag of the repo.
///
/// For each matched service in order: verify the push against the service's own
/// secret or its source's, honor its `auto_deploy` flag, then deploy it only if the push
/// touched a path it watches. A tag push names no changed files, so there the
/// tag pattern alone decides. Returns a JSON summary of started/skipped
/// services (the detail is also useful for debugging monorepo path rules).
#[allow(clippy::too_many_arguments)]
async fn dispatch_push(
    state: &SharedState,
    repo_url: &str,
    pushed: &GitRef,
    after: &str,
    before: Option<&str>,
    message: &str,
    changed_from_payload: Option<HashSet<String>>,
    sig: SignatureCheck<'_>,
) -> AppResult<serde_json::Value> {
    let services = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        find_services_by_repo(&db, repo_url, pushed)?
    };
    if services.is_empty() {
        tracing::debug!(
            "No matching service for {repo_url} {} {}",
            pushed.kind(),
            pushed.name()
        );
        return Ok(serde_json::json!({"ok": true, "skipped": "no matching service"}));
    }

    // 1. Per-service signature — load-bearing for multi-tenant repos. Checked
    // before anything else, so a push no service accepts costs nothing: no
    // git fetch for the change set, no deploy.
    // Signature outcomes only go to the log, never into `skipped` — see the
    // note above the return value.
    let mut accepted: Vec<ServiceMatch> = Vec::new();
    for svc in services {
        let sig_ok = match svc.webhook_secret.as_deref() {
            Some(secret) if !secret.is_empty() => svc.accepts(&sig),
            _ => {
                // Back-compat: services configured before webhook secrets
                // existed have none, and deploy on any push that names their
                // repo. Changing that would silently break working setups, so
                // it stays — but it is not something to leave unlogged.
                tracing::warn!(
                    service = %svc.id,
                    repo = %repo_url,
                    "Webhook accepted WITHOUT verification: no secret configured for this service"
                );
                true
            }
        };
        if sig_ok {
            accepted.push(svc);
        } else {
            tracing::warn!(
                service = %svc.id,
                repo = %repo_url,
                git_ref = %pushed.name(),
                "Webhook rejected: secret mismatch"
            );
        }
    }
    if accepted.is_empty() {
        // Nothing accepted the push. Answer exactly as we do for a repo we have
        // never seen, so a wrong secret is indistinguishable from a wrong repo
        // URL and this route can't be used to enumerate configured repos.
        return Ok(serde_json::json!({"ok": true, "skipped": "no matching service"}));
    }

    // Compute the change set ONCE for the whole push (shared across the
    // services that accepted it).
    let changed = match pushed {
        GitRef::Tag(_) => ChangedPaths::Everything,
        GitRef::Branch(_) => {
            compute_changed_paths(state, changed_from_payload, before, after, &accepted).await
        }
    };

    let mut started: Vec<String> = Vec::new();
    let mut skipped: Vec<serde_json::Value> = Vec::new();

    for svc in accepted {
        // 2. auto_deploy toggle.
        if !svc.auto_deploy {
            skipped.push(serde_json::json!({"id": svc.id, "reason": "auto_deploy disabled"}));
            continue;
        }

        // 3. Path triggers — only redeploy if a watched path changed.
        if !service_wants(&svc, &changed) {
            skipped.push(serde_json::json!({"id": svc.id, "reason": "no watched path changed"}));
            continue;
        }

        // 4. Spawn an independent pipeline for this service.
        let commit = CommitInfo {
            sha: after.to_string(),
            message: message.to_string(),
            // A service without a branch matches every branch push but has
            // always built `main`.
            git_ref: match pushed {
                GitRef::Tag(_) => pushed.clone(),
                GitRef::Branch(_) => {
                    GitRef::Branch(svc.git_branch.clone().unwrap_or_else(|| "main".to_string()))
                }
            },
        };
        let state_clone = Arc::clone(state);
        let sid = svc.id.clone();
        tokio::spawn(async move {
            deploy::run_pipeline(state_clone, sid, commit, "webhook").await;
        });
        started.push(svc.id);
    }

    // Layer C: declared dependents of the directly-affected services redeploy
    // too. An explicit operator-declared edge IS the consent, so we don't
    // re-check each dependent's auto_deploy or webhook signature here. Only
    // git-backed dependents are deployable; the rest are skipped. Each redeploys
    // on its OWN branch or deployed tag with a synthetic `dep-…` marker (its source didn't
    // change — only a dependency did), so it never overwrites last_deployed_sha.
    let mut dependents: Vec<String> = Vec::new();
    if !started.is_empty() {
        for (dep_id, git_ref) in deployable_dependents(state, &started) {
            let short = &after[..after.len().min(8)];
            let commit = CommitInfo {
                sha: format!("dep-{short}"),
                message: "Redeployed: a declared dependency changed".to_string(),
                git_ref,
            };
            let state_clone = Arc::clone(state);
            let sid = dep_id.clone();
            tokio::spawn(async move {
                deploy::run_pipeline(state_clone, sid, commit, "dependency").await;
            });
            dependents.push(dep_id);
        }
    }

    // This route is unauthenticated by construction — GitHub and GitLab have to
    // reach it — so the response must not double as a secret oracle. We cannot
    // hide success outright (a valid push visibly starts a deploy), but we can
    // refuse to say *which* service rejected the caller: under monorepo fan-out
    // the old per-service `"signature mismatch"` entries let one request test N
    // secrets and report exactly which one hit. Those outcomes now live only in
    // the log above. The reasons that remain in `skipped` (`auto_deploy
    // disabled`, `no watched path changed`) are secret-independent and are what
    // make monorepo path rules debuggable from the provider's delivery UI.
    Ok(serde_json::json!({
        "ok": true,
        "started": started,
        "dependents": dependents,
        "skipped": skipped,
    }))
}

/// Resolve the deployable dependents of the given seed services: the reverse-
/// dependency closure (excluding the seeds), filtered to services that have git
/// configured (others can't be redeployed from a push). A tag service that has
/// not deployed a tag yet has nothing to redeploy and is left out.
fn deployable_dependents(state: &SharedState, seeds: &[String]) -> Vec<(String, GitRef)> {
    let db = match state.db.lock() {
        Ok(db) => db,
        Err(_) => return Vec::new(),
    };
    let all = match deploy::deps::expand_with_dependents(&db, seeds) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("dependency expansion failed: {e}");
            return Vec::new();
        }
    };
    let seed_set: HashSet<&String> = seeds.iter().collect();
    let mut out = Vec::new();
    for dep_id in all.iter() {
        if seed_set.contains(dep_id) {
            continue;
        }
        let url: Option<String> = db
            .query_row(
                "SELECT git_repo_url FROM services WHERE id = ?1",
                [dep_id],
                |r| r.get(0),
            )
            .unwrap_or_default();
        if url.is_none_or(|u| u.is_empty()) {
            continue;
        }
        if let Ok(Some(git_ref)) = git_ref::configured_ref(&db, dep_id) {
            out.push((dep_id.clone(), git_ref));
        }
    }
    out
}

/// Find ALL services of the given repo that follow the pushed branch or tag.
///
/// A single repo can back many services (monorepo) — unlike the old single-row
/// lookup, this returns every match so the caller can fan out. URL is matched
/// in three normalized forms (`url`, stripped `.git`, re-suffixed `.git`).
fn find_services_by_repo(
    db: &rusqlite::Connection,
    repo_url: &str,
    pushed: &GitRef,
) -> AppResult<Vec<ServiceMatch>> {
    // Normalize URL: strip trailing .git
    let normalized = repo_url.trim_end_matches(".git");

    let mut stmt = db.prepare(
        "SELECT id, git_webhook_secret, auto_deploy, root_path, watch_paths, last_deployed_sha, git_branch, git_tag_pattern,
                (SELECT webhook_secret FROM git_sources WHERE git_sources.id = services.git_source_id)
         FROM services
         WHERE (git_repo_url = ?1 OR git_repo_url = ?2 OR git_repo_url = ?3)
           AND deploy_strategy = ?4
           AND (?4 = 'tag' OR git_branch = ?5 OR git_branch IS NULL)",
    )?;

    let rows = stmt.query_map(
        rusqlite::params![
            repo_url,
            normalized,
            format!("{normalized}.git"),
            pushed.kind(),
            pushed.name()
        ],
        |row| {
            Ok((
                ServiceMatch {
                    id: row.get(0)?,
                    webhook_secret: row.get(1)?,
                    source_secret: row.get(8)?,
                    auto_deploy: row.get::<_, Option<bool>>(2)?.unwrap_or(true),
                    root_path: row.get(3)?,
                    watch_paths: row.get(4)?,
                    last_deployed_sha: row.get(5)?,
                    git_branch: row.get(6)?,
                },
                row.get::<_, Option<String>>(7)?,
            ))
        },
    )?;

    let mut out = Vec::new();
    for r in rows {
        let (svc, pattern) = r?;
        if let GitRef::Tag(tag) = pushed {
            // Patterns are validated when saved; one that is missing or does
            // not compile matches nothing, a release must never go out by luck.
            let hit = pattern
                .and_then(|p| git_ref::tag_matcher(&p).ok())
                .is_some_and(|m| m.is_match(tag));
            if !hit {
                continue;
            }
        }
        out.push(svc);
    }
    Ok(out)
}

/// Resolve the change set for a push: trust the payload when it's complete,
/// otherwise fall back to a real `git diff`, and finally to `Everything`.
async fn compute_changed_paths(
    state: &SharedState,
    from_payload: Option<HashSet<String>>,
    before: Option<&str>,
    after: &str,
    services: &[ServiceMatch],
) -> ChangedPaths {
    // Primary: the webhook payload listed changed files and wasn't truncated.
    if let Some(paths) = from_payload {
        return ChangedPaths::Known(paths);
    }

    // Fallback: pick a usable diff base — payload `before`, else the most recent
    // last_deployed_sha among the matched services (they share repo+branch).
    let base = before
        .filter(|b| is_usable_base(b))
        .map(|b| b.to_string())
        .or_else(|| {
            services
                .iter()
                .find_map(|s| s.last_deployed_sha.clone())
                .filter(|b| is_usable_base(b))
        });

    let Some(base) = base else {
        return ChangedPaths::Everything;
    };
    // `after` comes from an unverified payload and ends up as a git argument:
    // anything but a commit hash falls back to the safe default.
    if !is_usable_base(after) {
        return ChangedPaths::Everything;
    }
    let Some(any) = services.first() else {
        return ChangedPaths::Everything;
    };

    // Network fetch can be slow; bound it so the webhook responds in time. On
    // timeout or any failure → Everything (fail-safe).
    match tokio::time::timeout(
        DIFF_FALLBACK_TIMEOUT,
        git_diff_paths(state, &any.id, &base, after),
    )
    .await
    {
        Ok(Some(paths)) => ChangedPaths::Known(paths),
        _ => ChangedPaths::Everything,
    }
}

/// A diff base is usable only if it's a non-empty, non-all-zero hex SHA.
fn is_usable_base(sha: &str) -> bool {
    sha.len() >= 7 && sha.bytes().all(|b| b.is_ascii_hexdigit()) && !sha.chars().all(|c| c == '0')
}

/// Best-effort `git diff --name-only base..after` for a service's repo.
///
/// The deploy clone is `--depth 1` and lives elsewhere, so we fetch the two
/// endpoints into a throwaway dir using the service's authenticated clone URL.
/// Returns `None` on any failure (caller treats that as `Everything`).
async fn git_diff_paths(
    state: &SharedState,
    service_id: &str,
    base: &str,
    after: &str,
) -> Option<HashSet<String>> {
    let clone_url = deploy::resolve_clone_url_for_service(state, service_id)
        .await
        .ok()?;
    let tmp = state
        .config
        .data_dir
        .join("tmp")
        .join(format!("diff-{}", uuid::Uuid::new_v4()));
    let result = git_diff_in_tmp(&tmp, &clone_url, base, after).await;
    let _ = tokio::fs::remove_dir_all(&tmp).await;
    result
}

async fn git_diff_in_tmp(
    tmp: &Path,
    clone_url: &str,
    base: &str,
    after: &str,
) -> Option<HashSet<String>> {
    tokio::fs::create_dir_all(tmp).await.ok()?;

    if !git_in(tmp, &["init", "-q"]).await?.status.success() {
        return None;
    }
    if !git_in(tmp, &["remote", "add", "origin", clone_url])
        .await?
        .status
        .success()
    {
        return None;
    }

    // First try a tight fetch of just the two SHAs. Some servers refuse fetching
    // arbitrary SHAs (uploadpack.allowReachableSHA1InWant off) → retry deeper.
    let shallow = git_in(
        tmp,
        &["fetch", "--no-tags", "--depth", "1", "origin", base, after],
    )
    .await?;
    if !shallow.status.success() {
        let deep = git_in(
            tmp,
            &["fetch", "--no-tags", "--depth", "50", "origin", after],
        )
        .await?;
        if !deep.status.success() {
            return None;
        }
        let _ = git_in(
            tmp,
            &["fetch", "--no-tags", "--depth", "50", "origin", base],
        )
        .await;
    }

    let out = git_in(tmp, &["diff", "--name-only", base, after]).await?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Some(
        text.lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
    )
}

async fn git_in(dir: &Path, args: &[&str]) -> Option<std::process::Output> {
    tokio::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "HOME",
            std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string()),
        )
        .output()
        .await
        .ok()
}

/// Extract the changed-path set from a GitHub push payload.
///
/// Returns `None` (→ git-diff fallback) when the payload can't be trusted as
/// complete: no commits array and no head_commit, or `commits` hit GitHub's
/// 20-entry cap (we can't prove the rest didn't touch a watched path).
fn changed_paths_from_github(payload: &serde_json::Value) -> Option<HashSet<String>> {
    let head = &payload["head_commit"];
    match payload["commits"].as_array() {
        Some(commits) => {
            if commits.len() >= 20 {
                return None; // truncated — fall back to a real diff
            }
            let mut set = HashSet::new();
            for c in commits {
                collect_commit_files(c, &mut set);
            }
            if head.is_object() {
                collect_commit_files(head, &mut set);
            }
            Some(set)
        }
        None => {
            if head.is_object() {
                let mut set = HashSet::new();
                collect_commit_files(head, &mut set);
                Some(set)
            } else {
                None
            }
        }
    }
}

/// Extract the changed-path set from a GitLab push payload. Returns `None` when
/// `commits` is missing or truncated relative to `total_commits_count`.
fn changed_paths_from_gitlab(payload: &serde_json::Value) -> Option<HashSet<String>> {
    let commits = payload["commits"].as_array()?;
    if commits.len() >= 20 {
        return None;
    }
    if let Some(total) = payload["total_commits_count"].as_u64() {
        if total as usize > commits.len() {
            return None; // payload omitted some commits
        }
    }
    let mut set = HashSet::new();
    for c in commits {
        collect_commit_files(c, &mut set);
    }
    Some(set)
}

/// Union a single commit object's `added`/`modified`/`removed` arrays into `set`.
/// Both GitHub and GitLab use the same three field names with repo-relative
/// paths (no leading slash), so this works for either provider.
fn collect_commit_files(commit: &serde_json::Value, set: &mut HashSet<String>) {
    for key in ["added", "modified", "removed"] {
        if let Some(arr) = commit[key].as_array() {
            for p in arr {
                if let Some(s) = p.as_str() {
                    let s = s.trim();
                    if !s.is_empty() {
                        set.insert(s.to_string());
                    }
                }
            }
        }
    }
}

/// Decide whether a service should deploy given the push's change set.
///
/// Fail-safe by design: `Everything` always deploys; a service with no
/// effective globs (legacy single-service repo) always deploys; a glob that
/// fails to compile deploys (and warns) rather than silently skipping. We skip
/// ONLY when we positively know the change set AND it misses every watch glob.
fn service_wants(svc: &ServiceMatch, changed: &ChangedPaths) -> bool {
    match changed {
        ChangedPaths::Everything => true,
        ChangedPaths::Known(paths) => {
            let globs = effective_globs(svc);
            if globs.is_empty() {
                return true; // legacy: watch everything
            }
            match build_globset(&globs) {
                Ok(set) => paths.iter().any(|p| set.is_match(p)),
                Err(e) => {
                    tracing::warn!(
                        "service {} has an invalid watch glob ({e}); deploying to be safe",
                        svc.id
                    );
                    true
                }
            }
        }
    }
}

/// The watch globs that actually apply to a service: explicit `watch_paths`
/// lines if any, else derived from `root_path` (`{root}/**` + `{root}`), else
/// empty (= legacy match-all).
fn effective_globs(svc: &ServiceMatch) -> Vec<String> {
    if let Some(wp) = svc.watch_paths.as_deref() {
        let globs: Vec<String> = wp
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.to_string())
            .collect();
        if !globs.is_empty() {
            return globs;
        }
    }
    if let Some(rp) = svc.root_path.as_deref() {
        let rp = rp.trim().trim_matches('/');
        if !rp.is_empty() {
            return vec![format!("{rp}/**"), rp.to_string()];
        }
    }
    Vec::new()
}

/// Compile watch globs into a single GlobSet. `literal_separator(true)` gives
/// gitignore/CI semantics: `*` does not cross `/`, and `**` is required to
/// descend into subdirectories.
fn build_globset(globs: &[String]) -> Result<GlobSet, globset::Error> {
    let mut builder = GlobSetBuilder::new();
    for g in globs {
        let glob = GlobBuilder::new(g).literal_separator(true).build()?;
        builder.add(glob);
    }
    builder.build()
}

/// Verify GitHub webhook HMAC-SHA256 signature.
fn verify_github_signature(secret: &str, body: &[u8], signature: &str) -> AppResult<()> {
    let expected_prefix = "sha256=";
    let hex_sig = signature
        .strip_prefix(expected_prefix)
        .ok_or_else(|| AppError::Unauthorized)?;

    let sig_bytes = hex::decode(hex_sig).map_err(|_| AppError::Unauthorized)?;

    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).map_err(|_| AppError::Unauthorized)?;
    mac.update(body);

    mac.verify_slice(&sig_bytes)
        .map_err(|_| AppError::Unauthorized)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn svc(root: Option<&str>, watch: Option<&str>) -> ServiceMatch {
        ServiceMatch {
            id: "s1".into(),
            webhook_secret: None,
            source_secret: None,
            auto_deploy: true,
            root_path: root.map(|s| s.into()),
            watch_paths: watch.map(|s| s.into()),
            last_deployed_sha: None,
            git_branch: None,
        }
    }

    fn known(paths: &[&str]) -> ChangedPaths {
        ChangedPaths::Known(paths.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn gitlab_token_matches_only_exactly() {
        let secret = "0123456789abcdef0123456789abcdef";
        let check = |t| SignatureCheck::GitLab { token: t }.verify(secret);

        assert!(check(secret));
        // Same length, differs only in the final byte — the case a
        // short-circuiting `==` would answer faster than a full mismatch.
        assert!(!check("0123456789abcdef0123456789abcdeF"));
        // A prefix of the real secret must not pass.
        assert!(!check("0123456789abcdef"));
        assert!(!check("0123456789abcdef0123456789abcdef0"));
        assert!(!check(""));
    }

    #[test]
    fn github_signature_round_trips_and_rejects_tampering() {
        let secret = "shhh";
        let body = b"{\"ref\":\"refs/heads/main\"}";

        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        let sig = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));

        assert!(verify_github_signature(secret, body, &sig).is_ok());
        assert!(verify_github_signature("wrong", body, &sig).is_err());
        assert!(verify_github_signature(secret, b"tampered", &sig).is_err());
        // Missing algorithm prefix and non-hex both fail closed.
        assert!(verify_github_signature(secret, body, "deadbeef").is_err());
        assert!(verify_github_signature(secret, body, "sha256=zz").is_err());
    }

    #[test]
    fn github_payload_unions_commits_and_head() {
        let payload = json!({
            "commits": [
                {"added": ["a.txt"], "modified": [], "removed": []},
                {"added": [], "modified": ["services/api/main.rs"], "removed": []}
            ],
            "head_commit": {"added": [], "modified": ["README.md"], "removed": []}
        });
        let set = changed_paths_from_github(&payload).unwrap();
        assert!(set.contains("a.txt"));
        assert!(set.contains("services/api/main.rs"));
        assert!(set.contains("README.md"));
        assert_eq!(set.len(), 3);
    }

    #[test]
    fn github_payload_truncated_at_20_falls_back() {
        let commits: Vec<_> = (0..20)
            .map(|i| json!({"added": [format!("f{i}.txt")], "modified": [], "removed": []}))
            .collect();
        let payload = json!({ "commits": commits, "head_commit": {} });
        assert!(changed_paths_from_github(&payload).is_none());
    }

    #[test]
    fn github_payload_no_commits_no_head_falls_back() {
        let payload = json!({ "ref": "refs/heads/main" });
        assert!(changed_paths_from_github(&payload).is_none());
    }

    #[test]
    fn gitlab_payload_unions_commits() {
        let payload = json!({
            "total_commits_count": 2,
            "commits": [
                {"added": ["x"], "modified": [], "removed": []},
                {"added": [], "modified": [], "removed": ["y"]}
            ]
        });
        let set = changed_paths_from_gitlab(&payload).unwrap();
        assert!(set.contains("x"));
        assert!(set.contains("y"));
    }

    #[test]
    fn gitlab_payload_truncated_count_falls_back() {
        let payload = json!({
            "total_commits_count": 5,
            "commits": [ {"added": ["x"], "modified": [], "removed": []} ]
        });
        assert!(changed_paths_from_gitlab(&payload).is_none());
    }

    #[test]
    fn is_usable_base_rejects_zeros_and_empty() {
        assert!(!is_usable_base(""));
        assert!(!is_usable_base("0000000000000000000000000000000000000000"));
        assert!(is_usable_base("a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2"));
    }

    #[test]
    fn is_usable_base_rejects_option_like_values() {
        assert!(!is_usable_base("--upload-pack=touch /tmp/x"));
        assert!(!is_usable_base("-oabcdef1"));
        assert!(!is_usable_base("main"));
    }

    #[test]
    fn effective_globs_derives_from_root_path() {
        let globs = effective_globs(&svc(Some("services/bot"), None));
        assert_eq!(
            globs,
            vec!["services/bot/**".to_string(), "services/bot".to_string()]
        );
    }

    #[test]
    fn effective_globs_prefers_explicit_watch_paths() {
        let globs = effective_globs(&svc(
            Some("services/bot"),
            Some("libs/**\n# comment\nshared/x"),
        ));
        assert_eq!(globs, vec!["libs/**".to_string(), "shared/x".to_string()]);
    }

    #[test]
    fn effective_globs_empty_for_repo_root() {
        assert!(effective_globs(&svc(None, None)).is_empty());
        assert!(effective_globs(&svc(Some(""), Some("   "))).is_empty());
    }

    #[test]
    fn service_wants_everything_always_deploys() {
        assert!(service_wants(
            &svc(Some("services/web"), None),
            &ChangedPaths::Everything
        ));
    }

    #[test]
    fn service_wants_legacy_match_all() {
        // No root/watch → empty globs → deploys on any change.
        assert!(service_wants(&svc(None, None), &known(&["whatever.txt"])));
    }

    #[test]
    fn service_wants_root_path_scoping() {
        let bot = svc(Some("services/bot"), None);
        let web = svc(Some("services/web"), None);
        let changed = known(&["services/bot/src/main.rs"]);
        assert!(service_wants(&bot, &changed));
        assert!(!service_wants(&web, &changed));
    }

    #[test]
    fn service_wants_star_does_not_cross_slash() {
        // `services/bot/*` must NOT match a nested file (literal_separator).
        let s = svc(None, Some("services/bot/*"));
        assert!(!service_wants(&s, &known(&["services/bot/src/main.rs"])));
        assert!(service_wants(&s, &known(&["services/bot/Dockerfile"])));
    }

    #[test]
    fn pushed_ref_reads_branches_and_tags_and_ignores_deletions() {
        let sha = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
        let zeros = "0000000000000000000000000000000000000000";
        assert_eq!(
            pushed_ref(&json!({"ref": "refs/heads/main", "after": sha})),
            Some(GitRef::Branch("main".into()))
        );
        assert_eq!(
            pushed_ref(&json!({"ref": "refs/tags/v1.2.0", "after": sha, "deleted": false})),
            Some(GitRef::Tag("v1.2.0".into()))
        );
        for gone in [
            json!({"ref": "refs/tags/v1.2.0", "after": zeros}),
            json!({"ref": "refs/heads/main", "after": zeros, "deleted": true}),
            json!({"ref": "refs/notes/commits", "after": sha}),
            json!({"ref": "refs/tags/v1:refs/heads/x", "after": sha}),
        ] {
            assert_eq!(pushed_ref(&gone), None, "{gone}");
        }
    }

    #[test]
    fn a_push_reaches_only_services_following_that_ref() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::schema::run_migrations(&db).unwrap();
        for (id, strategy, branch, pattern) in [
            ("staging", "branch", Some("main"), None),
            ("nobranch", "branch", None, None),
            ("prod", "tag", Some("main"), Some("v*")),
            ("front", "tag", Some("main"), Some("frontend-v*")),
            ("any", "tag", Some("main"), Some("*")),
            ("unset", "tag", Some("main"), None),
        ] {
            db.execute(
                "INSERT INTO services (id, name, service_type, git_repo_url, deploy_strategy, git_branch, git_tag_pattern)
                 VALUES (?1, ?1, 'app', 'https://github.com/acme/app.git', ?2, ?3, ?4)",
                rusqlite::params![id, strategy, branch, pattern],
            )
            .unwrap();
        }
        let hits = |pushed: GitRef| {
            let mut ids: Vec<String> =
                find_services_by_repo(&db, "https://github.com/acme/app", &pushed)
                    .unwrap()
                    .into_iter()
                    .map(|s| s.id)
                    .collect();
            ids.sort();
            ids
        };
        assert_eq!(hits(GitRef::Branch("main".into())), ["nobranch", "staging"]);
        assert_eq!(hits(GitRef::Tag("v1.2.0".into())), ["any", "prod"]);
        assert_eq!(
            hits(GitRef::Tag("frontend-v1.2.0".into())),
            ["any", "front"]
        );
        // A tag named like the branch is still a tag.
        assert_eq!(hits(GitRef::Tag("main".into())), ["any"]);
    }

    #[test]
    fn one_source_secret_reaches_every_service_of_the_repository() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::schema::run_migrations(&db).unwrap();
        db.execute(
            "INSERT INTO git_sources (id, name, source_type, base_url, webhook_secret)
             VALUES ('src', 'src', 'github', 'https://github.com/acme', 'shared')",
            [],
        )
        .unwrap();
        for (id, source, secret) in [
            ("one", Some("src"), "own-one"),
            ("two", Some("src"), "own-two"),
            ("foreign", None, "own-foreign"),
        ] {
            db.execute(
                "INSERT INTO services (id, name, service_type, git_repo_url, git_branch, git_source_id, git_webhook_secret)
                 VALUES (?1, ?1, 'app', 'https://github.com/acme/app', 'main', ?2, ?3)",
                rusqlite::params![id, source, secret],
            )
            .unwrap();
        }
        let accepted = |token: &str| {
            let mut ids: Vec<String> = find_services_by_repo(
                &db,
                "https://github.com/acme/app",
                &GitRef::Branch("main".into()),
            )
            .unwrap()
            .into_iter()
            .filter(|s| s.accepts(&SignatureCheck::GitLab { token }))
            .map(|s| s.id)
            .collect();
            ids.sort();
            ids
        };
        assert_eq!(accepted("shared"), ["one", "two"]);
        assert_eq!(accepted("own-one"), ["one"]);
        assert!(accepted("").is_empty());
        assert!(accepted("wrong").is_empty());
    }

    #[test]
    fn service_wants_invalid_glob_is_failsafe() {
        // An unparseable glob deploys rather than silently skipping.
        let s = svc(None, Some("services/[unclosed"));
        assert!(service_wants(&s, &known(&["anything"])));
    }
}
