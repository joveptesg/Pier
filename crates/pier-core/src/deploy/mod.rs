pub mod build;
pub(crate) mod compose_scale;
pub mod deps;
pub mod git_ref;
pub mod rollback;
pub(crate) mod rolling;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;

use crate::docker;
use crate::state::AppState;

pub use git_ref::GitRef;

/// Information about the commit that triggered the deploy.
#[derive(Debug, Clone)]
pub struct CommitInfo {
    pub sha: String,
    pub message: String,
    /// The branch or tag the pipeline checks out.
    pub git_ref: GitRef,
}

/// Run the full deploy pipeline for a service, generating a fresh deployment id.
///
/// Most callers (webhook, manual, redeploy) use this. The authenticated CI
/// deploy API instead calls [`run_pipeline_with_id`] directly so it can return
/// the deployment id to the client synchronously, before the build begins.
pub async fn run_pipeline(
    state: Arc<AppState>,
    service_id: String,
    commit: CommitInfo,
    triggered_by: &str,
) {
    let deploy_id = uuid::Uuid::new_v4().to_string();
    run_pipeline_with_id(state, service_id, commit, triggered_by, deploy_id, false).await;
}

/// Run the full deploy pipeline for a service using a caller-supplied
/// `deploy_id`. The `deployments` row is created under this id, so a caller that
/// generated the id up front can hand it to the client for status polling.
///
/// 1. Create a `deployments` record (building)
/// 2. Clone the repo
/// 3. Build (Dockerfile or docker-compose)
/// 4. Swap image and redeploy containers
/// 5. Record result
///
/// `no_cache` ("Force deploy") rebuilds without the layer cache and re-pulls
/// base images for the Dockerfile and docker-compose strategies.
pub async fn run_pipeline_with_id(
    state: Arc<AppState>,
    service_id: String,
    commit: CommitInfo,
    triggered_by: &str,
    deploy_id: String,
    no_cache: bool,
) {
    let start = Instant::now();

    // Read service config from DB
    let svc = {
        let db = match state.db.lock() {
            Ok(db) => db,
            Err(e) => {
                tracing::error!("Pipeline DB lock failed: {e}");
                return;
            }
        };
        db.query_row(
            "SELECT name, git_repo_url, git_source_id, build_strategy, compose_content, image, start_cmd, build_env_vars, compose_path, root_path
             FROM services WHERE id = ?1",
            [&service_id],
            |row| {
                Ok(ServiceInfo {
                    name: row.get(0)?,
                    git_repo_url: row.get(1)?,
                    git_source_id: row.get(2)?,
                    build_strategy: row.get(3)?,
                    compose_content: row.get(4)?,
                    current_image: row.get(5)?,
                    start_cmd: row.get(6)?,
                    build_env_vars: row.get(7)?,
                    compose_path: row.get(8)?,
                    root_path: row.get(9)?,
                })
            },
        )
        .ok()
    };

    let svc = match svc {
        Some(s) => s,
        None => {
            tracing::error!("Pipeline: service {service_id} not found");
            return;
        }
    };

    let sha_short = if commit.sha.len() >= 12 {
        &commit.sha[..12]
    } else {
        &commit.sha
    };
    let image_tag = format!(
        "pier-{}:{}",
        svc.name.to_lowercase().replace(' ', "-"),
        sha_short
    );

    // Create deployment record
    {
        let db = match state.db.lock() {
            Ok(db) => db,
            Err(_) => return,
        };
        // Supersede any prior in-flight deployments for this service.
        // The old tokio task may still run to completion — `finish_deployment`
        // guards with `status='building'` so it won't overwrite this.
        let _ = db.execute(
            "UPDATE deployments
             SET status = 'cancelled', finished_at = datetime('now')
             WHERE service_id = ?1 AND status IN ('building', 'pending')",
            [&service_id],
        );
        let _ = db.execute(
            "INSERT INTO deployments (id, service_id, commit_sha, commit_message, branch, status, triggered_by, image_tag, ref_type)
             VALUES (?1, ?2, ?3, ?4, ?5, 'building', ?6, ?7, ?8)",
            rusqlite::params![
                deploy_id,
                service_id,
                commit.sha,
                commit.message,
                commit.git_ref.name(),
                triggered_by,
                image_tag,
                commit.git_ref.kind(),
            ],
        );
        let _ = db.execute(
            "UPDATE services SET status = 'deploying', updated_at = datetime('now') WHERE id = ?1",
            [&service_id],
        );
    }

    let stack_name = format!("pier-{}", svc.name.to_lowercase().replace(' ', "-"));
    let strategy = svc.build_strategy.as_deref().unwrap_or("dockerfile");

    // Write .env file from service env_json
    write_env_file(&state, &service_id, &stack_name).await;

    // Get clone URL (may need GitHub App token injection)
    let clone_url = match resolve_clone_url(&state, &svc).await {
        Ok(url) => url,
        Err(e) => {
            finish_deployment(
                &state,
                &deploy_id,
                &service_id,
                "failed",
                &format!("Clone URL resolve: {e}"),
                start,
            );
            return;
        }
    };

    // Helper: flush current log to DB so frontend can show progress
    let flush_log = |state: &AppState, deploy_id: &str, log: &str| {
        if let Ok(db) = state.db.lock() {
            let _ = db.execute(
                "UPDATE deployments SET build_log = ?1 WHERE id = ?2",
                rusqlite::params![log, deploy_id],
            );
        }
    };

    // Clone
    let repo_dir = state.config.data_dir.join("tmp").join(&deploy_id);
    let mut log = String::new();

    log.push_str("Cloning repository...\n");
    flush_log(&state, &deploy_id, &log);

    let ssh_key_path = deploy_key_path_for(&state, &stack_name);
    let ssh_key_ref = ssh_key_path.as_deref();
    match build::clone_repo(&clone_url, &commit.git_ref, &repo_dir, ssh_key_ref).await {
        Ok(output) => {
            log.push_str(&output);
            flush_log(&state, &deploy_id, &log);
        }
        Err(e) => {
            log.push_str(&format!("Clone failed: {e}\n"));
            finish_deployment(&state, &deploy_id, &service_id, "failed", &log, start);
            let _ = tokio::fs::remove_dir_all(&repo_dir).await;
            return;
        }
    }

    // What was actually checked out. Manual deploys carry a synthetic id, and
    // the webhook of an annotated tag names the tag object, not its commit.
    let built_sha = build::head_commit(&repo_dir).await;
    if let Some(sha) = &built_sha {
        log.push_str(&format!(
            "Checked out {} {} at {sha}\n",
            commit.git_ref.kind(),
            commit.git_ref.name()
        ));
        if let Ok(db) = state.db.lock() {
            let _ = db.execute(
                "UPDATE deployments SET commit_sha = ?1 WHERE id = ?2",
                rusqlite::params![sha, deploy_id],
            );
        }
    }

    // Per-service build context: monorepo services declare a `root_path`
    // subdirectory and everything (dockerfile/compose/railpack) builds from
    // there. Empty/None → repo root, byte-identical to single-service repos.
    let context_dir = match service_context_dir(&repo_dir, svc.root_path.as_deref()) {
        Ok(dir) => dir,
        Err(e) => {
            log.push_str(&format!("Invalid root_path: {e}\n"));
            finish_deployment(&state, &deploy_id, &service_id, "failed", &log, start);
            let _ = tokio::fs::remove_dir_all(&repo_dir).await;
            return;
        }
    };

    // Build
    log.push_str("Building...\n");
    flush_log(&state, &deploy_id, &log);

    // Resolve registry credentials for this service's project (empty map → no auth).
    let auth_map = {
        let db = state.db.lock().ok();
        db.as_ref()
            .and_then(|d| docker::auth::auth_map_for_service(d, &service_id).ok())
            .unwrap_or_default()
    };
    let build_auth = if auth_map.is_empty() {
        None
    } else {
        Some(auth_map.clone())
    };

    match strategy {
        "dockerfile" => {
            let previous = rolling::built_previous(&state, &service_id, &stack_name).await;
            match build::docker_build(
                &state.docker,
                &context_dir,
                "Dockerfile",
                &image_tag,
                build_auth.clone(),
                no_cache,
            )
            .await
            {
                Ok(output) => {
                    log.push_str(&output);
                    flush_log(&state, &deploy_id, &log);
                }
                Err(e) => {
                    log.push_str(&format!("Build failed: {e}\n"));
                    finish_deployment(&state, &deploy_id, &service_id, "failed", &log, start);
                    let _ = tokio::fs::remove_dir_all(&repo_dir).await;
                    return;
                }
            }

            if !still_current(&state, &deploy_id) {
                let _ = tokio::fs::remove_dir_all(&repo_dir).await;
                return;
            }

            // Update compose with new image tag and redeploy
            let yaml = build::generate_compose_for_image(
                &svc.name,
                &stack_name,
                &image_tag,
                &state,
                &service_id,
            );

            log.push_str("Deploying...\n");
            flush_log(&state, &deploy_id, &log);

            let rolled = rolling::roll_built(
                &state,
                &service_id,
                &stack_name,
                &yaml,
                previous,
                &mut |line| {
                    log.push_str(line);
                    flush_log(&state, &deploy_id, &log);
                },
            )
            .await;
            if let Err(e) = rolled {
                log.push_str(&format!("Deploy failed: {e}\n"));
                finish_deployment(&state, &deploy_id, &service_id, "failed", &log, start);
                let _ = tokio::fs::remove_dir_all(&repo_dir).await;
                return;
            }

            match docker::compose::deploy_stack(
                &stack_name,
                &yaml,
                &state.config,
                build_auth.clone(),
            )
            .await
            {
                Ok(output) => {
                    log.push_str(&format!("Deploy: {output}\n"));
                    flush_log(&state, &deploy_id, &log);
                }
                Err(e) => {
                    log.push_str(&format!("Deploy failed: {e}\n"));
                    finish_deployment(&state, &deploy_id, &service_id, "failed", &log, start);
                    let _ = tokio::fs::remove_dir_all(&repo_dir).await;
                    return;
                }
            }
        }
        "docker-compose" => {
            // Use repo's own compose file — run from repo dir (needed for build: context).
            // Honor the user-configured compose location; strip any leading `/`
            // so `join` doesn't treat it as an absolute path.
            let compose_rel = svc
                .compose_path
                .as_deref()
                .map(|p| p.trim_start_matches('/'))
                .filter(|p| !p.is_empty())
                .unwrap_or("docker-compose.yml");
            // compose_path resolves relative to the per-service context dir, so a
            // monorepo service with root_path="services/web" finds its compose at
            // services/web/docker-compose.yml.
            let compose_file =
                match crate::safe_path::join_inside(&repo_dir, &context_dir, compose_rel) {
                    Ok(path) => path,
                    Err(e) => {
                        log.push_str(&format!("Invalid compose path: {e}\n"));
                        finish_deployment(&state, &deploy_id, &service_id, "failed", &log, start);
                        let _ = tokio::fs::remove_dir_all(&repo_dir).await;
                        return;
                    }
                };
            if !compose_file.exists() {
                // Name the base the path resolved against and list what the repo
                // actually holds, so the operator fixes the path from the log
                // instead of guessing which of the two fields was wrong.
                let base = svc
                    .root_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(|p| format!("root directory '{p}'"))
                    .unwrap_or_else(|| "repo root".to_string());
                log.push_str(&format!(
                    "{compose_rel} not found in repo (resolved against {base})\n"
                ));
                let found = find_compose_candidates(&context_dir);
                if found.is_empty() {
                    log.push_str("No compose file found anywhere in the repo\n");
                } else {
                    log.push_str(&format!("Found in repo: {}\n", found.join(", ")));
                }
                finish_deployment(&state, &deploy_id, &service_id, "failed", &log, start);
                let _ = tokio::fs::remove_dir_all(&repo_dir).await;
                return;
            }

            if !still_current(&state, &deploy_id) {
                let _ = tokio::fs::remove_dir_all(&repo_dir).await;
                return;
            }

            // Write .env from service env_json into repo dir
            write_env_file(&state, &service_id, &stack_name).await;
            // Also copy .env to repo dir for docker-compose build context
            let stack_env = state
                .config
                .data_dir
                .join("stacks")
                .join(&stack_name)
                .join(".env");
            if stack_env.exists() {
                let _ = tokio::fs::copy(&stack_env, context_dir.join(".env")).await;
            }

            match tokio::fs::read_to_string(&compose_file).await {
                Ok(yaml) => {
                    let yaml = strip_compose_version(&yaml);
                    // Extract ports before stripping (for port_allocations DB update)
                    extract_and_save_ports(&state, &service_id, &yaml).await;
                    // Inject pier-net (and project network) so services can communicate across stacks
                    let yaml = inject_pier_networks(&state, &service_id, &yaml);
                    // Strip what the user wrote in `ports:` — we authoritatively
                    // re-emit it from `port_allocations` so the operator's
                    // public/private toggle state survives `git pull`/redeploy.
                    let yaml = strip_compose_ports(&yaml);
                    // Re-inject `ports:` from the DB. Each row becomes one
                    // host binding: `0.0.0.0:public_port:container_port` if
                    // toggled public, `127.0.0.1:host_port:container_port`
                    // otherwise (so the host can still reach it for ops).
                    // This means `docker compose up` brings up the container
                    // already in its desired published state — no post-deploy
                    // Bollard recreate needed.
                    let yaml = inject_ports_from_db(&state, &service_id, &yaml);
                    // Auto-wire `.env` (which Pier writes from the UI's env_json) into
                    // every service so UI-defined vars reach the container by default.
                    // `environment:` in the user's compose still wins for explicit overrides.
                    let yaml = inject_env_file_into_services(&yaml);
                    // Mesh-DNS: when WireGuard mesh is active, every container gets
                    // `extra_hosts:` entries mapping `{peer}.mesh` to that peer's
                    // private IP. No-op when mesh is disabled or no peers are
                    // `active`, so non-mesh deployments are byte-identical.
                    let mesh_hosts = mesh_hosts_for_inject(&state);
                    let yaml = inject_mesh_extra_hosts_into_services(&yaml, &mesh_hosts);
                    // Replicas of the scaled compose service, last: they copy the
                    // service as rewritten above.
                    let (yaml, scale) =
                        compose_scale::apply_saved_scale(&state, &service_id, &stack_name, &yaml);
                    if let Some((svc, n)) = &scale {
                        log.push_str(&format!("Scaling: {n} replicas of '{svc}'\n"));
                    }

                    // Move the per-service context dir to the persistent stack dir
                    // so the build context works from a stable location. For
                    // monorepo services this is the subdir (root_path); the rest
                    // of the clone is cleaned up at the end of the pipeline.
                    let stack_dir = state.config.data_dir.join("stacks").join(&stack_name);
                    let _ = tokio::fs::remove_dir_all(&stack_dir).await;
                    if let Err(e) = tokio::fs::rename(&context_dir, &stack_dir).await {
                        // rename may fail across filesystems, fall back to copy
                        log.push_str(&format!("Move repo to stack dir: {e}, trying copy\n"));
                        let _ = tokio::fs::create_dir_all(&stack_dir).await;
                        let _ = copy_dir_all(&context_dir, &stack_dir).await;
                    }

                    // Write cleaned compose YAML
                    let _ = tokio::fs::write(stack_dir.join("docker-compose.yml"), &yaml).await;

                    // Build and deploy from stack dir — stream output in real-time
                    log.push_str("Building & deploying with docker-compose...\n");
                    flush_log(&state, &deploy_id, &log);

                    // A service running as several replicas with traffic on them is
                    // replaced one replica at a time: build here, roll below.
                    let roll = match &scale {
                        Some((svc, n)) => {
                            rolling::compose_replicas(
                                &state,
                                &service_id,
                                &stack_name,
                                &yaml,
                                svc,
                                *n,
                            )
                            .await
                        }
                        None => None,
                    };
                    // Kept before anything is pulled or built: a failed rollout
                    // returns to it.
                    let previous = match &roll {
                        Some((replicas, _)) => rolling::keep_previous(replicas).await,
                        None => None,
                    };

                    // Pull the images of services without `build:` first, so the
                    // log shows one progress line per image instead of compose's
                    // per-layer lines. Never fails the deploy: compose pulls
                    // whatever this could not.
                    let quiet = docker::pull::prepull(
                        &state.config,
                        &stack_dir,
                        &["-p", &stack_name, "-f", "docker-compose.yml"],
                        &build_auth,
                        false,
                        &mut |line: String| {
                            log.push_str(&line);
                            log.push('\n');
                            flush_log(&state, &deploy_id, &log);
                        },
                    )
                    .await;

                    // Registry auth: scoped ~/.docker/config.json via DOCKER_CONFIG.
                    let auth_dir = if auth_map.is_empty() {
                        None
                    } else {
                        docker::auth::write_docker_config(&auth_map).ok().flatten()
                    };

                    // Merge stderr into stdout so we get all output in one stream
                    // `up --build` has no cache switch, so a force deploy runs an
                    // explicit uncached build first.
                    let no_cache_build = if no_cache {
                        format!(
                            "docker compose -p {stack_name} -f docker-compose.yml build --no-cache --pull 2>&1 && "
                        )
                    } else {
                        String::new()
                    };
                    // `-f` is not optional: the repo was just moved into this
                    // same directory, so a repo whose file is named
                    // `compose.yaml` outranks the cleaned one Pier wrote
                    // and every injection below is silently discarded.
                    // `--remove-orphans`: a container of this stack that the file no
                    // longer has (the service was built from a Dockerfile before, or
                    // was renamed in the repo) would keep its port and fail the
                    // deploy. With `-p` the orphans can only be this stack's.
                    let compose_cmd = if roll.is_some() {
                        let flags = if no_cache { " --no-cache --pull" } else { "" };
                        format!("docker compose -p {stack_name} -f docker-compose.yml build{flags} 2>&1")
                    } else {
                        format!(
                            "{no_cache_build}docker compose -p {} -f docker-compose.yml up -d --build --remove-orphans 2>&1",
                            stack_name
                        )
                    };
                    let mut shell_cmd = tokio::process::Command::new("sh");
                    shell_cmd
                        .args(["-c", &compose_cmd])
                        .current_dir(&stack_dir)
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::null());
                    if let Some(dir) = &auth_dir {
                        shell_cmd.env("DOCKER_CONFIG", dir.path());
                    }
                    let child = shell_cmd.spawn();

                    match child {
                        Ok(mut proc) => {
                            use tokio::io::{AsyncBufReadExt, BufReader};

                            if let Some(out) = proc.stdout.take() {
                                let mut reader = BufReader::new(out).lines();
                                let mut line_count = 0u32;
                                while let Ok(Some(line)) = reader.next_line().await {
                                    if quiet && docker::pull::is_layer_noise(&line) {
                                        continue;
                                    }
                                    log.push_str(&line);
                                    log.push('\n');
                                    line_count += 1;
                                    if line_count.is_multiple_of(3) {
                                        flush_log(&state, &deploy_id, &log);
                                    }
                                }
                            }
                            flush_log(&state, &deploy_id, &log);

                            match proc.wait().await {
                                Ok(status) if status.success() => {
                                    if let Some((replicas, port)) = &roll {
                                        let target = rolling::Target {
                                            state: &state,
                                            service_id: &service_id,
                                            stack_dir: &stack_dir,
                                            stack_name: &stack_name,
                                            port: *port,
                                        };
                                        let rolled = rolling::replace_one_by_one(
                                            &target,
                                            replicas,
                                            previous.as_ref(),
                                            None,
                                            &mut |line| {
                                                log.push_str(line);
                                                flush_log(&state, &deploy_id, &log);
                                            },
                                        )
                                        .await;
                                        let rest = match rolled {
                                            Ok(()) => {
                                                rolling::up_rest(&stack_dir, &stack_name).await
                                            }
                                            Err(e) => Err(e),
                                        };
                                        match rest {
                                            Ok(out) => log.push_str(&out),
                                            Err(e) => {
                                                log.push_str(&format!("Deploy failed: {e}\n"));
                                                finish_deployment(
                                                    &state,
                                                    &deploy_id,
                                                    &service_id,
                                                    "failed",
                                                    &log,
                                                    start,
                                                );
                                                return;
                                            }
                                        }
                                    }
                                    // Replicas a scale-down took out of the file.
                                    compose_scale::remove_stale_replicas(&stack_name, &yaml).await;
                                }
                                Ok(_) => {
                                    log.push_str("Deploy failed (non-zero exit)\n");
                                    finish_deployment(
                                        &state,
                                        &deploy_id,
                                        &service_id,
                                        "failed",
                                        &log,
                                        start,
                                    );
                                    return;
                                }
                                Err(e) => {
                                    log.push_str(&format!("Deploy wait error: {e}\n"));
                                    finish_deployment(
                                        &state,
                                        &deploy_id,
                                        &service_id,
                                        "failed",
                                        &log,
                                        start,
                                    );
                                    return;
                                }
                            }
                        }
                        Err(e) => {
                            log.push_str(&format!("Deploy failed: {e}\n"));
                            finish_deployment(
                                &state,
                                &deploy_id,
                                &service_id,
                                "failed",
                                &log,
                                start,
                            );
                            return;
                        }
                    }
                }
                Err(e) => {
                    log.push_str(&format!("Read compose file: {e}\n"));
                    finish_deployment(&state, &deploy_id, &service_id, "failed", &log, start);
                    let _ = tokio::fs::remove_dir_all(&repo_dir).await;
                    return;
                }
            }
        }
        "railpack" => {
            // Cap parallel builds — multi-GB compilations (Node/Python/Rust)
            // would OOM-kill the host if every PR-driven deploy ran at once.
            // Default permits=1 (serial); operators can raise via
            // PIER_RAILPACK_MAX_PARALLEL_BUILDS at process start.
            let _permit = match state.railpack_build_semaphore.clone().acquire_owned().await {
                Ok(p) => p,
                Err(e) => {
                    log.push_str(&format!("Build semaphore closed: {e}\n"));
                    finish_deployment(&state, &deploy_id, &service_id, "failed", &log, start);
                    let _ = tokio::fs::remove_dir_all(&repo_dir).await;
                    return;
                }
            };
            log.push_str("Acquired build slot, starting Railpack…\n");
            flush_log(&state, &deploy_id, &log);

            let env_vars = build::parse_kv_lines(svc.build_env_vars.as_deref());
            let start_cmd = svc.start_cmd.as_deref();

            // Stream railpack output into `log`, flushing every 3 lines so the
            // deployment page renders progress live — same cadence as the
            // docker-compose branch above.
            let mut line_count: u32 = 0;
            let previous = rolling::built_previous(&state, &service_id, &stack_name).await;
            let build_result = build::railpack_build(
                &context_dir,
                &image_tag,
                &env_vars,
                start_cmd,
                no_cache,
                |line| {
                    log.push_str(line);
                    log.push('\n');
                    line_count += 1;
                    if line_count.is_multiple_of(3) {
                        flush_log(&state, &deploy_id, &log);
                    }
                },
            )
            .await;
            flush_log(&state, &deploy_id, &log);

            if let Err(e) = build_result {
                log.push_str(&format!("Railpack build failed: {e}\n"));
                // Actionable hint for the most common failure on restricted /
                // egress-filtered networks: Railpack bootstraps its toolchain
                // manager (mise) from GitHub's release CDN before anything else,
                // so a blocked release-assets.githubusercontent.com surfaces as a
                // cryptic TLS/i-o timeout. Point the operator at the real cause.
                if log.contains("release-assets.githubusercontent.com")
                    || log.contains("Failed to ensure mise")
                {
                    log.push_str(
                        "\nHint: Railpack could not download its build toolchain (mise) from \
                         GitHub's release CDN (release-assets.githubusercontent.com). Ensure this \
                         server can reach that host, or provide a mirror — other build hosts \
                         (nodejs.org, npm registry) are unaffected.\n",
                    );
                }
                finish_deployment(&state, &deploy_id, &service_id, "failed", &log, start);
                let _ = tokio::fs::remove_dir_all(&repo_dir).await;
                return;
            }

            if !still_current(&state, &deploy_id) {
                let _ = tokio::fs::remove_dir_all(&repo_dir).await;
                return;
            }

            // Image is now available locally tagged as `image_tag`. Synthesize
            // a compose file and run it via the same path that dockerfile-built
            // services use, so the rest of the pipeline (port mapping, traefik
            // labels, network attach) is identical.
            let yaml = build::generate_compose_for_image(
                &svc.name,
                &stack_name,
                &image_tag,
                &state,
                &service_id,
            );

            log.push_str("Deploying built image…\n");
            flush_log(&state, &deploy_id, &log);

            let rolled = rolling::roll_built(
                &state,
                &service_id,
                &stack_name,
                &yaml,
                previous,
                &mut |line| {
                    log.push_str(line);
                    flush_log(&state, &deploy_id, &log);
                },
            )
            .await;
            if let Err(e) = rolled {
                log.push_str(&format!("Deploy failed: {e}\n"));
                finish_deployment(&state, &deploy_id, &service_id, "failed", &log, start);
                let _ = tokio::fs::remove_dir_all(&repo_dir).await;
                return;
            }

            match docker::compose::deploy_stack(&stack_name, &yaml, &state.config, None).await {
                Ok(output) => {
                    log.push_str(&format!("Deploy: {output}\n"));
                    flush_log(&state, &deploy_id, &log);
                }
                Err(e) => {
                    log.push_str(&format!("Deploy failed: {e}\n"));
                    finish_deployment(&state, &deploy_id, &service_id, "failed", &log, start);
                    let _ = tokio::fs::remove_dir_all(&repo_dir).await;
                    return;
                }
            }
        }
        other => {
            log.push_str(&format!("Unknown build strategy: {other}\n"));
            finish_deployment(&state, &deploy_id, &service_id, "failed", &log, start);
            let _ = tokio::fs::remove_dir_all(&repo_dir).await;
            return;
        }
    }

    // Detect actual container name(s) after deploy
    let actual_container_name = detect_container_name(&stack_name, &state.config).await;

    // Put the container on pier-net now rather than at the next start of Pier.
    // The Traefik configs regenerated further down point at it by container
    // name, and a name Traefik cannot resolve serves 502. Idempotent for the
    // strategies whose YAML already declares the networks.
    crate::proxy::reconcile_service_networks(&state, &service_id).await;

    // Read compose content from stack dir
    let stack_dir = state.config.data_dir.join("stacks").join(&stack_name);
    let compose_path = stack_dir.join("docker-compose.yml");
    let compose_content = std::fs::read_to_string(&compose_path).unwrap_or_default();

    // Save previous image tag, compose content, and container name
    {
        if let Ok(db) = state.db.lock() {
            let _ = db.execute(
                "UPDATE services SET previous_image_tag = image, image = ?1, compose_content = ?3, container_id = ?4, updated_at = datetime('now') WHERE id = ?2",
                rusqlite::params![image_tag, service_id, compose_content, actual_container_name],
            );
        }
    }

    // Update ports from compose (works for dockerfile strategy; docker-compose ports already extracted before strip)
    // A scaled service's `replica_N` rows already describe every binding of
    // the compose just deployed; re-reading it would add a stray `primary` row
    // per replica container.
    let scaled = state
        .db
        .lock()
        .ok()
        .and_then(|db| build::scaled_replica_slots(&db, &service_id))
        .is_some();
    if !scaled {
        update_ports_from_compose(&state, &service_id, &compose_content);
    }
    // Nothing in the file to go on? Fall back to what the image exposes, so a
    // compose that publishes nothing still gets a port like every other path.
    // The ports only exist once the stack is up, so publishing them costs one
    // more `up` — cheap, and only on the first deploy of a portless stack.
    if allocate_ports_from_image(&state, &service_id, None).await {
        if let Err(e) = crate::docker::deploy_service_stack(
            &state,
            &service_id,
            &stack_name,
            &compose_content,
            None,
        )
        .await
        {
            tracing::warn!("Publishing image-derived ports for {service_id}: {e}");
        } else {
            persist_container_name(&state, &service_id, &stack_name).await;
        }
    }

    // Persist env vars from .env file to env_json (for canvas dependency detection)
    persist_env_from_disk(&state, &service_id, &stack_name);

    // Regenerate Traefik domain configs from the domains table — multi-target
    // aware so per-compose-service domains route to the right container.
    if let Err(e) = crate::api::domains::regenerate_for_service(&state, &service_id) {
        tracing::warn!("Failed to regenerate Traefik config for {service_id}: {e}");
    }

    // Record the SHA we just deployed so the webhook can diff against it when a
    // future push payload can't supply changed files. Only real 40/64-hex git SHAs
    // — manual/api/redeploy use synthetic ids (`manual-…`, `api-…`, `dep-…`).
    if is_real_git_sha(&commit.sha) {
        if let Ok(db) = state.db.lock() {
            let _ = db.execute(
                "UPDATE services SET last_deployed_sha = ?1 WHERE id = ?2",
                rusqlite::params![built_sha.as_ref().unwrap_or(&commit.sha), service_id],
            );
        }
    }
    if let GitRef::Tag(tag) = &commit.git_ref {
        if let Ok(db) = state.db.lock() {
            let _ = db.execute(
                "UPDATE services SET last_deployed_tag = ?1 WHERE id = ?2",
                rusqlite::params![tag, service_id],
            );
        }
    }

    finish_deployment(&state, &deploy_id, &service_id, "success", &log, start);

    // Cleanup temp dir
    let _ = tokio::fs::remove_dir_all(&repo_dir).await;

    tracing::info!("Pipeline complete for {service_id}: deploy {deploy_id} succeeded");
}

/// False once a newer deploy superseded this one or the operator cancelled it.
///
/// Checked right before the running container is replaced: two tags pushed
/// close together build different code, so the older build finishing last must
/// not take the place of the newer one.
fn still_current(state: &AppState, deploy_id: &str) -> bool {
    let Ok(db) = state.db.lock() else {
        return true;
    };
    db.query_row(
        "SELECT status FROM deployments WHERE id = ?1",
        [deploy_id],
        |row| row.get::<_, String>(0),
    )
    .map(|status| status != "cancelled")
    .unwrap_or(true)
}

/// Resolve the per-service build context directory inside a fresh clone.
///
/// `root_path` is an optional repo-relative subdirectory (the monorepo case).
/// `None`/empty → the repo root itself. Rejects absolute paths and `..`
/// traversal so a typo'd or malicious value can't escape the cloned tree.
fn service_context_dir(repo_dir: &Path, root_path: Option<&str>) -> Result<PathBuf> {
    let rel = root_path.map(|p| p.trim().trim_matches('/')).unwrap_or("");
    if rel.is_empty() {
        return Ok(repo_dir.to_path_buf());
    }
    let rel_path = Path::new(rel);
    let escapes = rel_path.is_absolute()
        || rel_path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::Prefix(_)
            )
        });
    if escapes {
        anyhow::bail!("root_path must be a repo-relative subdirectory without '..' (got '{rel}')");
    }
    let dir = repo_dir.join(rel_path);
    crate::safe_path::ensure_resolves_inside(repo_dir, &dir)?;
    Ok(dir)
}

/// Compose files present under `dir`, as paths relative to it.
///
/// Only used to make a "not found" deploy failure actionable: the operator sees
/// the paths that *do* exist instead of re-guessing the field. Depth-limited and
/// capped — this walks a fresh clone of an arbitrary repo.
fn find_compose_candidates(dir: &Path) -> Vec<String> {
    const MAX_DEPTH: usize = 3;
    const MAX_HITS: usize = 10;
    const SKIP: [&str; 4] = [".git", "node_modules", "vendor", "target"];

    fn is_compose(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        (lower.ends_with(".yml") || lower.ends_with(".yaml")) && lower.contains("compose")
    }

    fn walk(base: &Path, current: &Path, depth: usize, out: &mut Vec<String>) {
        if depth > MAX_DEPTH || out.len() >= MAX_HITS {
            return;
        }
        let Ok(entries) = std::fs::read_dir(current) else {
            return;
        };
        let mut dirs = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            // `file_type` does not follow symlinks: a link in the repo is
            // neither walked into nor reported, so the walk stays in the clone.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                if !SKIP.contains(&name.as_str()) {
                    dirs.push(path);
                }
            } else if is_compose(&name) && out.len() < MAX_HITS {
                let rel = path.strip_prefix(base).unwrap_or(&path);
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
        // Files at this level are collected before descending, so the
        // shallowest hits — the likely intended ones — win the cap.
        dirs.sort();
        for d in dirs {
            walk(base, &d, depth + 1, out);
        }
    }

    let mut out = Vec::new();
    walk(dir, dir, 0, &mut out);
    out
}

/// True for a full hex git SHA — 40 chars (SHA-1 repo) or 64 chars (SHA-256
/// repo) — not a synthetic `manual-…`/`api-…`/`dep-…` id. Used to decide
/// whether a deployed commit is a real, fetchable git object worth recording
/// as `services.last_deployed_sha`.
pub(crate) fn is_real_git_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Resolve the authenticated clone URL for a service by id.
///
/// Thin wrapper over [`resolve_clone_url`] for callers (e.g. the webhook diff
/// path) that only hold a service id, not a loaded `ServiceInfo`.
pub(crate) async fn resolve_clone_url_for_service(
    state: &AppState,
    service_id: &str,
) -> Result<String> {
    let (git_repo_url, git_source_id): (Option<String>, Option<String>) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT git_repo_url, git_source_id FROM services WHERE id = ?1",
            [service_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
    };
    clone_url_of(state, git_repo_url, git_source_id).await
}

async fn clone_url_of(
    state: &AppState,
    git_repo_url: Option<String>,
    git_source_id: Option<String>,
) -> Result<String> {
    // `resolve_clone_url` only reads git_repo_url + git_source_id; the rest of
    // ServiceInfo is irrelevant here (and marked dead_code-allowed).
    let svc = ServiceInfo {
        name: String::new(),
        git_repo_url,
        git_source_id,
        build_strategy: None,
        compose_content: None,
        current_image: None,
        start_cmd: None,
        build_env_vars: None,
        compose_path: None,
        root_path: None,
    };
    resolve_clone_url(state, &svc).await
}

/// Branches of a repository read with the credentials of a git source.
pub async fn list_source_branches(
    state: &AppState,
    source_id: &str,
    repo_url: &str,
) -> Result<Vec<String>> {
    let clone_url = clone_url_of(state, Some(repo_url.into()), Some(source_id.into())).await?;
    // The clone URL may carry an access token; the message goes to the panel.
    build::ls_remote_branches(&clone_url)
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string().replace(&clone_url, repo_url)))
}

/// Tags of the service's repository, newest version first, read from the
/// remote without cloning it.
pub async fn list_remote_tags(state: &AppState, service_id: &str) -> Result<Vec<String>> {
    let (name, repo_url): (String, Option<String>) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT name, git_repo_url FROM services WHERE id = ?1",
            [service_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
    };
    let clone_url = resolve_clone_url_for_service(state, service_id).await?;
    let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));
    let ssh_key_path = deploy_key_path_for(state, &stack_name);
    // The clone URL may carry an access token; the message goes to the panel.
    build::ls_remote_tags(&clone_url, ssh_key_path.as_deref())
        .await
        .map_err(|e| {
            anyhow::anyhow!(e
                .to_string()
                .replace(&clone_url, repo_url.as_deref().unwrap_or_default()))
        })
}

/// Clone the service's git repo (the configured branch, or the deployed tag)
/// into a temp directory, read `docker-compose.yml` from the clone, remove the temp dir,
/// and return the file contents. Used by the "Reload compose from git" UI
/// action so users can see and re-sync the live file without rebuilding the
/// running container.
pub async fn fetch_compose_from_git(state: &AppState, service_id: &str) -> Result<String> {
    let svc = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT name, git_repo_url, git_source_id, build_strategy, compose_content, image, start_cmd, build_env_vars, compose_path, root_path
             FROM services WHERE id = ?1",
            [service_id],
            |row| {
                Ok(ServiceInfo {
                    name: row.get(0)?,
                    git_repo_url: row.get(1)?,
                    git_source_id: row.get(2)?,
                    build_strategy: row.get(3)?,
                    compose_content: row.get(4)?,
                    current_image: row.get(5)?,
                    start_cmd: row.get(6)?,
                    build_env_vars: row.get(7)?,
                    compose_path: row.get(8)?,
                    root_path: row.get(9)?,
                })
            },
        )?
    };

    if svc.git_repo_url.as_deref().unwrap_or("").is_empty() {
        return Err(anyhow::anyhow!("Service has no git_repo_url configured"));
    }

    let git_ref = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        git_ref::configured_ref(&db, service_id)?
    }
    .ok_or_else(|| anyhow::anyhow!(crate::i18n::te("errors.deployments.no_tag_deployed")))?;
    let clone_url = resolve_clone_url(state, &svc).await?;

    let tmp = state
        .config
        .data_dir
        .join("tmp")
        .join(format!("compose-fetch-{}", uuid::Uuid::new_v4()));
    let stack_name = format!("pier-{}", svc.name.to_lowercase().replace(' ', "-"));
    let ssh_key_path = deploy_key_path_for(state, &stack_name);
    build::clone_repo(&clone_url, &git_ref, &tmp, ssh_key_path.as_deref()).await?;

    let compose_rel = svc
        .compose_path
        .as_deref()
        .map(|p| p.trim_start_matches('/'))
        .filter(|p| !p.is_empty())
        .unwrap_or("docker-compose.yml");
    // Resolve exactly like the deploy does: compose_path is relative to the
    // service's root directory, so a monorepo service reads its own file.
    let compose_file = service_context_dir(&tmp, svc.root_path.as_deref())
        .and_then(|context_dir| crate::safe_path::join_inside(&tmp, &context_dir, compose_rel));
    let yaml = match compose_file {
        Ok(compose_file) => tokio::fs::read_to_string(&compose_file).await.map_err(|e| {
            anyhow::anyhow!(
                "{compose_rel} not found in repo ({} {}): {e}",
                git_ref.kind(),
                git_ref.name()
            )
        }),
        Err(e) => Err(e),
    };
    let _ = tokio::fs::remove_dir_all(&tmp).await;
    yaml
}

/// Re-read the live docker-compose.yml from git and re-sync the service's
/// `port_allocations` — without touching the running container. Returns the
/// compose YAML on success so the UI can refresh its preview in one round-trip.
///
/// Public TCP exposure is owned by the compose file itself (Docker port
/// bindings) since the Traefik TCP routing path was removed; no proxy sync
/// needed here — the next `docker compose up` will pick up the new ports.
pub async fn reload_compose_ports(state: &AppState, service_id: &str) -> Result<String> {
    let yaml = fetch_compose_from_git(state, service_id).await?;
    let yaml_stripped_version = strip_compose_version(&yaml);
    update_ports_from_compose(state, service_id, &yaml_stripped_version);
    Ok(yaml)
}

/// Resolve the clone URL, injecting auth tokens if needed.
async fn resolve_clone_url(state: &AppState, svc: &ServiceInfo) -> Result<String> {
    let repo_url = svc
        .git_repo_url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("No git_repo_url configured"))?;

    let source_id = match svc.git_source_id.as_deref() {
        Some(id) if !id.is_empty() => id,
        _ => return Ok(repo_url.to_string()),
    };

    // Check source type
    let source_type: String = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT source_type FROM git_sources WHERE id = ?1",
            [source_id],
            |row| row.get(0),
        )?
    };

    match source_type.as_str() {
        "github-app" => {
            let (app_id, installation_id, private_key) = {
                let db = state
                    .db
                    .lock()
                    .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
                db.query_row(
                    "SELECT app_id, installation_id, private_key FROM git_sources WHERE id = ?1",
                    [source_id],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<i64>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    },
                )?
            };

            let app_id = app_id.ok_or_else(|| anyhow::anyhow!("Missing app_id"))?;
            let inst_id =
                installation_id.ok_or_else(|| anyhow::anyhow!("Missing installation_id"))?;
            let pk = private_key.ok_or_else(|| anyhow::anyhow!("Missing private_key"))?;

            let token =
                crate::git::github_app::get_installation_token(&app_id, inst_id, &pk).await?;

            if repo_url.starts_with("https://") {
                Ok(repo_url.replacen("https://", &format!("https://x-access-token:{token}@"), 1))
            } else {
                Ok(repo_url.to_string())
            }
        }
        "github" | "gitlab" => {
            // Token-based auth
            let token: Option<String> = {
                let db = state
                    .db
                    .lock()
                    .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
                db.query_row(
                    "SELECT access_token FROM git_sources WHERE id = ?1",
                    [source_id],
                    |row| row.get(0),
                )?
            };

            if let Some(token) = token.filter(|t| !t.is_empty()) {
                if repo_url.starts_with("https://") {
                    Ok(repo_url.replacen("https://", &format!("https://oauth2:{token}@"), 1))
                } else {
                    Ok(repo_url.to_string())
                }
            } else {
                Ok(repo_url.to_string())
            }
        }
        _ => Ok(repo_url.to_string()),
    }
}

/// Where the deploy key of a stack lives: next to its directory, not in it.
///
/// A compose deploy replaces the stack directory with the repository, and the
/// directory is the build context: a key inside it was deleted by the first
/// deploy, so every later clone failed, and could have been copied into an
/// image by `COPY . .`.
pub(crate) fn deploy_key_file(data_dir: &Path, stack_name: &str) -> PathBuf {
    data_dir
        .join("stacks")
        .join(format!("{stack_name}.deploy_key"))
}

/// Return the deploy-key path on disk for a stack, if it exists.
///
/// Used by `clone_repo` to wire `GIT_SSH_COMMAND` for SSH clones of
/// Deploy-Key-flow resources. Returns `None` for HTTPS-only flows
/// (Public Repo, GitHub App), so the caller can pass it through
/// unconditionally without checking the resource type. A key still in the
/// stack directory, where earlier versions kept it, is moved out first.
fn deploy_key_path_for(state: &AppState, stack_name: &str) -> Option<std::path::PathBuf> {
    let key_path = deploy_key_file(&state.config.data_dir, stack_name);
    let legacy = state
        .config
        .data_dir
        .join("stacks")
        .join(stack_name)
        .join("deploy_key");
    if !key_path.exists() && legacy.exists() {
        let _ = std::fs::rename(&legacy, &key_path);
    }
    key_path.exists().then_some(key_path)
}

/// Update deployment record and service status on completion.
fn finish_deployment(
    state: &Arc<AppState>,
    deploy_id: &str,
    service_id: &str,
    status: &str,
    log: &str,
    start: Instant,
) {
    let duration = start.elapsed().as_secs() as i64;
    let service_status = if status == "success" {
        "running"
    } else {
        "failed"
    };

    if let Ok(db) = state.db.lock() {
        // Only finalise if still in progress — a later redeploy may have
        // marked this row 'cancelled'; don't resurrect it.
        let updated = db
            .execute(
                "UPDATE deployments SET status = ?1, build_log = ?2, duration_secs = ?3, finished_at = datetime('now')
                 WHERE id = ?4 AND status IN ('building', 'pending')",
                rusqlite::params![status, log, duration, deploy_id],
            )
            .unwrap_or(0);
        if updated == 0 {
            // Row was superseded (cancelled) — don't touch the service row either.
            return;
        }
        let _ = db.execute(
            "UPDATE services SET status = ?1, updated_at = datetime('now') WHERE id = ?2",
            rusqlite::params![service_status, service_id],
        );
        // Successful deploy means the container now reflects the current env_json.
        if status == "success" {
            let _ = db.execute(
                "UPDATE services SET env_dirty = 0 WHERE id = ?1",
                [service_id],
            );
        }
    }

    // Fire alert on deployment failure or success
    if status == "failed" || status == "success" {
        let s = state.clone();
        let sid = service_id.to_string();
        let did = deploy_id.to_string();
        let excerpt: String = log.lines().next().unwrap_or("").chars().take(200).collect();
        let service_name: String = state
            .db
            .lock()
            .ok()
            .and_then(|db| {
                db.query_row(
                    "SELECT name FROM services WHERE id = ?1",
                    [service_id],
                    |row| row.get::<_, String>(0),
                )
                .ok()
            })
            .unwrap_or_else(|| service_id.to_string());
        let status_owned = status.to_string();
        tokio::spawn(async move {
            let (metric, context) = if status_owned == "failed" {
                (
                    "deploy_status",
                    format!("Service: {service_name}\nDeploy {did} failed:\n{excerpt}"),
                )
            } else {
                (
                    "deploy_success",
                    format!("Service: {service_name}\nDeploy {did} succeeded"),
                )
            };
            crate::alerts::hooks::fire_event(&s, metric, Some(&sid), context).await;
        });
    }
}

/// The network Traefik and every shared service (databases, redis) sit on.
pub(crate) const PIER_NET: &str = "pier-net";

/// Name of the docker network the service's project maps to, `pier-net` when
/// it has none.
pub(crate) fn project_network_for(state: &AppState, service_id: &str) -> String {
    state
        .db
        .lock()
        .ok()
        .and_then(|db| {
            db.query_row(
                "SELECT n.name FROM networks n JOIN services s ON s.network_id = n.id WHERE s.id = ?1",
                [service_id],
                |row| row.get::<_, String>(0),
            )
            .ok()
        })
        .unwrap_or_else(|| PIER_NET.to_string())
}

/// Put every service of a repo's compose file on the networks Pier assigned it.
fn inject_pier_networks(state: &AppState, service_id: &str, yaml: &str) -> String {
    apply_pier_networks(yaml, &project_network_for(state, service_id))
}

/// Force every service in `yaml` onto `project_net` + `pier-net`.
///
/// The network picked at deploy time is authoritative, so every network the
/// file declares `external:` is dropped and replaced by the two Pier manages.
/// Without this a stack lands wherever its author wrote — or refuses to start
/// because the file names a network that does not exist on this host.
///
/// Networks the file *creates* are left alone: a compose-managed segment
/// between an app and its own database is internal to the stack and isolates
/// nothing Pier cares about, so flattening it would only remove a boundary the
/// author asked for.
///
/// Idempotent — what it adds is declared `external`, so the next pass strips
/// and re-adds exactly the same lines. It has to be: the injection runs before
/// every `docker compose up`, over YAML that may already carry it.
///
/// A service with `network_mode:` is left untouched; compose rejects a service
/// that has both that and `networks:`.
pub(crate) fn apply_pier_networks(yaml: &str, project_net: &str) -> String {
    let project_net = match project_net.trim() {
        "" => PIER_NET,
        name => name,
    };
    let mut wanted: Vec<String> = vec![project_net.to_string()];
    if project_net != PIER_NET {
        wanted.push(PIER_NET.to_string());
    }

    // Removed from every `networks:` list: what the file calls external, plus
    // the two we are about to write — so a file that already carries them, or
    // declares one of them itself, does not end up with duplicates.
    let mut drop_keys: Vec<String> = crate::docker::compose::parse_networks_block(yaml)
        .into_iter()
        .filter(|d| d.external)
        .map(|d| d.key)
        .collect();
    drop_keys.extend(wanted.iter().cloned());

    let lines: Vec<&str> = yaml.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 8);
    let mut saw_networks_block = false;
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if indent_width(line) == 0 && !trimmed.is_empty() && !trimmed.starts_with('#') {
            if trimmed == "services:" {
                out.push(line.to_string());
                i = rewrite_services(&lines, i + 1, &drop_keys, &wanted, &mut out);
                continue;
            }
            if trimmed == "networks:" {
                saw_networks_block = true;
                out.push(line.to_string());
                i = copy_managed_networks(&lines, i + 1, &drop_keys, &wanted, &mut out);
                push_wanted_networks(&wanted, &mut out);
                continue;
            }
        }
        out.push(line.to_string());
        i += 1;
    }

    if !saw_networks_block {
        out.push("networks:".to_string());
        push_wanted_networks(&wanted, &mut out);
    }

    let mut result = out.join("\n");
    if yaml.ends_with('\n') {
        result.push('\n');
    }
    result
}

fn indent_width(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Index of the first line at an indent below `min_indent`, blanks ignored.
fn block_end(lines: &[&str], start: usize, min_indent: usize) -> usize {
    for (j, line) in lines.iter().enumerate().skip(start) {
        if line.trim().is_empty() {
            continue;
        }
        if indent_width(line) < min_indent {
            return j;
        }
    }
    lines.len()
}

fn push_wanted_networks(wanted: &[String], out: &mut Vec<String>) {
    for net in wanted {
        out.push(format!("  {net}:"));
        out.push("    external: true".to_string());
    }
}

/// Key of an inline-map entry: `pier-net: {}` -> `pier-net`.
///
/// `None` for every other shape, including the plain `name:` form (callers
/// match that with `strip_suffix(':')`) and scalar values like `image: nginx`.
///
/// This exists because `pier-net: {}` ends in `}`, not `:`. A suffix match
/// alone leaves the entry in place, the canonical one is appended alongside
/// it, and compose then refuses the file with "mapping key already defined".
fn inline_map_key(trimmed: &str) -> Option<&str> {
    let (key, rest) = trimmed.split_once(':')?;
    rest.trim().starts_with('{').then(|| key.trim())
}

/// True when `trimmed` declares one of `wanted` in the inline-map form.
///
/// Deliberately narrower than `drop_keys`: that set also holds every network
/// the file declares `external: true`, and those are NOT normalised here. A
/// stack that writes `shared-net: {}` works today precisely because the
/// inline form slips past the drop, and widening this would unhook it.
fn is_inline_wanted(trimmed: &str, wanted: &[String]) -> bool {
    inline_map_key(trimmed).is_some_and(|name| wanted.iter().any(|w| w == name))
}

/// Copy the top-level `networks:` entries the file manages itself, skipping the
/// ones being replaced. Returns the index where the block ends.
fn copy_managed_networks(
    lines: &[&str],
    start: usize,
    drop_keys: &[String],
    wanted: &[String],
    out: &mut Vec<String>,
) -> usize {
    let end = block_end(lines, start, 1);
    let mut i = start;
    while i < end {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        let ind = indent_width(line);
        if ind <= 2 {
            let entry_end = block_end(&lines[..end], i + 1, ind + 1);
            let drop = match trimmed.strip_suffix(':') {
                Some(key) => drop_keys.iter().any(|k| k == key.trim()),
                None => is_inline_wanted(trimmed, wanted),
            };
            if !drop {
                out.extend(lines[i..entry_end].iter().map(|l| l.to_string()));
            }
            i = entry_end;
            continue;
        }
        out.push(line.to_string());
        i += 1;
    }
    end
}

/// Walk the `services:` block, rewriting each service. Returns its end index.
fn rewrite_services(
    lines: &[&str],
    start: usize,
    drop_keys: &[String],
    wanted: &[String],
    out: &mut Vec<String>,
) -> usize {
    let end = block_end(lines, start, 1);
    let mut i = start;
    while i < end {
        let line = lines[i];
        let trimmed = line.trim();
        let ind = indent_width(line);
        if !trimmed.is_empty() && ind <= 2 && trimmed.ends_with(':') {
            let svc_end = block_end(&lines[..end], i + 1, ind + 1);
            rewrite_one_service(&lines[i..svc_end], drop_keys, wanted, out);
            i = svc_end;
            continue;
        }
        out.push(line.to_string());
        i += 1;
    }
    end
}

/// `block[0]` is the service key line; the rest is its body.
fn rewrite_one_service(
    block: &[&str],
    drop_keys: &[String],
    wanted: &[String],
    out: &mut Vec<String>,
) {
    if block.iter().any(|l| l.trim().starts_with("network_mode:")) {
        out.extend(block.iter().map(|l| l.to_string()));
        return;
    }

    let prop_indent = indent_width(block[0]) + 2;
    let pad = " ".repeat(prop_indent);
    let entry_pad = " ".repeat(prop_indent + 2);

    let net_at = block
        .iter()
        .position(|l| l.trim() == "networks:" && indent_width(l) == prop_indent);

    let Some(net_at) = net_at else {
        // No networks: of its own — declare ours at the end of the body, before
        // any trailing blank lines so the file keeps its shape.
        let trailing = block
            .iter()
            .rev()
            .take_while(|l| l.trim().is_empty())
            .count();
        let body_end = block.len() - trailing;
        out.extend(block[..body_end].iter().map(|l| l.to_string()));
        out.push(format!("{pad}networks:"));
        for net in wanted {
            out.push(format!("{entry_pad}- {net}"));
        }
        out.extend(block[body_end..].iter().map(|l| l.to_string()));
        return;
    };

    out.extend(block[..=net_at].iter().map(|l| l.to_string()));

    let entries_end = block_end(block, net_at + 1, prop_indent + 1);
    let mut mapping_form = false;
    let mut j = net_at + 1;
    while j < entries_end {
        let line = block[j];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            j += 1;
            continue;
        }
        if let Some(name) = trimmed.strip_prefix("- ") {
            if !drop_keys.iter().any(|k| k == name.trim()) {
                out.push(line.to_string());
            }
            j += 1;
            continue;
        }
        // Mapping form: `netname:` with nested keys such as `aliases:`.
        mapping_form = true;
        let sub_end = block_end(&block[..entries_end], j + 1, indent_width(line) + 1);
        let drop = match trimmed.strip_suffix(':') {
            Some(name) => drop_keys.iter().any(|k| k == name.trim()),
            None => is_inline_wanted(trimmed, wanted),
        };
        if !drop {
            out.extend(block[j..sub_end].iter().map(|l| l.to_string()));
        }
        j = sub_end;
    }

    // Ours, in whichever form the service already used.
    for net in wanted {
        if mapping_form {
            out.push(format!("{entry_pad}{net}:"));
        } else {
            out.push(format!("{entry_pad}- {net}"));
        }
    }

    out.extend(block[entries_end..].iter().map(|l| l.to_string()));
}

/// TCP ports the service's containers declare through the image's `EXPOSE`,
/// each with the compose service of its container.
///
/// Read *after* the stack is up on purpose: `EXPOSE` lives in the image, which
/// may not be on the host until the first deploy pulls it, and once the
/// container exists the inspect is free and authoritative.
pub(crate) async fn discover_exposed_ports(
    state: &AppState,
    service_id: &str,
) -> Vec<(Option<String>, u16)> {
    use bollard::query_parameters::ListContainersOptions;

    let Ok(list) = state
        .docker
        .list_containers(Some(ListContainersOptions {
            all: true,
            ..Default::default()
        }))
        .await
    else {
        return Vec::new();
    };

    let mut ids: Vec<String> = list
        .iter()
        .filter(|c| {
            c.labels
                .as_ref()
                .and_then(|l| l.get("pier.service.id"))
                .is_some_and(|s| s == service_id)
        })
        .filter_map(|c| c.id.clone())
        .collect();

    // Same fallback as the port toggle: a compose the operator wrote may carry
    // no Pier label, but `persist_container_name` recorded what came up.
    if ids.is_empty() {
        let recorded: Option<String> = state.db.lock().ok().and_then(|db| {
            db.query_row(
                "SELECT container_id FROM services WHERE id = ?1",
                [service_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
        });
        if let Some(name) = recorded.filter(|n| !n.is_empty()) {
            // The recorded container is one of the stack; the others share its
            // compose project.
            let project_of = |c: &bollard::models::ContainerSummary| {
                c.labels
                    .as_ref()
                    .and_then(|l| l.get("com.docker.compose.project"))
                    .cloned()
            };
            let project = list
                .iter()
                .find(|c| {
                    c.names
                        .iter()
                        .flatten()
                        .any(|n| n.trim_start_matches('/') == name)
                })
                .and_then(project_of);
            if project.is_some() {
                ids.extend(
                    list.iter()
                        .filter(|c| project_of(c) == project)
                        .filter_map(|c| c.id.clone()),
                );
            } else {
                ids.push(name);
            }
        }
    }

    let mut ports: Vec<(Option<String>, u16)> = Vec::new();
    for id in ids {
        let Ok(info) = state.docker.inspect_container(&id, None).await else {
            continue;
        };
        let Some(config) = info.config else {
            continue;
        };
        let service = config
            .labels
            .as_ref()
            .and_then(|l| l.get("com.docker.compose.service"))
            .cloned();
        ports.extend(
            tcp_ports_from_exposed(&config.exposed_ports.unwrap_or_default())
                .into_iter()
                .map(|port| (service.clone(), port)),
        );
    }
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// The services in the compose file last deployed for `service_id`.
fn stored_compose_services(state: &AppState, service_id: &str) -> Vec<ComposeService> {
    let yaml: Option<String> = state.db.lock().ok().and_then(|db| {
        db.query_row(
            "SELECT compose_content FROM services WHERE id = ?1",
            [service_id],
            |row| row.get(0),
        )
        .ok()
        .flatten()
    });
    parse_compose_services(
        yaml.as_deref().unwrap_or_default(),
        &std::collections::HashMap::new(),
    )
}

/// TCP port numbers out of docker's `ExposedPorts` list.
///
/// Entries read `"8010/tcp"`; a bare `"8010"` also appears in the wild and
/// means tcp. UDP is skipped — nothing downstream (proxy, domains, the public
/// toggle) can do anything with it.
fn tcp_ports_from_exposed(entries: &[String]) -> Vec<u16> {
    let mut out: Vec<u16> = entries
        .iter()
        .filter_map(|e| {
            let (port, proto) = e.split_once('/').unwrap_or((e.as_str(), "tcp"));
            (proto == "tcp")
                .then(|| port.trim().parse::<u16>().ok())
                .flatten()
        })
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Give a stack that publishes nothing a host port anyway.
///
/// A compose file often declares no `ports:` — the image's `EXPOSE` is the only
/// statement of what the service listens on. Every other deploy path (catalog,
/// git, Dockerfile) hands out a port from the project's range, and without one
/// the service has no Ports card, no internal address in the UI, and nothing
/// for the public toggle or a domain to bind to.
///
/// `host_port_override` is the port the operator typed in the wizard; it only
/// applies when the image exposes exactly one port, since there is no way to
/// say which of several it was meant for.
///
/// No-op when the service already has allocations — an explicit `ports:` in the
/// file always wins — or when the image exposes nothing.
/// Returns `true` when it handed out ports — the caller has to run the stack
/// once more for compose to actually publish them.
pub(crate) async fn allocate_ports_from_image(
    state: &AppState,
    service_id: &str,
    host_port_override: Option<u16>,
) -> bool {
    let already_allocated = state
        .db
        .lock()
        .ok()
        .and_then(|db| {
            db.query_row(
                "SELECT COUNT(*) FROM port_allocations WHERE service_id = ?1",
                [service_id],
                |row| row.get::<_, i64>(0),
            )
            .ok()
        })
        .unwrap_or(0);
    if already_allocated > 0 {
        return false;
    }

    let mut exposed = discover_exposed_ports(state, service_id).await;
    if exposed.is_empty() {
        return false;
    }
    // Rows name their service only in a stack of several, as in
    // `update_ports_from_compose`: without the name the port is not published
    // and a domain cannot tell which container it belongs to.
    if stored_compose_services(state, service_id).len() < 2 {
        for (service, _) in &mut exposed {
            *service = None;
        }
        exposed.dedup();
    }

    // Same naming the compose-derived path uses, so the UI and the domain
    // wiring do not have to care where a row came from.
    let specs: Vec<(String, u16)> = exposed
        .iter()
        .enumerate()
        .map(|(i, (service, port))| {
            let nth = exposed[..i].iter().filter(|(s, _)| s == service).count();
            let name = if nth == 0 {
                "primary".to_string()
            } else {
                format!("port-{nth}")
            };
            (name, *port)
        })
        .collect();

    let allocated = {
        let Ok(db) = state.db.lock() else {
            return false;
        };
        let project_id: Option<String> = db
            .query_row(
                "SELECT project_id FROM services WHERE id = ?1",
                [service_id],
                |row| row.get(0),
            )
            .ok()
            .flatten();
        // A range the operator declared on the project is a constraint, not a
        // hint: a port handed out automatically has to land inside it. With no
        // declared range, keep the standard-port shortcut the rest of Pier uses
        // (`psql -h host -p 5432` ergonomics on first deploy).
        let declared: Option<(u16, u16)> = project_id
            .as_deref()
            .and_then(|pid| {
                db.query_row(
                    "SELECT port_range_start, port_range_end FROM projects WHERE id = ?1",
                    [pid],
                    |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?)),
                )
                .ok()
            })
            .and_then(|(s, e)| match (s, e) {
                (Some(s), Some(e)) => Some((s as u16, e as u16)),
                _ => None,
            });
        let (start, end, pool_only) = match declared {
            Some((s, e)) => (s, e, true),
            None => {
                let (s, e) =
                    crate::api::resources::resolve_port_range(state, &db, project_id.as_deref());
                (s, e, false)
            }
        };
        let overrides: Vec<Option<u16>> = if specs.len() == 1 && host_port_override.is_some() {
            vec![host_port_override]
        } else {
            Vec::new()
        };
        match crate::db::ports::allocate_ports(
            &db,
            service_id,
            &specs,
            start,
            end,
            &overrides,
            pool_only,
            Some(crate::db::ports::HostProbe { exempt: &[] }),
        ) {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("Port allocation from image for {service_id} failed: {e}");
                return false;
            }
        }
    };

    let Some(first) = allocated.first() else {
        return false;
    };
    if let Ok(db) = state.db.lock() {
        let _ = db.execute(
            "UPDATE services SET port = ?1, updated_at = datetime('now') WHERE id = ?2",
            rusqlite::params![first.host_port, service_id],
        );
        for (row, (service, _)) in allocated.iter().zip(&exposed) {
            let _ = db.execute(
                "UPDATE port_allocations SET compose_service = ?1 WHERE id = ?2",
                rusqlite::params![service, row.id],
            );
        }
    }
    tracing::info!(
        "Allocated {} port(s) from image EXPOSE for {service_id}: {}",
        allocated.len(),
        allocated
            .iter()
            .map(|a| format!("{}->{}", a.container_port, a.host_port))
            .collect::<Vec<_>>()
            .join(", ")
    );

    // A private binding is published by compose, not by the recreate path the
    // public toggle uses — so the caller re-runs the stack, and this deploy
    // ends with the port actually listening.
    true
}

/// Move the port rows and domains of a service that was renamed in the file to
/// its new name. The new name is a service Pier has no rows for yet that
/// declares the same container port.
///
/// A row keeps its public state that way. Left on the old name, it matched
/// nothing: the port was not published, a domain could not be bound to the new
/// name, and the replicas were recreated all at once.
///
/// A service that was removed is not a renamed one: its rows and domains stay
/// as they are, or the domain of a public site could end up on an admin panel.
/// When several services left or arrived with that port, the published host
/// port tells which is which; without it nothing moves.
fn retag_renamed_services(
    db: &rusqlite::Connection,
    service_id: &str,
    services: &[ComposeService],
) {
    struct Row {
        rowid: i64,
        name: String,
        host: u16,
        port: u16,
        service: Option<String>,
    }
    let read = || -> rusqlite::Result<Vec<Row>> {
        db.prepare(
            "SELECT rowid, port_name, host_port, container_port, compose_service
             FROM port_allocations WHERE service_id = ?1 ORDER BY rowid",
        )?
        .query_map([service_id], |r| {
            Ok(Row {
                rowid: r.get(0)?,
                name: r.get(1)?,
                host: r.get(2)?,
                port: r.get(3)?,
                service: r.get(4)?,
            })
        })?
        .collect()
    };
    let Ok(mut rows) = read() else {
        return;
    };
    let single = services.len() == 1;
    let in_file = |name: &str| services.iter().any(|s| s.name == name);
    let set_tag = |row: &Row, tag: Option<&str>| {
        db.execute(
            "UPDATE port_allocations SET compose_service = ?1 WHERE rowid = ?2",
            rusqlite::params![tag, row.rowid],
        )
    };

    let arrived: Vec<&ComposeService> = services
        .iter()
        .filter(|s| {
            !rows
                .iter()
                .any(|r| r.service.as_deref() == Some(s.name.as_str()))
        })
        .collect();

    // A stack of one service stores its rows without a name.
    if single {
        for i in 0..rows.len() {
            let own = rows[i].service.as_deref().is_some_and(in_file);
            let taken = rows
                .iter()
                .any(|r| r.service.is_none() && r.port == rows[i].port);
            if own && !taken && set_tag(&rows[i], None).is_ok() {
                rows[i].service = None;
            }
        }
    }

    for i in 0..rows.len() {
        let row = &rows[i];
        let Some(old) = row.service.clone().filter(|s| !in_file(s)) else {
            continue;
        };
        let owners: Vec<&ComposeService> = arrived
            .iter()
            .copied()
            .filter(|s| s.ports.iter().any(|(_, port)| *port == row.port))
            .collect();
        let rivals = rows
            .iter()
            .filter(|r| r.port == row.port && r.service.as_deref().is_some_and(|s| !in_file(s)))
            .count();
        let owner = match owners.as_slice() {
            [only] if rivals == 1 => *only,
            several => {
                let same = several
                    .iter()
                    .find(|s| s.ports.contains(&(row.host, row.port)));
                let Some(owner) = same else {
                    continue;
                };
                *owner
            }
        };
        let tag = (!single).then_some(owner.name.as_str());
        let taken = rows
            .iter()
            .any(|r| r.service.as_deref() == tag && (r.port == row.port || r.name == row.name));
        if taken {
            continue;
        }
        let moved = set_tag(row, tag).and_then(|_| {
            db.execute(
                "UPDATE domains SET compose_service = ?1
                 WHERE service_id = ?2 AND compose_service = ?3",
                rusqlite::params![owner.name, service_id, old],
            )
        });
        match moved {
            Ok(domains) => {
                tracing::info!(
                    service = %service_id,
                    port = row.port,
                    domains,
                    "Compose service '{old}' is now '{}': moved its port and domains",
                    owner.name
                );
                rows[i].service = tag.map(str::to_string);
            }
            Err(e) => tracing::warn!(
                service = %service_id,
                port = row.port,
                "Could not move the port of compose service '{old}': {e}"
            ),
        }
    }
}

/// Parse ports from compose YAML and update `port_allocations` in DB.
///
/// Handles formats: "5201:5201", "127.0.0.1:5201:5201", "3000:3000/tcp".
/// Public TCP exposure now lives in the compose file's `ports:` lines (direct
/// Docker port binding), so no Traefik sync is needed — `docker compose up`
/// already applied any new bindings before this is called.
async fn extract_and_save_ports(state: &AppState, service_id: &str, yaml: &str) {
    update_ports_from_compose(state, service_id, yaml);
}

/// One compose `services:` entry, distilled to the bits Pier cares about
/// for routing decisions (container DNS name + ports).
#[derive(Debug, Clone)]
pub struct ComposeService {
    /// YAML key under `services:`.
    pub name: String,
    /// Explicit `container_name:` value if set. Empty when not specified —
    /// callers that need the runtime name should fall back to `pier-{slug}`
    /// or query `docker compose ps`.
    #[allow(dead_code)] // consumed by Patch C2 (per-service domain wiring)
    pub container_name: String,
    /// Resolved (host, container) port pairs after `${VAR}` substitution.
    pub ports: Vec<(u16, u16)>,
    /// Protocol per container port as declared by the `/tcp` / `/udp`
    /// suffixes: `udp` when every line for it is `/udp`, `both` when it is
    /// published on TCP and UDP, absent (= `tcp`) otherwise.
    pub protocols: std::collections::HashMap<u16, &'static str>,
}

impl ComposeService {
    /// `port_allocations.protocol` value for a container port (`tcp` by default).
    pub fn protocol_of(&self, container_port: u16) -> &'static str {
        self.protocols
            .get(&container_port)
            .copied()
            .unwrap_or("tcp")
    }
}

/// Lightweight parser for the `services:` block of a docker-compose file.
/// Only what Pier needs: per-service `container_name` and `ports`. We avoid
/// pulling in a full YAML crate because (a) the format we care about is a
/// stable subset and (b) the existing line-by-line parser already worked for
/// `ports:` — this just generalises it to track the enclosing service.
///
/// Indentation rules (matching how docker-compose files are conventionally
/// written; both 2-space and 4-space styles are supported):
///   services:                ← top-level (column 0)
///     <name>:                ← service name (one indent)
///       container_name: ...  ← service property (two indents)
///       ports:               ← service property
///         - "host:container" ← list item (three indents)
pub fn parse_compose_services(
    yaml: &str,
    env: &std::collections::HashMap<String, String>,
) -> Vec<ComposeService> {
    let mut services: Vec<ComposeService> = Vec::new();
    let mut in_services = false;
    let mut service_indent: Option<usize> = None; // indent of `<name>:` rows
    let mut prop_indent: Option<usize> = None; // indent of `container_name:` / `ports:` rows
    let mut in_ports = false;
    let mut ports_item_indent: Option<usize> = None;

    // (declared on TCP, declared on UDP) per container port of the current service.
    type ProtoSeen = std::collections::HashMap<u16, (bool, bool)>;
    let push_current = |services: &mut Vec<ComposeService>,
                        name: &mut Option<String>,
                        container: &mut String,
                        ports: &mut Vec<(u16, u16)>,
                        seen: &mut ProtoSeen| {
        let protocols = std::mem::take(seen)
            .into_iter()
            .filter_map(|(cp, (tcp, udp))| match (tcp, udp) {
                (true, true) => Some((cp, "both")),
                (false, true) => Some((cp, "udp")),
                _ => None,
            })
            .collect();
        if let Some(n) = name.take() {
            services.push(ComposeService {
                name: n,
                container_name: std::mem::take(container),
                ports: std::mem::take(ports),
                protocols,
            });
        }
    };

    let mut current_name: Option<String> = None;
    let mut current_container = String::new();
    let mut current_ports: Vec<(u16, u16)> = Vec::new();
    let mut current_protos: ProtoSeen = ProtoSeen::new();

    for raw_line in yaml.lines() {
        // Strip trailing comment (after a `#` preceded by whitespace).
        let line: &str = match raw_line.find(" #") {
            Some(idx) => &raw_line[..idx],
            None => raw_line,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();

        // Top-level key: leaves any previous services: scope.
        if indent == 0 {
            push_current(
                &mut services,
                &mut current_name,
                &mut current_container,
                &mut current_ports,
                &mut current_protos,
            );
            in_services = trimmed == "services:";
            service_indent = None;
            prop_indent = None;
            in_ports = false;
            ports_item_indent = None;
            continue;
        }

        if !in_services {
            continue;
        }

        // First indented line under `services:` establishes the service-level indent.
        if service_indent.is_none() {
            service_indent = Some(indent);
        }
        let svc_ind = service_indent.unwrap();

        if indent == svc_ind && trimmed.ends_with(':') {
            // New service definition.
            push_current(
                &mut services,
                &mut current_name,
                &mut current_container,
                &mut current_ports,
                &mut current_protos,
            );
            current_name = Some(trimmed.trim_end_matches(':').to_string());
            current_container.clear();
            current_ports.clear();
            current_protos.clear();
            prop_indent = None;
            in_ports = false;
            ports_item_indent = None;
            continue;
        }

        if current_name.is_none() {
            continue;
        }

        // First indented line *inside* a service block establishes the prop indent.
        if prop_indent.is_none() && indent > svc_ind {
            prop_indent = Some(indent);
        }
        let pi = prop_indent.unwrap_or(svc_ind + 2);

        if indent == pi {
            // Service property.
            in_ports = false;
            if let Some(rest) = trimmed.strip_prefix("container_name:") {
                let val = rest.trim().trim_matches('"').trim_matches('\'');
                current_container = val.to_string();
            } else if trimmed == "ports:" {
                in_ports = true;
                ports_item_indent = None;
            }
            continue;
        }

        if in_ports && indent > pi && trimmed.starts_with("- ") {
            if ports_item_indent.is_none() {
                ports_item_indent = Some(indent);
            }
            if Some(indent) == ports_item_indent {
                let port_str = trimmed
                    .strip_prefix("- ")
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'');
                let substituted = substitute_compose_vars(port_str, env);
                let mut split = substituted.split('/');
                let port_str = split.next().unwrap_or(&substituted);
                let is_udp = split
                    .next()
                    .is_some_and(|p| p.trim().eq_ignore_ascii_case("udp"));
                let parts: Vec<&str> = port_str.split(':').collect();
                let parsed = match parts.len() {
                    2 => parts[0]
                        .parse::<u16>()
                        .ok()
                        .zip(parts[1].parse::<u16>().ok()),
                    3 => parts[1]
                        .parse::<u16>()
                        .ok()
                        .zip(parts[2].parse::<u16>().ok()),
                    1 => parts[0].parse::<u16>().ok().map(|p| (p, p)),
                    _ => None,
                };
                if let Some(p) = parsed {
                    current_ports.push(p);
                    let seen = current_protos.entry(p.1).or_insert((false, false));
                    if is_udp {
                        seen.1 = true;
                    } else {
                        seen.0 = true;
                    }
                }
            }
            continue;
        }
    }

    push_current(
        &mut services,
        &mut current_name,
        &mut current_container,
        &mut current_ports,
        &mut current_protos,
    );
    services
}

/// Re-tag orphaned port rows for `service_id` using `yaml` as written.
///
/// Must run BEFORE `strip_compose_ports`: the resolution needs the `ports:`
/// blocks that strip removes. Deploy paths that reach
/// `update_ports_from_compose` only after the stack is already up (the
/// resources redeploy path does) would otherwise inject from a still-orphaned
/// row, publish nothing, and let `port_sync` reconcile the row to
/// `is_public = 0` — the very outage this is meant to prevent.
///
/// Also moves the rows of a service that was renamed in the file.
pub(crate) fn backfill_orphan_ports(state: &AppState, service_id: &str, yaml: &str) {
    let env_map = load_env_map(state, service_id);
    let services = parse_compose_services(yaml, &env_map);
    if services.is_empty() {
        return;
    }
    if let Ok(db) = state.db.lock() {
        backfill_orphan_port_rows(&db, service_id, &services);
        retag_renamed_services(&db, service_id, &services);
    }
}

/// Attach `compose_service IS NULL` port rows to the compose service that
/// declares their container port.
///
/// Two ordinary situations leave rows untagged on a multi-service stack:
/// migration 32 added the column with no backfill, and a single-service stack
/// stores NULL by design — so adding a sidecar later flips the stack to
/// multi-service while the existing row still matches nothing. Either way
/// `inject_ports_into_yaml` skips the row (its `None` arm only matches
/// single-service stacks) and the published binding disappears.
///
/// Only re-tags when exactly one service without a row for that port declares
/// it, or when the published host port tells several apart. Guessing wrong
/// would publish a host port on the wrong container, which is worse than
/// leaving the row orphaned and saying so in the log.
fn backfill_orphan_port_rows(
    db: &rusqlite::Connection,
    service_id: &str,
    services: &[ComposeService],
) {
    let orphans: Vec<(i64, u16, u16)> = {
        let Ok(mut stmt) = db.prepare(
            "SELECT rowid, host_port, container_port FROM port_allocations              WHERE service_id = ?1 AND compose_service IS NULL",
        ) else {
            return;
        };
        let Ok(rows) = stmt.query_map([service_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)? as u16,
                row.get::<_, i64>(2)? as u16,
            ))
        }) else {
            return;
        };
        rows.filter_map(|r| r.ok()).collect()
    };

    for (rowid, host_port, container_port) in orphans {
        let has_row = |name: &str| {
            db.query_row(
                "SELECT 1 FROM port_allocations
                 WHERE service_id = ?1 AND compose_service = ?2 AND container_port = ?3",
                rusqlite::params![service_id, name, container_port],
                |_| Ok(()),
            )
            .is_ok()
        };
        let mut owners: Vec<&str> = services
            .iter()
            .filter(|svc| svc.ports.iter().any(|(_, cp)| *cp == container_port))
            .map(|svc| svc.name.as_str())
            .filter(|name| !has_row(name))
            .collect();
        if owners.len() > 1 {
            if let Some(owner) = services
                .iter()
                .filter(|svc| svc.ports.contains(&(host_port, container_port)))
                .map(|svc| svc.name.as_str())
                .find(|name| owners.contains(name))
            {
                owners = vec![owner];
            }
        }

        match owners.as_slice() {
            [owner] => {
                if let Err(e) = db.execute(
                    "UPDATE port_allocations SET compose_service = ?1 WHERE rowid = ?2",
                    rusqlite::params![owner, rowid],
                ) {
                    tracing::warn!(
                        service = %service_id,
                        port = container_port,
                        "Could not re-tag orphaned port allocation: {e}"
                    );
                } else {
                    tracing::info!(
                        service = %service_id,
                        port = container_port,
                        compose_service = %owner,
                        "Re-tagged orphaned port allocation to its compose service"
                    );
                }
            }
            [] => tracing::warn!(
                service = %service_id,
                port = container_port,
                "Orphaned port allocation: no compose service without a port of its own declares                  this container port, so it cannot be published. Re-save the port from the UI to recreate it."
            ),
            many => tracing::warn!(
                service = %service_id,
                port = container_port,
                candidates = ?many,
                "Orphaned port allocation: several compose services declare this container                  port, so it is left untagged rather than published on the wrong one."
            ),
        }
    }
}

pub(crate) fn update_ports_from_compose(state: &AppState, service_id: &str, yaml: &str) {
    // Resolve `${VAR}` / `${VAR:-default}` like docker-compose does, using
    // the service's env_json as the source for VAR values. Without this,
    // entries like `${PORT:-6031}:6031` would never parse and the service
    // would keep stale port_allocations.
    let env_map = load_env_map(state, service_id);

    let services = parse_compose_services(yaml, &env_map);

    // Flatten while remembering which compose-service each port belongs to.
    // Single-service composes preserve legacy port_name (`primary`, `port-1`)
    // for backward-compat; multi-service composes use NULL/None compose_service
    // tagging so the per-service domain wiring (Patch C) can resolve upstreams.
    let multi_service = services.len() > 1;
    let mut flat: Vec<(Option<String>, String, u16, u16)> = Vec::new();
    // Parallel to `flat`: the protocol the compose declares for that port.
    let mut flat_protocols: Vec<&'static str> = Vec::new();
    for svc in &services {
        // One row per container port. A compose with both `10000:5432` and
        // `5432:5432` used to produce `primary` and `port-1` for the same
        // 5432; turning the port public then bound 0.0.0.0:5432 twice and
        // Docker refused with "address already in use".
        let mut seen_container_ports: std::collections::HashSet<u16> =
            std::collections::HashSet::new();
        let unique_ports: Vec<&(u16, u16)> = svc
            .ports
            .iter()
            .filter(|(host_port, container_port)| {
                let first = seen_container_ports.insert(*container_port);
                if !first {
                    tracing::warn!(
                        service = %service_id,
                        compose_service = %svc.name,
                        "Ignoring duplicate compose mapping {host_port}:{container_port}; \
                         container port {container_port} is already mapped"
                    );
                }
                first
            })
            .collect();
        for (i, (host_port, container_port)) in unique_ports.into_iter().enumerate() {
            let port_name = if i == 0 {
                "primary".to_string()
            } else {
                format!("port-{i}")
            };
            let compose_svc = if multi_service {
                Some(svc.name.clone())
            } else {
                None
            };
            flat.push((compose_svc, port_name, *host_port, *container_port));
            flat_protocols.push(svc.protocol_of(*container_port));
        }
    }

    if flat.is_empty() {
        return;
    }

    if let Ok(db) = state.db.lock() {
        // Re-tag orphaned rows BEFORE the upsert, not after: the upsert keys on
        // `(service_id, port_name, compose_service)`, so an untagged row does
        // not match the tagged tuple we are about to write. It would insert a
        // second row for the same container port carrying default private
        // state, and inject would then emit that one — unpublishing a port the
        // operator had made public. Re-tagging first makes the upsert land on
        // the existing row and keep its is_public/public_port.
        if multi_service {
            backfill_orphan_port_rows(&db, service_id, &services);
        }
        retag_renamed_services(&db, service_id, &services);

        upsert_port_rows(&db, service_id, &flat, &flat_protocols);

        // Update services.port with the first host port (legacy single-port
        // field; UI prefers port_allocations now, but other code paths still
        // read this). Prefer a port reachable over TCP: a UDP-only port is
        // never an HTTP/connection-URL target.
        let first_tcp = flat
            .iter()
            .zip(flat_protocols.iter())
            .find(|(_, proto)| **proto != "udp")
            .map(|(f, _)| f)
            .or(flat.first());
        if let Some((_, _, host_port, _)) = first_tcp {
            let _ = db.execute(
                "UPDATE services SET port = ?1 WHERE id = ?2",
                rusqlite::params![*host_port as i64, service_id],
            );
        }

        // Debug-printed tuples (`[(None, 4724, 4724)]`) made the reader guess
        // which number was which. Name the port and show the mapping instead.
        let summary: String = flat
            .iter()
            .zip(flat_protocols.iter())
            .map(|((svc, port_name, host_port, container_port), proto)| {
                let prefix = svc.as_deref().map(|s| format!("{s}/")).unwrap_or_default();
                format!("{prefix}{port_name} {host_port}->{container_port}/{proto}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        tracing::info!("Updated ports from compose for {service_id}: {summary}");
    }
}

/// Idempotent UPSERT of `port_allocations` for a parsed compose declaration.
///
/// Lookup key is `(service_id, port_name, compose_service)` so multi-service
/// composes never collide on the shared `"primary"` port_name (every compose
/// service's first port gets `port_name = "primary"`, and the bug we fixed
/// was that an earlier lookup keyed only on `(service_id, port_name)`
/// overwrote one service's row with the next service's data).
///
/// NULL `compose_service` is treated as a distinct, matchable value via
/// `COALESCE(..., '')` so single-service legacy composes (which store NULL)
/// still match their own row on redeploy. Empty string can never be a real
/// compose-service name (YAML keys can't be empty), so no collision risk.
///
/// We never DELETE rows here. Compose declarations describe what *exists*;
/// the operator's UI toggle decides what is *public*. Existing rows keep
/// their `is_public`/`public_port` across redeploys — that's what survives
/// pipelines like:
///   extract_and_save_ports(original) → strip+inject →
///   update_ports_from_compose(stack_file)
/// where the stack-file pass sees a subset of the original ports (private
/// ones aren't injected back). Earlier code used DELETE+INSERT and silently
/// dropped any port absent from the yaml passed in — that's why port-1=1883
/// vanished from myhome-back on every redeploy.
///
/// `protocols[i]` is the protocol the compose declares for `flat[i]`
/// (`tcp` when missing). New rows take it as-is. An existing row only changes
/// protocol when the compose explicitly asks for UDP (`udp`/`both`): a line
/// without a suffix never overwrites a protocol the operator set in the UI,
/// so composes without `/udp` leave every existing row untouched.
fn upsert_port_rows(
    db: &rusqlite::Connection,
    service_id: &str,
    flat: &[(Option<String>, String, u16, u16)],
    protocols: &[&str],
) {
    for (i, (compose_svc, port_name, host_port, container_port)) in flat.iter().enumerate() {
        let protocol = protocols.get(i).copied().unwrap_or("tcp");
        let existing: Option<String> = db
            .query_row(
                "SELECT id FROM port_allocations \
                 WHERE service_id = ?1 \
                   AND port_name = ?2 \
                   AND COALESCE(compose_service, '') = COALESCE(?3, '')",
                rusqlite::params![service_id, port_name, compose_svc],
                |row| row.get::<_, String>(0),
            )
            .ok();

        match existing {
            Some(row_id) => {
                if let Err(e) = db.execute(
                    "UPDATE port_allocations \
                     SET host_port = ?1, container_port = ?2, compose_service = ?3, \
                         protocol = CASE WHEN ?5 = 'tcp' THEN protocol ELSE ?5 END \
                     WHERE id = ?4",
                    rusqlite::params![
                        *host_port as i64,
                        *container_port as i64,
                        compose_svc,
                        row_id,
                        protocol,
                    ],
                ) {
                    tracing::error!(
                        "port_allocations UPDATE for {service_id}/{port_name} \
                         (host={host_port} container={container_port}) failed: {e}"
                    );
                }
            }
            None => {
                let id = uuid::Uuid::new_v4().to_string();
                match db.execute(
                    "INSERT INTO port_allocations (id, service_id, port_name, host_port, container_port, protocol, is_public, public_port, compose_service) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?7, 0, NULL, ?6)",
                    rusqlite::params![
                        id,
                        service_id,
                        port_name,
                        *host_port as i64,
                        *container_port as i64,
                        compose_svc,
                        protocol,
                    ],
                ) {
                    Ok(_) => {}
                    Err(e) => {
                        // `host_port` is globally UNIQUE. Surface who really
                        // holds it so the operator can fix the source — no
                        // auto-fallback to a random slot.
                        let holder: Option<String> = db
                            .query_row(
                                "SELECT service_id FROM port_allocations WHERE host_port = ?1 LIMIT 1",
                                rusqlite::params![*host_port as i64],
                                |row| row.get(0),
                            )
                            .ok();
                        match holder {
                            Some(other) if other != service_id => tracing::error!(
                                "port_allocations INSERT for {service_id}/{port_name} \
                                 (host={host_port} container={container_port}) failed: {e}; \
                                 host_port {host_port} is held by service {other}. \
                                 Delete that service or change its port to free the slot."
                            ),
                            _ => tracing::error!(
                                "port_allocations INSERT for {service_id}/{port_name} \
                                 (host={host_port} container={container_port}) failed: {e}"
                            ),
                        }
                    }
                }
            }
        }
    }
}

/// Detect the actual container name after docker compose deploy.
/// Uses `docker compose -p {project} ps --format {{.Name}}` to find running containers.
pub(crate) async fn detect_container_name(
    stack_name: &str,
    config: &crate::config::PierConfig,
) -> String {
    let stack_dir = config.data_dir.join("stacks").join(stack_name);
    let output = tokio::process::Command::new("docker")
        .args(["compose", "-p", stack_name, "ps", "--format", "{{.Name}}"])
        .current_dir(&stack_dir)
        .output()
        .await;

    match output {
        Ok(out) => {
            let names = String::from_utf8_lossy(&out.stdout);
            let first = names.lines().next().unwrap_or("").trim().to_string();
            if !first.is_empty() {
                tracing::info!("Detected container name: {first} for stack {stack_name}");
                first
            } else {
                stack_name.to_string()
            }
        }
        Err(_) => stack_name.to_string(),
    }
}

/// After a successful compose `up`, detect the primary container's real name
/// and persist it into `services.container_id`, so the Logs tab and container
/// discovery resolve the right container.
///
/// The raw docker-compose catalog path never sets `container_id` on create
/// (unlike the git pipeline), and docker-compose names containers
/// `pier-{project}-{service}-1`, not `pier-{project}`. Without this, the Logs
/// tab inspects the project name and gets HTTP 500.
///
/// Best-effort: only writes when a real container name was detected (i.e. it
/// differs from the stack name); never fails the caller's deploy.
pub(crate) async fn persist_container_name(state: &AppState, service_id: &str, stack_name: &str) {
    let name = detect_container_name(stack_name, &state.config).await;
    if name == stack_name {
        // `docker compose ps` returned nothing usable — leave container_id as
        // is rather than storing the (wrong) project name.
        return;
    }
    match state.db.lock() {
        Ok(db) => {
            if let Err(e) = db.execute(
                "UPDATE services SET container_id = ?1, updated_at = datetime('now') WHERE id = ?2",
                rusqlite::params![name, service_id],
            ) {
                tracing::warn!("persist_container_name: DB update failed for {service_id}: {e}");
            }
        }
        Err(e) => tracing::warn!("persist_container_name: DB lock failed for {service_id}: {e}"),
    }
}

/// Recursively copy a directory.
async fn copy_dir_all(src: &std::path::Path, dst: &std::path::Path) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(dst).await?;
    let mut entries = tokio::fs::read_dir(src).await?;
    while let Some(entry) = entries.next_entry().await? {
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if entry.file_type().await?.is_dir() {
            Box::pin(copy_dir_all(&src_path, &dst_path)).await?;
        } else {
            tokio::fs::copy(&src_path, &dst_path).await?;
        }
    }
    Ok(())
}

/// Strip `ports:` sections from service blocks in docker-compose YAML.
/// Ports are extracted separately and managed by Pier (no host port bindings needed).
pub(crate) fn strip_compose_ports(yaml: &str) -> String {
    let lines: Vec<&str> = yaml.lines().collect();
    let mut result = Vec::new();
    let mut skip_ports = false;

    for line in &lines {
        let trimmed = line.trim();
        // Detect service-level ports: (indented with 4+ spaces)
        if trimmed == "ports:" && (line.starts_with("    ") || line.starts_with("\t\t")) {
            skip_ports = true;
            continue;
        }
        if skip_ports {
            if trimmed.starts_with("- ") {
                continue; // skip port entries
            }
            skip_ports = false;
        }
        result.push(*line);
    }

    result.join("\n")
}

/// Re-emit every service's `ports:` block from `port_allocations` rows so
/// `docker compose up` brings up the container already published exactly the
/// way Pier wants.
///
/// Only `is_public=1` rows produce a host binding (`0.0.0.0:public_port:container_port`).
/// Private rows stay reachable through `pier-net` by container name and need
/// no host binding — mirroring how Coolify's "Ports Mappings" works (and
/// avoiding the duplicate-bind crash that hits docker compose when both
/// `127.0.0.1:N:N` and `0.0.0.0:N:N` are emitted for the same host port).
///
/// Multi-service compose stacks route rows by `port_allocations.compose_service`;
/// single-service stacks (compose_service IS NULL) drop everything into the
/// only block. Services with no public ports get no `ports:` block at all.
///
/// Pair with `strip_compose_ports`: strip removes whatever the user wrote
/// (it's no longer authoritative), this re-emits from the DB. The pair makes
/// the operator's toggle state survive `git pull` + redeploy without a
/// post-deploy Bollard recreate.
/// One `port_allocations` row distilled to the bits inject needs.
/// `(compose_service, container_port, is_public, host_port, public_port, protocol)`;
/// `protocol` is the `port_allocations.protocol` value (`tcp` | `udp` | `both`).
pub(crate) type PortRow = (Option<String>, u16, bool, u16, Option<u16>, String);

pub(crate) fn inject_ports_from_db(state: &AppState, service_id: &str, yaml: &str) -> String {
    let rows: Vec<PortRow> = {
        let Ok(db) = state.db.lock() else {
            return yaml.to_string();
        };
        let Ok(mut stmt) = db.prepare(
            "SELECT compose_service, container_port, is_public, host_port, public_port, protocol \
             FROM port_allocations WHERE service_id = ?1 ORDER BY rowid",
        ) else {
            return yaml.to_string();
        };
        let iter = stmt.query_map([service_id], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, i64>(1)? as u16,
                row.get::<_, i64>(2)? != 0,
                row.get::<_, i64>(3)? as u16,
                row.get::<_, Option<i64>>(4)?.map(|p| p as u16),
                row.get::<_, String>(5)?,
            ))
        });
        match iter {
            Ok(it) => it.filter_map(|r| r.ok()).collect(),
            Err(_) => return yaml.to_string(),
        }
    };

    if rows.is_empty() {
        return yaml.to_string();
    }

    inject_ports_into_yaml(yaml, &rows)
}

/// Locate an existing `ports:` dash-list block under a service in
/// `lines[search_start..search_end]` at indent `prop_indent`. Returns
/// `(ports_start, ports_end)` exclusive — suitable for `lines.drain(...)`.
/// Inline form `ports: ["3050:3050"]` is intentionally NOT matched; Pier's
/// compose parser doesn't support it either, so the rare inline-using
/// operator gets unchanged behavior (and an opportunity to migrate).
fn find_dash_list_ports_block(
    lines: &[String],
    search_start: usize,
    search_end: usize,
    prop_indent: usize,
) -> Option<(usize, usize)> {
    let ports_start = (search_start..search_end).find(|&i| {
        let line = &lines[i];
        if line.trim() != "ports:" {
            return false;
        }
        let indent = line.len() - line.trim_start().len();
        indent == prop_indent
    })?;

    // Block extends through any deeper-indented or blank lines after
    // `ports:`. Stop at the first sibling property (indent <= prop_indent
    // AND non-blank). Trim trailing blanks so we don't eat the cosmetic
    // separator between service blocks.
    let mut ports_end = ports_start + 1;
    while ports_end < search_end {
        let line = &lines[ports_end];
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            let indent = line.len() - line.trim_start().len();
            if indent <= prop_indent {
                break;
            }
        }
        ports_end += 1;
    }
    while ports_end > ports_start + 1 && lines[ports_end - 1].trim().is_empty() {
        ports_end -= 1;
    }

    Some((ports_start, ports_end))
}

/// Pure rewriter: take a docker-compose YAML and a set of `port_allocations`
/// rows, return the YAML with each service's `ports:` block dropped and
/// reinjected to reflect the rows. **Removes** existing `ports:` blocks
/// before injecting so the output is idempotent across repeated calls and
/// has no chance of producing the dual-`ports:` YAML hazard (which broke
/// the mqtt server: operator wrote `ports: - "1883:1883"` and Pier appended
/// its own block — `docker compose up` then picked one non-deterministically).
///
/// Private rows produce no host binding — the container stays reachable
/// through the compose project network by service name. A row with
/// `is_public=false` is effectively "remove from compose".
pub(crate) fn inject_ports_into_yaml(yaml: &str, rows: &[PortRow]) -> String {
    let mut lines: Vec<String> = yaml.lines().map(|l| l.to_string()).collect();

    // Locate top-level `services:`.
    let services_idx = match lines
        .iter()
        .position(|l| l.trim() == "services:" && !l.starts_with(' ') && !l.starts_with('\t'))
    {
        Some(i) => i,
        None => return yaml.to_string(),
    };

    // Service-name indent.
    let service_indent = lines
        .iter()
        .skip(services_idx + 1)
        .find_map(|line| {
            if line.trim().is_empty() {
                return None;
            }
            let indent = line.len() - line.trim_start().len();
            if indent == 0 {
                return Some(0);
            }
            Some(indent)
        })
        .unwrap_or(0);
    if service_indent == 0 {
        return yaml.to_string();
    }

    // Collect (name, start, end) for each service block.
    let mut service_ranges: Vec<(String, usize, usize)> = Vec::new();
    let mut current: Option<(String, usize)> = None;
    for (i, line) in lines.iter().enumerate().skip(services_idx + 1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            if let Some((n, s)) = current.take() {
                service_ranges.push((n, s, i));
            }
            break;
        }
        if indent == service_indent && trimmed.ends_with(':') {
            if let Some((n, s)) = current.take() {
                service_ranges.push((n, s, i));
            }
            current = Some((trimmed.trim_end_matches(':').trim().to_string(), i));
        }
    }
    if let Some((n, s)) = current.take() {
        service_ranges.push((n, s, lines.len()));
    }

    if service_ranges.is_empty() {
        return yaml.to_string();
    }

    let only_one_service = service_ranges.len() == 1;

    // Walk services in reverse so earlier indices stay valid as we splice in
    // the `ports:` block. For each service we (1) remove any existing `ports:`
    // block — operator-authored OR previously injected — and (2) write a fresh
    // block based on current is_public state. This makes inject idempotent
    // and prevents the dual-block YAML hazard that bit the mqtt server: if
    // the operator wrote `ports: - "1883:1883"` AND Pier appended its own
    // `ports: - "0.0.0.0:1883:1883"`, `docker compose up` had to pick one
    // and the result was non-deterministic.
    for (svc_name, start, end) in service_ranges.iter().rev() {
        let svc_rows: Vec<&PortRow> = rows
            .iter()
            .filter(|(cs, _, _, _, _, _)| match cs {
                Some(name) => name == svc_name,
                None => only_one_service,
            })
            .collect();

        if svc_rows.is_empty() {
            // No port_allocations claim this compose service — leave its
            // ports: block (if any) alone. The operator may be managing it
            // outside Pier's port_allocations registry.
            continue;
        }

        // Property indent of this block.
        let prop_indent = (start + 1..*end)
            .find_map(|i| {
                let line = &lines[i];
                if line.trim().is_empty() {
                    return None;
                }
                let ind = line.len() - line.trim_start().len();
                if ind > service_indent {
                    Some(ind)
                } else {
                    None
                }
            })
            .unwrap_or(service_indent + 2);

        // Strip any pre-existing `ports:` block in this service's range.
        // Only matches the dash-list form (`ports:\n  - "..."`); the rare
        // inline form (`ports: ["3050:3050"]`) is not supported by Pier's
        // compose parser and is left intact — if encountered, the operator
        // gets a dual-block YAML and we'd want a separate issue for it.
        let mut svc_end = *end;
        if let Some((ports_start, ports_end)) =
            find_dash_list_ports_block(&lines, *start + 1, svc_end, prop_indent)
        {
            let removed = ports_end - ports_start;
            lines.drain(ports_start..ports_end);
            svc_end -= removed;
        }

        let key_pad = " ".repeat(prop_indent);
        let item_pad = " ".repeat(prop_indent + 2);

        // One binding per row: `0.0.0.0:public:container` when the operator
        // turned the service public, `127.0.0.1:host:container` otherwise.
        // The loopback line is what the Ports card already promises ("Local
        // 127.0.0.1:…") and what the catalog emitter has always written, so a
        // stack deployed from compose reaches the host the same way one from
        // the catalog does. The two never collide: a public row emits only the
        // `0.0.0.0` line, so the same container port is bound once.
        //
        // Only the first row per container port is written. Two rows for the
        // same port (left over from a compose that mapped it twice) would
        // otherwise round-trip as two mappings, get parsed back into two rows
        // on the next deploy, and bind the same public port twice.
        let mut port_lines: Vec<String> = Vec::new();
        let mut seen_container_ports: std::collections::HashSet<u16> =
            std::collections::HashSet::new();
        for (_, container_port, is_public, host_port, public_port, protocol) in &svc_rows {
            if !seen_container_ports.insert(*container_port) {
                continue;
            }
            let (bind, host) = if *is_public {
                let Some(pp) = public_port else { continue };
                ("0.0.0.0", *pp)
            } else {
                ("127.0.0.1", *host_port)
            };
            // One line per published protocol (two for `both`). TCP keeps the
            // bare `host:container` form so existing stacks render unchanged;
            // Docker publishes TCP unless told otherwise.
            for proto in crate::db::ports::docker_protocols(protocol) {
                let suffix = if *proto == "tcp" { "" } else { "/udp" };
                port_lines.push(format!(
                    "{item_pad}- \"{bind}:{host}:{container_port}{suffix}\""
                ));
            }
        }
        if port_lines.is_empty() {
            // Nothing to publish — leave the service without a `ports:` block.
            // The old block (if any) was already removed above.
            continue;
        }
        let mut block = vec![format!("{key_pad}ports:")];
        block.extend(port_lines);

        // Insert just before any trailing blank lines at the end of the
        // (possibly shortened) service block, mirroring
        // `inject_env_file_into_services`.
        let mut insert_at = svc_end;
        while insert_at > start + 1 && lines[insert_at - 1].trim().is_empty() {
            insert_at -= 1;
        }
        let _: Vec<String> = lines.splice(insert_at..insert_at, block).collect();
    }

    let mut out = lines.join("\n");
    if yaml.ends_with('\n') && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Inject `env_file: - .env` into every service block of a docker-compose
/// YAML that does not already declare `env_file:`. Compose merges `env_file`
/// values *under* anything in `environment:`, so this gives users a
/// "Environment Variables in the Pier UI flow into the container by default,
/// `environment:` in compose still wins for explicit overrides" experience.
///
/// Services that already specify their own `env_file:` (in any form — string,
/// list, single-line) are left untouched: an explicit user choice in the
/// compose file always takes priority over Pier's auto-injection.
///
/// The function preserves the file's existing indentation style (2-space vs
/// 4-space) by inferring per-service property indent from the first indented
/// line inside each service block, falling back to `service_indent + 2`.
fn inject_env_file_into_services(yaml: &str) -> String {
    let mut lines: Vec<String> = yaml.lines().map(|l| l.to_string()).collect();

    // Locate the top-level `services:` key.
    let services_idx = match lines
        .iter()
        .position(|l| l.trim() == "services:" && !l.starts_with(' ') && !l.starts_with('\t'))
    {
        Some(i) => i,
        None => return yaml.to_string(),
    };

    // Determine the indent shared by every direct child of `services:`.
    let service_indent = lines
        .iter()
        .skip(services_idx + 1)
        .find_map(|line| {
            if line.trim().is_empty() {
                return None;
            }
            let indent = line.len() - line.trim_start().len();
            if indent == 0 {
                return Some(0); // sentinel: another top-level key, no services
            }
            Some(indent)
        })
        .unwrap_or(0);
    if service_indent == 0 {
        return yaml.to_string();
    }

    // Collect (start, end) ranges for each service block. `end` is exclusive.
    let mut service_ranges: Vec<(usize, usize)> = Vec::new();
    let mut current_start: Option<usize> = None;
    for (i, line) in lines.iter().enumerate().skip(services_idx + 1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            // New top-level key — services: section ends here.
            if let Some(start) = current_start.take() {
                service_ranges.push((start, i));
            }
            break;
        }
        if indent == service_indent && trimmed.ends_with(':') {
            // Close the previous service before opening a new one.
            if let Some(start) = current_start.take() {
                service_ranges.push((start, i));
            }
            current_start = Some(i);
        }
    }
    if let Some(start) = current_start.take() {
        service_ranges.push((start, lines.len()));
    }

    // Process in reverse so earlier indices stay valid as we insert lines.
    for (start, end) in service_ranges.into_iter().rev() {
        // Infer this service's property indent from the first indented body line.
        let prop_indent = lines[start + 1..end]
            .iter()
            .find_map(|line| {
                if line.trim().is_empty() {
                    return None;
                }
                let indent = line.len() - line.trim_start().len();
                if indent > service_indent {
                    Some(indent)
                } else {
                    None
                }
            })
            .unwrap_or(service_indent + 2);

        // If the user already set env_file: at this service's prop level, skip.
        let has_env_file = lines[start + 1..end].iter().any(|l| {
            let indent = l.len() - l.trim_start().len();
            indent == prop_indent && l.trim_start().starts_with("env_file:")
        });
        if has_env_file {
            continue;
        }

        // Insert just before any trailing blank lines that separate services.
        let mut insert_at = end;
        while insert_at > start + 1 && lines[insert_at - 1].trim().is_empty() {
            insert_at -= 1;
        }

        let pad = " ".repeat(prop_indent);
        lines.insert(insert_at, format!("{pad}env_file:"));
        lines.insert(insert_at + 1, format!("{pad}  - .env"));
    }

    lines.join("\n")
}

/// Inject `extra_hosts:` entries into every `services:` block so the
/// container resolves Pier mesh peer names (`vps1.mesh`, `vps2.mesh`,
/// …) to their private mesh IPs. This is how an app deployed on one
/// node reaches a sibling app on another through the WireGuard tunnel
/// without the operator hard-coding `10.42.0.x` in env vars.
///
/// `hosts` is `(hostname, ip)` pairs already sanitised by the caller.
/// Pass an empty slice to leave the YAML untouched (e.g. mesh
/// disabled, no active peers, or the deployment isn't supposed to
/// participate in mesh-DNS).
///
/// Services that already declare an `extra_hosts:` key are left alone
/// — overwriting would silently drop the operator's entries. The
/// trade-off is that those services don't get mesh-DNS automatically;
/// they can include the entries themselves if they want both.
pub fn inject_mesh_extra_hosts_into_services(yaml: &str, hosts: &[(String, String)]) -> String {
    if hosts.is_empty() {
        return yaml.to_string();
    }
    let mut lines: Vec<String> = yaml.lines().map(|l| l.to_string()).collect();

    // Locate top-level `services:` — same scanning approach as
    // inject_env_file_into_services. Kept inline rather than
    // refactored into a shared helper because the structural-edit
    // pattern is small and clearer when read top-to-bottom.
    let services_idx = match lines
        .iter()
        .position(|l| l.trim() == "services:" && !l.starts_with(' ') && !l.starts_with('\t'))
    {
        Some(i) => i,
        None => return yaml.to_string(),
    };

    let service_indent = lines
        .iter()
        .skip(services_idx + 1)
        .find_map(|line| {
            if line.trim().is_empty() {
                return None;
            }
            let indent = line.len() - line.trim_start().len();
            if indent == 0 {
                return Some(0);
            }
            Some(indent)
        })
        .unwrap_or(0);
    if service_indent == 0 {
        return yaml.to_string();
    }

    let mut service_ranges: Vec<(usize, usize)> = Vec::new();
    let mut current_start: Option<usize> = None;
    for (i, line) in lines.iter().enumerate().skip(services_idx + 1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            if let Some(start) = current_start.take() {
                service_ranges.push((start, i));
            }
            break;
        }
        if indent == service_indent && trimmed.ends_with(':') {
            if let Some(start) = current_start.take() {
                service_ranges.push((start, i));
            }
            current_start = Some(i);
        }
    }
    if let Some(start) = current_start.take() {
        service_ranges.push((start, lines.len()));
    }

    for (start, end) in service_ranges.into_iter().rev() {
        let prop_indent = lines[start + 1..end]
            .iter()
            .find_map(|line| {
                if line.trim().is_empty() {
                    return None;
                }
                let indent = line.len() - line.trim_start().len();
                if indent > service_indent {
                    Some(indent)
                } else {
                    None
                }
            })
            .unwrap_or(service_indent + 2);

        let has_extra_hosts = lines[start + 1..end].iter().any(|l| {
            let indent = l.len() - l.trim_start().len();
            indent == prop_indent && l.trim_start().starts_with("extra_hosts:")
        });
        if has_extra_hosts {
            continue;
        }

        let mut insert_at = end;
        while insert_at > start + 1 && lines[insert_at - 1].trim().is_empty() {
            insert_at -= 1;
        }

        let pad = " ".repeat(prop_indent);
        lines.insert(insert_at, format!("{pad}extra_hosts:"));
        for (i, (host, ip)) in hosts.iter().enumerate() {
            lines.insert(insert_at + 1 + i, format!("{pad}  - \"{host}:{ip}\""));
        }
    }

    lines.join("\n")
}

/// Ensure every `services:` block carries Pier's identity labels
/// (`pier.service.id`, `pier.catalog.id`) so container discovery — the Logs
/// tab, port-sync, and the port-toggle recreate path — can correlate a
/// running container back to its `services` row by label, independent of the
/// container's runtime name.
///
/// Only the raw docker-compose catalog path needs this: Pier's own catalog
/// builder and the Dockerfile/railpack paths already emit these labels.
///
/// Idempotent: a service block that already contains `pier.service.id` is left
/// untouched, so re-deploying never duplicates labels. Handles all three label
/// shapes — absent, an existing `labels:` map, and an existing `labels:` list.
/// A no-op when the YAML has no parseable top-level `services:` map. Services
/// written as inline maps (`web: {...}`) are skipped, matching the other
/// line-based injectors' subset of supported syntax.
/// Add `init: true` to every service that does not already say otherwise.
///
/// A container's first process is PID 1, and the kernel does not apply default
/// signal handlers to PID 1. Two consequences, both measured on a clean host:
/// an app that orphans children never reaps them (a node workload accumulated
/// 3495 zombies in the time `init: true` held it at 0, and a python one
/// exhausted its process table to the point `docker exec` could no longer
/// fork), and an app with no SIGTERM handler ignores `docker stop` until the
/// 30s timeout turns it into SIGKILL — 31s and exit 137, against sub-second
/// and a clean exit 143 with an init present.
///
/// A service that already declares `init:` is left alone, whatever it says:
/// an explicit `init: false` is an operator decision, not an oversight.
pub fn inject_init_into_services(yaml: &str) -> String {
    let mut lines: Vec<String> = yaml.lines().map(|l| l.to_string()).collect();

    let services_idx = match lines
        .iter()
        .position(|l| l.trim() == "services:" && !l.starts_with(' ') && !l.starts_with('\t'))
    {
        Some(i) => i,
        None => return yaml.to_string(),
    };

    let service_indent = lines
        .iter()
        .skip(services_idx + 1)
        .find_map(|line| {
            if line.trim().is_empty() {
                return None;
            }
            let indent = line.len() - line.trim_start().len();
            if indent == 0 {
                return Some(0);
            }
            Some(indent)
        })
        .unwrap_or(0);
    if service_indent == 0 {
        return yaml.to_string();
    }

    // (start, end) of each service block, end exclusive.
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut current: Option<usize> = None;
    for (i, line) in lines.iter().enumerate().skip(services_idx + 1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            if let Some(s) = current.take() {
                ranges.push((s, i));
            }
            break;
        }
        if indent == service_indent && trimmed.ends_with(':') {
            if let Some(s) = current.take() {
                ranges.push((s, i));
            }
            current = Some(i);
        }
    }
    if let Some(s) = current.take() {
        ranges.push((s, lines.len()));
    }

    // Reverse so earlier indices stay valid as lines are spliced in.
    for (start, end) in ranges.iter().rev() {
        let prop_indent = (start + 1..*end)
            .find_map(|i| {
                let line = &lines[i];
                if line.trim().is_empty() {
                    return None;
                }
                let ind = line.len() - line.trim_start().len();
                (ind > service_indent).then_some(ind)
            })
            .unwrap_or(service_indent + 2);

        let declares_init = (start + 1..*end).any(|i| {
            let line = &lines[i];
            let ind = line.len() - line.trim_start().len();
            ind == prop_indent && line.trim().starts_with("init:")
        });
        if declares_init {
            continue;
        }

        // Insert before any trailing blank lines so the file keeps its shape.
        let mut at = *end;
        while at > start + 1 && lines[at - 1].trim().is_empty() {
            at -= 1;
        }
        lines.insert(at, format!("{}init: true", " ".repeat(prop_indent)));
    }

    let mut out = lines.join("\n");
    if yaml.ends_with('\n') {
        out.push('\n');
    }
    out
}

pub fn inject_pier_labels(yaml: &str, service_id: &str, catalog_id: &str) -> String {
    let mut lines: Vec<String> = yaml.lines().map(|l| l.to_string()).collect();

    let services_idx = match lines
        .iter()
        .position(|l| l.trim() == "services:" && !l.starts_with(' ') && !l.starts_with('\t'))
    {
        Some(i) => i,
        None => return yaml.to_string(),
    };

    let service_indent = lines
        .iter()
        .skip(services_idx + 1)
        .find_map(|line| {
            if line.trim().is_empty() {
                return None;
            }
            let indent = line.len() - line.trim_start().len();
            if indent == 0 {
                return Some(0);
            }
            Some(indent)
        })
        .unwrap_or(0);
    if service_indent == 0 {
        return yaml.to_string();
    }

    // Collect (start, end) ranges of each service block (end exclusive), using
    // the same scan as inject_mesh_extra_hosts_into_services.
    let mut service_ranges: Vec<(usize, usize)> = Vec::new();
    let mut current_start: Option<usize> = None;
    for (i, line) in lines.iter().enumerate().skip(services_idx + 1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            if let Some(start) = current_start.take() {
                service_ranges.push((start, i));
            }
            break;
        }
        if indent == service_indent && trimmed.ends_with(':') {
            if let Some(start) = current_start.take() {
                service_ranges.push((start, i));
            }
            current_start = Some(i);
        }
    }
    if let Some(start) = current_start.take() {
        service_ranges.push((start, lines.len()));
    }

    // Process blocks in reverse so earlier insert indices stay valid.
    for (start, end) in service_ranges.into_iter().rev() {
        // Idempotency: skip blocks a previous deploy already labeled.
        if lines[start + 1..end]
            .iter()
            .any(|l| l.contains("pier.service.id"))
        {
            continue;
        }

        let prop_indent = lines[start + 1..end]
            .iter()
            .find_map(|line| {
                if line.trim().is_empty() {
                    return None;
                }
                let indent = line.len() - line.trim_start().len();
                if indent > service_indent {
                    Some(indent)
                } else {
                    None
                }
            })
            .unwrap_or(service_indent + 2);

        // Existing `labels:` key at the service-property level (not one nested
        // under `deploy:`/`build:`, which sit at a deeper indent).
        let labels_idx = lines[start + 1..end]
            .iter()
            .position(|l| {
                let indent = l.len() - l.trim_start().len();
                indent == prop_indent && l.trim() == "labels:"
            })
            .map(|rel| start + 1 + rel);

        match labels_idx {
            Some(labels_idx) => {
                // Map vs list is decided by the first child under `labels:`.
                let child = lines[labels_idx + 1..end].iter().find_map(|line| {
                    if line.trim().is_empty() {
                        return None;
                    }
                    let indent = line.len() - line.trim_start().len();
                    if indent > prop_indent {
                        Some((indent, line.trim_start().starts_with("- ")))
                    } else {
                        None
                    }
                });
                let (child_indent, is_list) = child.unwrap_or((prop_indent + 2, false));
                let pad = " ".repeat(child_indent);
                if is_list {
                    lines.insert(
                        labels_idx + 1,
                        format!("{pad}- \"pier.service.id={service_id}\""),
                    );
                    lines.insert(
                        labels_idx + 2,
                        format!("{pad}- \"pier.catalog.id={catalog_id}\""),
                    );
                } else {
                    lines.insert(
                        labels_idx + 1,
                        format!("{pad}pier.service.id: \"{service_id}\""),
                    );
                    lines.insert(
                        labels_idx + 2,
                        format!("{pad}pier.catalog.id: \"{catalog_id}\""),
                    );
                }
            }
            None => {
                // No labels key: append a fresh `labels:` map at the block end.
                let mut insert_at = end;
                while insert_at > start + 1 && lines[insert_at - 1].trim().is_empty() {
                    insert_at -= 1;
                }
                let pad = " ".repeat(prop_indent);
                let child_pad = " ".repeat(prop_indent + 2);
                lines.insert(insert_at, format!("{pad}labels:"));
                lines.insert(
                    insert_at + 1,
                    format!("{child_pad}pier.service.id: \"{service_id}\""),
                );
                lines.insert(
                    insert_at + 2,
                    format!("{child_pad}pier.catalog.id: \"{catalog_id}\""),
                );
            }
        }
    }

    lines.join("\n")
}

/// Build the list of mesh peer hostnames Pier should inject into every
/// deployed stack. Returns an empty vec when mesh is disabled or no
/// peers have reached `status='active'` — the caller is expected to
/// treat that as "skip injection".
///
/// Hostname normalisation: `lower(server.name)`, swap whitespace +
/// non-`[a-z0-9.-]` characters for `-`, collapse runs, suffix with
/// `.mesh`. Predictable and reversible enough for the operator to
/// guess what to put in their app env (`http://vps1-master.mesh:8080`)
/// before they go look at the dashboard.
pub fn mesh_hosts_for_inject(state: &crate::state::AppState) -> Vec<(String, String)> {
    let db = match state.db.lock() {
        Ok(g) => g,
        Err(_) => return Vec::new(),
    };
    let enabled: i64 = db
        .query_row(
            "SELECT enabled FROM wireguard_config WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if enabled != 1 {
        return Vec::new();
    }
    let mut stmt = match db.prepare(
        "SELECT s.name, wp.assigned_ip
         FROM wireguard_peers wp
         JOIN servers s ON s.id = wp.server_id
         WHERE wp.status = 'active'
           AND wp.public_key IS NOT NULL",
    ) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let rows = match stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    let mut out: Vec<(String, String)> = Vec::new();
    let mut server_names_taken: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for row in rows.flatten() {
        let host = normalize_mesh_hostname(&row.0);
        server_names_taken.insert(host.clone());
        out.push((host, row.1));
    }

    // Drop the prepared statement before opening another one — sqlite
    // doesn't allow two concurrent prepared statements on the same
    // connection in rusqlite's binding.
    drop(stmt);

    // Service-DNS overlay (Etap 3.3): each row in `service_dns` maps a
    // logical name → host server. Inject `<name>.mesh` → server's mesh
    // IP so consumer stacks can `postgres://db.mesh:5432/...` instead
    // of hard-coding the per-node hostname.
    //
    // We only emit a row when:
    //   - the target server has an active wireguard_peers row (i.e. the
    //     IP we'd inject is the same one its server-mesh hostname is
    //     already using)
    //   - the logical name doesn't collide with an existing
    //     <server>.mesh hostname (the API layer refuses these at
    //     INSERT time, but defence-in-depth here costs nothing)
    let mut stmt_dns = match db.prepare(
        "SELECT sd.name, wp.assigned_ip \
         FROM service_dns sd \
         JOIN wireguard_peers wp ON wp.server_id = sd.server_id \
         WHERE wp.status = 'active'",
    ) {
        Ok(s) => s,
        Err(_) => return out,
    };
    let dns_rows = match stmt_dns.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) {
        Ok(r) => r,
        Err(_) => return out,
    };
    for row in dns_rows.flatten() {
        let host = format!("{}.mesh", row.0);
        if server_names_taken.contains(&host) {
            continue;
        }
        out.push((host, row.1));
    }
    out
}

/// Redeploy every locally-managed compose stack to pick up a fresh
/// `extra_hosts` map. Used by the service-DNS CRUD endpoints to make
/// changes visible to running containers — extra_hosts is only read
/// at container create-time, so a `docker compose up -d` against the
/// existing spec is what actually plumbs the new entry through.
///
/// Async background task. Per-stack failures are logged at WARN but
/// don't abort the rest of the pass — the operator's intent is "best
/// effort, get most stacks pointing at the new IP" and we shouldn't
/// hold up the API response or strand the remaining stacks just
/// because one of them had an image pull glitch.
pub fn spawn_redeploy_all_compose(state: crate::state::SharedState) {
    tokio::spawn(async move {
        // Snapshot the candidate list under the DB lock, then release
        // before any docker work. Each redeploy can take seconds, so
        // holding the lock across the loop would block every other
        // request.
        let candidates: Vec<(String, String, String)> = {
            let db = match state.db.lock() {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!("redeploy_all_compose: DB lock: {e}");
                    return;
                }
            };
            let mut stmt = match db.prepare(
                "SELECT id, name, compose_content \
                 FROM services \
                 WHERE service_type = 'compose' \
                   AND compose_content IS NOT NULL \
                   AND compose_content <> '' \
                   AND status = 'running' \
                   AND owner_server_id IS NULL",
            ) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("redeploy_all_compose: prepare: {e}");
                    return;
                }
            };
            let rows = match stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            }) {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("redeploy_all_compose: query: {e}");
                    return;
                }
            };
            rows.filter_map(|r| r.ok()).collect()
        };

        if candidates.is_empty() {
            tracing::debug!("redeploy_all_compose: no running stacks to refresh");
            return;
        }
        tracing::info!(
            "redeploy_all_compose: refreshing {} stack(s) after mesh-hosts change",
            candidates.len()
        );

        for (id, name, yaml) in candidates {
            // Same auth-map pickup as `api::compose::deploy` — private
            // registry credentials still apply to a redeploy.
            let auth = state
                .db
                .lock()
                .ok()
                .and_then(|db| crate::docker::auth::auth_map_for_service(&db, &id).ok())
                .filter(|m| !m.is_empty());
            match crate::docker::deploy_service_stack(&state, &id, &name, &yaml, auth).await {
                Ok(_) => tracing::info!("redeploy_all_compose: {name} ok"),
                Err(e) => tracing::warn!("redeploy_all_compose: {name} failed: {e}"),
            }
        }
    });
}

fn normalize_mesh_hostname(name: &str) -> String {
    let mut s = String::with_capacity(name.len() + 5);
    let mut prev_dash = true; // suppress leading dashes
    for c in name.chars() {
        let ch = c.to_ascii_lowercase();
        let allowed = ch.is_ascii_alphanumeric() || ch == '.' || ch == '-';
        if allowed {
            s.push(ch);
            prev_dash = ch == '-' || ch == '.';
        } else if !prev_dash {
            s.push('-');
            prev_dash = true;
        }
    }
    while s.ends_with('-') || s.ends_with('.') {
        s.pop();
    }
    if s.is_empty() {
        s.push_str("peer");
    }
    s.push_str(".mesh");
    s
}

/// Load a service's env vars from `services.env_json` into a flat map for
/// docker-compose-style `${VAR}` substitution. Returns an empty map on any
/// error (caller treats unset vars as empty).
pub(crate) fn load_env_map(
    state: &AppState,
    service_id: &str,
) -> std::collections::HashMap<String, String> {
    let env_json: Option<String> = state
        .db
        .lock()
        .ok()
        .and_then(|db| {
            db.query_row(
                "SELECT env_json FROM services WHERE id = ?1",
                [service_id],
                |row| row.get(0),
            )
            .ok()
        })
        .flatten();
    let decrypted = crate::crypto::decrypt_env_json(env_json.as_deref());
    match serde_json::from_str::<serde_json::Value>(&decrypted) {
        Ok(serde_json::Value::Object(map)) => map
            .into_iter()
            .map(|(k, v)| {
                let s = match v {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                };
                (k, s)
            })
            .collect(),
        _ => std::collections::HashMap::new(),
    }
}

/// Substitute docker-compose-style variable references in a single token.
/// Supports `${VAR}` (empty if unset) and `${VAR:-default}` (default if unset).
/// Other `$` usages are left as-is.
fn substitute_compose_vars(s: &str, env: &std::collections::HashMap<String, String>) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            if let Some(close_off) = bytes[i + 2..].iter().position(|&b| b == b'}') {
                let inner = &s[i + 2..i + 2 + close_off];
                let resolved = if let Some(idx) = inner.find(":-") {
                    let var = &inner[..idx];
                    let default = &inner[idx + 2..];
                    env.get(var).cloned().unwrap_or_else(|| default.to_string())
                } else {
                    env.get(inner).cloned().unwrap_or_default()
                };
                out.push_str(&resolved);
                i += 2 + close_off + 1;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Strip the obsolete `version:` field from docker-compose YAML.
fn strip_compose_version(yaml: &str) -> String {
    yaml.lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.starts_with("version:")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Decrypt and format a stored `services.env_json` value as the body of a
/// `.env` file (plaintext `KEY=VALUE` lines, one per line, no trailing
/// newline). Pure function — split out so the encryption/serialization logic
/// is unit-testable without an `AppState`.
pub(crate) fn env_json_to_env_content(stored_env_json: Option<&str>) -> String {
    let decrypted = crate::crypto::decrypt_env_json(stored_env_json);
    match serde_json::from_str::<serde_json::Value>(&decrypted) {
        Ok(serde_json::Value::Object(map)) => {
            let mut lines = Vec::new();
            for (k, v) in &map {
                let val = match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                lines.push(format!("{k}={val}"));
            }
            lines.join("\n")
        }
        _ => String::new(),
    }
}

/// Write an .env file to the stack directory from the service's env_json.
///
/// Decrypts `services.env_json` (handles both encrypted `ENC:...` and legacy
/// plaintext) and materializes plaintext `KEY=VALUE` lines to
/// `{stack_dir}/.env`. Compose reads this file only on `compose up`; running
/// containers keep the env baked in at create time, so we don't need to
/// regenerate on Docker daemon restart.
///
/// Writes are atomic (`.env.tmp` + `rename`) so concurrent redeploys of the
/// same service can never observe a partial file. Permissions are set on the
/// temp file before rename to avoid a window with default umask on the final
/// path.
pub(crate) async fn write_env_file(state: &AppState, service_id: &str, stack_name: &str) {
    let env_json: Option<String> = state
        .db
        .lock()
        .ok()
        .and_then(|db| {
            db.query_row(
                "SELECT env_json FROM services WHERE id = ?1",
                [service_id],
                |row| row.get(0),
            )
            .ok()
        })
        .flatten();

    if env_json.as_deref().is_some_and(|s| s.starts_with("ENC:"))
        && crate::crypto::decrypt_env_json(env_json.as_deref()) == "{}"
    {
        tracing::warn!(
            "env_json decrypt returned empty for service {service_id}; \
             check PIER_SECRET — container will start with no env"
        );
    }
    let env_content = env_json_to_env_content(env_json.as_deref());

    let stack_dir = state.config.data_dir.join("stacks").join(stack_name);
    let env_path = stack_dir.join(".env");
    let tmp_path = stack_dir.join(".env.tmp");
    let _ = tokio::fs::create_dir_all(&stack_dir).await;

    if let Err(e) = tokio::fs::write(&tmp_path, &env_content).await {
        tracing::warn!("Failed to write .env.tmp for {stack_name}: {e}");
        return;
    }
    // SEC-006: restrict permissions on the tmp file BEFORE rename — otherwise
    // there's a brief window where the final .env exists with the default umask.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(e) = tokio::fs::rename(&tmp_path, &env_path).await {
        tracing::warn!("Failed to rename .env.tmp -> .env for {stack_name}: {e}");
        let _ = tokio::fs::remove_file(&tmp_path).await;
    }
}

/// Read .env from stack dir and save to services.env_json if currently empty.
/// This ensures canvas dependency detection works for git-deployed services.
fn persist_env_from_disk(state: &AppState, service_id: &str, stack_name: &str) {
    let db = match state.db.lock() {
        Ok(db) => db,
        Err(_) => return,
    };

    // Check if env_json already has data — decrypt first because the stored
    // value is usually an ENC: ciphertext.
    let current: Option<String> = db
        .query_row(
            "SELECT env_json FROM services WHERE id = ?1",
            [service_id],
            |row| row.get(0),
        )
        .ok()
        .flatten();

    let current_plain = crate::crypto::decrypt_env_json(current.as_deref());
    if current_plain != "{}" && current_plain != "null" && !current_plain.is_empty() {
        return; // Already has env data, don't overwrite
    }

    // Read .env from stack dir
    let env_path = state
        .config
        .data_dir
        .join("stacks")
        .join(stack_name)
        .join(".env");
    let content = match std::fs::read_to_string(&env_path) {
        Ok(c) => c,
        Err(_) => return,
    };

    let mut env_map = serde_json::Map::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            let val = val.trim_matches('"').trim_matches('\'');
            env_map.insert(
                key.trim().to_string(),
                serde_json::Value::String(val.to_string()),
            );
        }
    }

    if env_map.is_empty() {
        return;
    }

    if let Ok(json_str) = serde_json::to_string(&serde_json::Value::Object(env_map)) {
        let encrypted = crate::crypto::encrypt_env_json(&json_str);
        let _ = db.execute(
            "UPDATE services SET env_json = ?1 WHERE id = ?2",
            rusqlite::params![encrypted, service_id],
        );
    }
}

#[allow(dead_code)]
struct ServiceInfo {
    name: String,
    git_repo_url: Option<String>,
    git_source_id: Option<String>,
    build_strategy: Option<String>,
    compose_content: Option<String>,
    current_image: Option<String>,
    /// Optional container start-command override for the railpack branch.
    /// Ignored for dockerfile/docker-compose strategies.
    start_cmd: Option<String>,
    /// Optional KEY=VALUE\n... blob passed to `railpack build --env`.
    /// Ignored for dockerfile/docker-compose strategies.
    build_env_vars: Option<String>,
    /// Optional path (relative to repo root) to the compose file for the
    /// docker-compose strategy. May carry a leading `/`. `None` → default
    /// `docker-compose.yml`. Ignored for dockerfile/railpack strategies.
    compose_path: Option<String>,
    /// Optional subdirectory within the repo that becomes the build context
    /// root for ALL strategies (the monorepo case). `None`/'' → repo root.
    /// compose/dockerfile paths resolve relative to this directory.
    root_path: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{
        apply_pier_networks, backfill_orphan_port_rows, env_json_to_env_content,
        find_compose_candidates, inject_env_file_into_services, inject_init_into_services,
        inject_mesh_extra_hosts_into_services, inject_pier_labels, inject_ports_into_yaml,
        is_real_git_sha, normalize_mesh_hostname, tcp_ports_from_exposed, upsert_port_rows,
        ComposeService, PortRow,
    };
    use crate::crypto::encrypt_env_json;

    /// SHA-1 (40 hex) and SHA-256 (64 hex) commits are both real; synthetic
    /// deploy ids and other lengths are not.
    #[test]
    fn real_git_sha_accepts_sha1_and_sha256() {
        assert!(is_real_git_sha(&"a1".repeat(20)));
        assert!(is_real_git_sha(&"a1".repeat(32)));
        assert!(!is_real_git_sha(&"a".repeat(41)));
        assert!(!is_real_git_sha("manual-1234"));
        assert!(!is_real_git_sha(""));
    }

    /// EXPOSE is the only statement a portless compose makes about what the
    /// service listens on, so the parse has to survive both spellings and drop
    /// what Pier cannot route.
    #[test]
    fn exposed_ports_keeps_tcp_sorted_and_deduped() {
        let entries: Vec<String> = ["8010/tcp", "53/udp", "8010/tcp", "443", "not-a-port/tcp"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        assert_eq!(tcp_ports_from_exposed(&entries), vec![443, 8010]);
    }

    /// The case that started this: the file names an external network that is
    /// not the one picked at deploy time. The pick wins, the file reference is
    /// gone, and the stack is reachable from `pier-net`.
    #[test]
    fn pier_networks_replace_external_with_the_chosen_pair() {
        let yaml = "services:
  languagetool:
    image: erikvl87/languagetool:latest
    networks:
      - pier-voxly
networks:
  pier-voxly:
    external: true
";
        let got = apply_pier_networks(yaml, "pier-voxly-net");

        assert_eq!(
            got,
            "services:
  languagetool:
    image: erikvl87/languagetool:latest
    networks:
      - pier-voxly-net
      - pier-net
networks:
  pier-voxly-net:
    external: true
  pier-net:
    external: true
"
        );
    }

    /// A network the file creates itself stays: it segments the stack
    /// internally, which is the author's business, not Pier's.
    #[test]
    fn pier_networks_keep_compose_managed_segments() {
        let yaml = "services:
  app:
    image: app
    networks:
      - backend
      - stale-external
  db:
    image: postgres
    networks:
      - backend
networks:
  backend:
    driver: bridge
  stale-external:
    external: true
";
        let got = apply_pier_networks(yaml, "pier-shop");

        assert!(
            got.contains("      - backend"),
            "managed net dropped: {got}"
        );
        assert!(!got.contains("stale-external"), "external net kept: {got}");
        assert!(got.contains("  backend:\n    driver: bridge"), "{got}");
        assert_eq!(got.matches("      - pier-shop").count(), 2, "{got}");
        assert_eq!(got.matches("      - pier-net").count(), 2, "{got}");
    }

    /// Runs before every `docker compose up`, over YAML that may already carry
    /// the injection — so a second pass has to be a no-op.
    #[test]
    fn pier_networks_are_idempotent() {
        let yaml = "services:
  app:
    image: app
    networks:
      - own
networks:
  own:
    driver: bridge
";
        let once = apply_pier_networks(yaml, "pier-shop");
        let twice = apply_pier_networks(&once, "pier-shop");

        assert_eq!(once, twice);
    }

    /// A service that declares nothing gets the pair anyway — that is the whole
    /// point of the guarantee.
    #[test]
    fn pier_networks_added_to_a_service_without_any() {
        let yaml = "services:
  app:
    image: app
    restart: unless-stopped
";
        let got = apply_pier_networks(yaml, "pier-shop");

        assert_eq!(
            got,
            "services:
  app:
    image: app
    restart: unless-stopped
    networks:
      - pier-shop
      - pier-net
networks:
  pier-shop:
    external: true
  pier-net:
    external: true
"
        );
    }

    /// `network_mode:` and `networks:` cannot coexist — compose refuses the
    /// file outright, so such a service is left exactly as written.
    #[test]
    fn pier_networks_skip_a_service_using_network_mode() {
        let yaml = "services:
  vpn:
    image: vpn
    network_mode: host
  app:
    image: app
";
        let got = apply_pier_networks(yaml, "pier-shop");

        assert!(
            got.contains("    network_mode: host\n  app:"),
            "vpn service was rewritten: {got}"
        );
        assert_eq!(got.matches("      - pier-shop").count(), 1, "{got}");
    }

    /// A service with no project runs on `pier-net` alone — one entry, not the
    /// same network twice.
    #[test]
    fn pier_networks_do_not_duplicate_pier_net() {
        let yaml = "services:
  app:
    image: app
";
        let got = apply_pier_networks(yaml, "pier-net");

        assert_eq!(got.matches("- pier-net").count(), 1, "{got}");
        assert_eq!(got.matches("  pier-net:").count(), 1, "{got}");
    }

    /// The mapping form carries aliases; rewriting must not flatten it into a
    /// list and lose them.
    #[test]
    fn pier_networks_preserve_the_mapping_form_and_aliases() {
        let yaml = "services:
  app:
    image: app
    networks:
      backend:
        aliases:
          - db.internal
networks:
  backend:
    driver: bridge
";
        let got = apply_pier_networks(yaml, "pier-shop");

        assert!(got.contains("          - db.internal"), "{got}");
        assert!(got.contains("      pier-shop:"), "{got}");
        assert!(got.contains("      pier-net:"), "{got}");
        assert!(!got.contains("      - pier-shop"), "form changed: {got}");
    }

    /// Issue #12: the inline empty-map form is still our network, so it must
    /// not survive alongside the canonical entry we append.
    #[test]
    fn pier_networks_handle_the_inline_empty_map_form() {
        let yaml = "services:
  app:
    image: app
    networks:
      pier-net: {}
      other-net:
        aliases:
          - app.internal
networks:
  other-net:
    driver: bridge
";
        let got = apply_pier_networks(yaml, "pier-net");

        // One declaration, not two — the duplicate key is what compose choked on.
        assert_eq!(got.matches("pier-net:").count(), 2, "{got}"); // service + top level
        assert!(!got.contains("pier-net: {}"), "inline form survived: {got}");
        // The operator's own network and its aliases are untouched.
        assert!(got.contains("      other-net:"), "{got}");
        assert!(got.contains("          - app.internal"), "{got}");
    }

    /// Same shape at the top level, where `push_wanted_networks` appends the
    /// canonical `external: true` entry.
    #[test]
    fn pier_networks_handle_the_inline_form_at_top_level() {
        let yaml = "services:
  app:
    image: app
networks:
  pier-net: {}
";
        let got = apply_pier_networks(yaml, "pier-net");

        assert_eq!(got.matches("  pier-net:").count(), 1, "{got}");
        assert!(
            got.contains(
                "  pier-net:
    external: true"
            ),
            "{got}"
        );
        assert!(!got.contains("pier-net: {}"), "{got}");
    }

    /// Regression anchor. `drop_keys` also holds every network the file calls
    /// external, but those are NOT normalised: a stack writing `shared-net: {}`
    /// keeps that network today and must keep it after the fix.
    #[test]
    fn pier_networks_leave_foreign_inline_externals_alone() {
        let yaml = "services:
  app:
    image: app
    networks:
      shared-net: {}
networks:
  shared-net:
    external: true
";
        let got = apply_pier_networks(yaml, "pier-shop");

        assert!(
            got.contains("      shared-net: {}"),
            "foreign inline external was dropped: {got}"
        );
    }

    /// The inline form must not defeat idempotency either.
    #[test]
    fn pier_networks_inline_form_is_idempotent() {
        let yaml = "services:
  app:
    image: app
    networks:
      pier-shop: {}
networks:
  pier-shop: {}
";
        let once = apply_pier_networks(yaml, "pier-shop");
        let twice = apply_pier_networks(&once, "pier-shop");

        assert_eq!(
            once, twice,
            "not idempotent:
{once}
---
{twice}"
        );
        assert!(!once.contains("pier-shop: {}"), "{once}");
    }

    // ─── inject_init_into_services ──────────────────────────────────────

    #[test]
    fn init_is_added_to_every_service_that_does_not_declare_it() {
        let yaml = "services:
  app:
    image: node:22-alpine
  db:
    image: postgres:17
";
        let got = inject_init_into_services(yaml);
        assert_eq!(got.matches("init: true").count(), 2, "{got}");
    }

    /// An explicit `init:` is an operator decision. `false` in particular has to
    /// survive, or the escape hatch is not one.
    #[test]
    fn an_explicit_init_declaration_is_left_alone() {
        let yaml = "services:
  optout:
    image: redis:7-alpine
    init: false
  already:
    image: nginx:alpine
    init: true
";
        let got = inject_init_into_services(yaml);
        assert!(got.contains("init: false"), "operator opt-out lost: {got}");
        assert_eq!(got.matches("init:").count(), 2, "duplicated a key: {got}");
    }

    /// Runs on every deploy over YAML that may already carry the injection.
    #[test]
    fn init_injection_is_idempotent() {
        let yaml = "services:
  app:
    image: node:22-alpine
";
        let once = inject_init_into_services(yaml);
        let twice = inject_init_into_services(&once);
        assert_eq!(
            once, twice,
            "{once}
---
{twice}"
        );
        assert_eq!(twice.matches("init: true").count(), 1, "{twice}");
    }

    /// Nothing to walk — must hand the input back untouched rather than emit a
    /// stray key at the top level.
    #[test]
    fn init_injection_is_a_noop_without_a_services_block() {
        for yaml in [
            "",
            "networks:
  pier-net:
    external: true
",
            "not yaml at all",
        ] {
            assert_eq!(inject_init_into_services(yaml), yaml, "changed {yaml:?}");
        }
    }

    /// The trailing newline is load-bearing: compose files are concatenated and
    /// diffed, and dropping it churns every deploy.
    #[test]
    fn init_injection_preserves_the_trailing_newline() {
        let yaml = "services:
  app:
    image: nginx:alpine
";
        assert!(inject_init_into_services(yaml).ends_with('\n'));
        let no_nl = "services:
  app:
    image: nginx:alpine";
        assert!(!inject_init_into_services(no_nl).ends_with('\n'));
    }

    /// The listing a failed "compose not found" deploy shows the operator:
    /// every compose file in the clone, shallowest first, with `.git` and
    /// friends skipped so vendored copies don't drown the real ones.
    #[test]
    fn compose_candidates_list_repo_files_shallowest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("languagetool")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("docker-compose.yml"), "").unwrap();
        std::fs::write(root.join("languagetool/compose.yaml"), "").unwrap();
        std::fs::write(root.join("README.md"), "").unwrap();
        std::fs::write(root.join(".git/docker-compose.yml"), "").unwrap();
        std::fs::write(root.join("node_modules/pkg/docker-compose.yml"), "").unwrap();

        let found = find_compose_candidates(root);

        assert_eq!(
            found,
            vec!["docker-compose.yml", "languagetool/compose.yaml"]
        );
    }

    /// Bare-bones `port_allocations` schema mirroring migrations 2/10/15/32.
    /// We keep it inline so the test doesn't depend on the full migration
    /// runner — the only invariants `upsert_port_rows` relies on are the
    /// column set and the UNIQUE on `host_port`.
    fn fresh_ports_db() -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE port_allocations (
                 id              TEXT PRIMARY KEY NOT NULL,
                 service_id      TEXT NOT NULL,
                 port_name       TEXT NOT NULL,
                 host_port       INTEGER NOT NULL UNIQUE,
                 container_port  INTEGER NOT NULL,
                 protocol        TEXT NOT NULL DEFAULT 'tcp',
                 is_public       INTEGER NOT NULL DEFAULT 0,
                 public_port     INTEGER,
                 compose_service TEXT,
                 created_at      TEXT NOT NULL DEFAULT (datetime('now'))
             );",
        )
        .unwrap();
        db
    }

    fn dump_ports(
        db: &rusqlite::Connection,
        service_id: &str,
    ) -> Vec<(Option<String>, String, i64, i64)> {
        let mut stmt = db
            .prepare(
                "SELECT compose_service, port_name, host_port, container_port \
                 FROM port_allocations WHERE service_id = ?1 \
                 ORDER BY compose_service, port_name",
            )
            .unwrap();
        stmt.query_map([service_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
    }

    fn svc_with_ports(name: &str, ports: &[(u16, u16)]) -> ComposeService {
        ComposeService {
            name: name.to_string(),
            container_name: String::new(),
            ports: ports.to_vec(),
            protocols: std::collections::HashMap::new(),
        }
    }

    fn insert_orphan(db: &rusqlite::Connection, id: &str, host: u16, container: u16) {
        db.execute(
            "INSERT INTO port_allocations              (id, service_id, port_name, host_port, container_port, is_public, public_port, compose_service)              VALUES (?1, 'svc-web', 'primary', ?2, ?3, 1, ?2, NULL)",
            rusqlite::params![id, host as i64, container as i64],
        )
        .unwrap();
    }

    /// Issue #13: a legacy row tagged NULL on a multi-service stack matches no
    /// service, so its published binding vanishes. Re-tag it to the service
    /// that declares the port.
    #[test]
    fn orphan_port_row_is_retagged_to_the_only_declaring_service() {
        let db = fresh_ports_db();
        insert_orphan(&db, "p1", 3050, 8080);

        backfill_orphan_port_rows(
            &db,
            "svc-web",
            &[
                svc_with_ports("app", &[(3050, 8080)]),
                svc_with_ports("db", &[(5432, 5432)]),
            ],
        );

        let rows = dump_ports(&db, "svc-web");
        assert_eq!(rows[0].0.as_deref(), Some("app"), "{rows:?}");
    }

    /// The operator's public/private state lives on the orphaned row. Re-tagging
    /// must carry it over — that state being replaced by a fresh default row is
    /// what unpublished the port in the first place.
    #[test]
    fn retagging_an_orphan_preserves_its_public_state() {
        let db = fresh_ports_db();
        insert_orphan(&db, "p1", 3050, 8080);

        backfill_orphan_port_rows(&db, "svc-web", &[svc_with_ports("app", &[(3050, 8080)])]);

        let (is_public, public_port): (i64, Option<i64>) = db
            .query_row(
                "SELECT is_public, public_port FROM port_allocations WHERE id = 'p1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(is_public, 1, "public flag lost");
        assert_eq!(public_port, Some(3050), "public port lost");
    }

    /// Ambiguity must not be resolved by guessing: publishing a host port on
    /// the wrong container is worse than leaving the row orphaned.
    #[test]
    fn ambiguous_orphan_port_row_is_left_untagged() {
        let db = fresh_ports_db();
        insert_orphan(&db, "p1", 3050, 8080);

        backfill_orphan_port_rows(
            &db,
            "svc-web",
            &[
                svc_with_ports("app", &[(3052, 8080)]),
                svc_with_ports("clone", &[(3051, 8080)]),
            ],
        );

        let rows = dump_ports(&db, "svc-web");
        assert_eq!(rows[0].0, None, "guessed an owner: {rows:?}");
    }

    /// A second service on the same container port joins a one-service stack:
    /// the published host port says whose the stored row is.
    #[test]
    fn orphan_port_row_goes_to_the_service_with_its_host_port() {
        let db = fresh_ports_db();
        insert_orphan(&db, "p1", 18080, 80);
        let two = [
            svc_with_ports("admin", &[(18081, 80)]),
            svc_with_ports("web", &[(18080, 80)]),
        ];
        backfill_orphan_port_rows(&db, "svc-web", &two);
        assert_eq!(
            dump_ports(&db, "svc-web")[0].0.as_deref(),
            Some("web"),
            "the row must follow its host port"
        );
    }

    /// The written stack file names only the ports Pier published, so the one
    /// service it shows for a port may already have a row of its own.
    #[test]
    fn orphan_port_row_is_not_given_to_a_service_that_has_one() {
        let db = fresh_ports_db();
        db.execute(
            "INSERT INTO port_allocations
             (id, service_id, port_name, host_port, container_port, compose_service)
             VALUES ('p0', 'svc-web', 'primary', 18081, 80, 'admin')",
            [],
        )
        .unwrap();
        insert_orphan(&db, "p1", 18080, 80);
        backfill_orphan_port_rows(&db, "svc-web", &[svc_with_ports("admin", &[(18081, 80)])]);
        let rows = dump_ports(&db, "svc-web");
        assert!(
            rows.contains(&(None, "primary".into(), 18080, 80)),
            "{rows:?}"
        );
    }

    /// No service declares the port — nothing to attach it to, and inventing
    /// one would publish it on an unrelated container.
    #[test]
    fn orphan_port_row_with_no_declaring_service_is_left_untagged() {
        let db = fresh_ports_db();
        insert_orphan(&db, "p1", 3050, 8080);

        backfill_orphan_port_rows(&db, "svc-web", &[svc_with_ports("db", &[(5432, 5432)])]);

        let rows = dump_ports(&db, "svc-web");
        assert_eq!(rows[0].0, None, "{rows:?}");
    }

    fn db_with_domain(rows: &[(&str, u16, u16, Option<&str>)]) -> rusqlite::Connection {
        let db = fresh_ports_db();
        db.execute_batch(
            "CREATE TABLE domains (service_id TEXT, compose_service TEXT);
             INSERT INTO domains VALUES ('svc-web', 'web');",
        )
        .unwrap();
        for (name, host, container, service) in rows {
            db.execute(
                "INSERT INTO port_allocations
                 (id, service_id, port_name, host_port, container_port, is_public, compose_service)
                 VALUES (?2, 'svc-web', ?1, ?2, ?3, 1, ?4)",
                rusqlite::params![name, host, container, service],
            )
            .unwrap();
        }
        db
    }

    fn domain_service(db: &rusqlite::Connection) -> String {
        db.query_row("SELECT compose_service FROM domains", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn renamed_service_keeps_its_port_and_domains() {
        let db = db_with_domain(&[
            ("primary", 10000, 80, Some("web")),
            ("primary", 5432, 5432, Some("db")),
        ]);
        let services = [
            svc_with_ports("app", &[(10000, 80)]),
            svc_with_ports("db", &[(5432, 5432)]),
        ];
        super::retag_renamed_services(&db, "svc-web", &services);
        let rows = dump_ports(&db, "svc-web");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0.as_deref(), Some("app"), "{rows:?}");
        assert_eq!(rows[1].0.as_deref(), Some("db"), "{rows:?}");
        assert_eq!(domain_service(&db), "app");
    }

    /// A single service stores its row without a name, or the next upsert
    /// would try to add a second row for the same host port.
    #[test]
    fn stack_reduced_to_one_service_stores_an_unnamed_row() {
        for name in ["web", "app"] {
            let db = db_with_domain(&[
                ("primary", 10000, 80, Some("web")),
                ("primary", 6379, 6379, Some("redis")),
            ]);
            super::retag_renamed_services(&db, "svc-web", &[svc_with_ports(name, &[(10000, 80)])]);
            let rows = dump_ports(&db, "svc-web");
            assert_eq!(rows[0], (None, "primary".into(), 10000, 80), "{rows:?}");
            assert_eq!(rows[1].0.as_deref(), Some("redis"), "{rows:?}");
            assert_eq!(domain_service(&db), name);
        }
    }

    /// Removing a service is not renaming it: its port and domain must not land
    /// on a service that was there all along.
    #[test]
    fn removed_service_does_not_hand_its_domain_to_another() {
        let rows = [
            ("primary", 18081, 80, Some("web")),
            ("primary", 18080, 80, Some("admin")),
        ];
        let kept = svc_with_ports("admin", &[(18080, 80)]);
        let other = svc_with_ports("db", &[(5432, 5432)]);
        for services in [
            vec![kept],
            vec![svc_with_ports("admin", &[(18080, 80)]), other],
        ] {
            let db = db_with_domain(&rows);
            super::retag_renamed_services(&db, "svc-web", &services);
            assert_eq!(domain_service(&db), "web");
            let tag = (services.len() > 1).then(|| "admin".to_string());
            let rows = dump_ports(&db, "svc-web");
            assert!(
                rows.contains(&(tag, "primary".into(), 18080, 80)),
                "{rows:?}"
            );
            assert!(
                rows.contains(&(Some("web".into()), "primary".into(), 18081, 80)),
                "{rows:?}"
            );
        }
    }

    /// One service renamed and another removed in the same commit: the host
    /// port tells which one was renamed.
    #[test]
    fn host_port_tells_a_renamed_service_from_a_removed_one() {
        let db = db_with_domain(&[
            ("primary", 18081, 80, Some("admin")),
            ("primary", 18080, 80, Some("web")),
        ]);
        super::retag_renamed_services(&db, "svc-web", &[svc_with_ports("site", &[(18080, 80)])]);
        assert_eq!(domain_service(&db), "site");
        let rows = dump_ports(&db, "svc-web");
        assert_eq!(rows[0], (None, "primary".into(), 18080, 80), "{rows:?}");
        assert_eq!(rows[1].0.as_deref(), Some("admin"), "{rows:?}");
    }

    #[test]
    fn port_of_a_gone_service_does_not_move_when_the_owner_is_unclear() {
        let two = [
            svc_with_ports("a", &[(10002, 80)]),
            svc_with_ports("b", &[(10001, 80)]),
        ];
        let db = db_with_domain(&[("primary", 10000, 80, Some("web"))]);
        super::retag_renamed_services(&db, "svc-web", &two);
        assert_eq!(dump_ports(&db, "svc-web")[0].0.as_deref(), Some("web"));
        assert_eq!(domain_service(&db), "web");
        // `b` has its own row for the port, so `a` is the renamed one.
        let db = db_with_domain(&[
            ("primary", 10000, 80, Some("web")),
            ("primary", 10001, 80, Some("b")),
        ]);
        super::retag_renamed_services(&db, "svc-web", &two);
        assert_eq!(domain_service(&db), "a");
    }

    /// Rows that already name their service are none of this function's
    /// business — it only ever touches NULL ones.
    #[test]
    fn backfill_leaves_already_tagged_rows_alone() {
        let db = fresh_ports_db();
        db.execute(
            "INSERT INTO port_allocations              (id, service_id, port_name, host_port, container_port, compose_service)              VALUES ('p1', 'svc-web', 'primary', 3050, 8080, 'db')",
            [],
        )
        .unwrap();

        backfill_orphan_port_rows(&db, "svc-web", &[svc_with_ports("app", &[(3050, 8080)])]);

        let rows = dump_ports(&db, "svc-web");
        assert_eq!(rows[0].0.as_deref(), Some("db"), "retagged a tagged row");
    }

    /// The actual #13 failure, end to end: without the re-tag, the upsert keys
    /// on (service_id, port_name, compose_service), misses the untagged row and
    /// inserts a second one at the default. inject then emits THAT row, so the
    /// port comes back bound to 127.0.0.1 instead of 0.0.0.0 — the service is
    /// reachable from the host and nowhere else.
    #[test]
    fn retag_then_upsert_keeps_one_row_and_stays_public() {
        let db = fresh_ports_db();
        insert_orphan(&db, "p1", 3050, 8080);
        let services = [
            svc_with_ports("app", &[(3050, 8080)]),
            svc_with_ports("db", &[(5432, 5432)]),
        ];

        // Order matters: re-tag first, then upsert, exactly as
        // update_ports_from_compose does it.
        backfill_orphan_port_rows(&db, "svc-web", &services);
        upsert_port_rows(
            &db,
            "svc-web",
            &[
                (Some("app".into()), "primary".into(), 3050, 8080),
                (Some("db".into()), "primary".into(), 5432, 5432),
            ],
            &[],
        );

        let rows = dump_ports(&db, "svc-web");
        assert_eq!(rows.len(), 2, "a duplicate row was inserted: {rows:?}");

        let (is_public, public_port): (i64, Option<i64>) = db
            .query_row(
                "SELECT is_public, public_port FROM port_allocations                  WHERE service_id = 'svc-web' AND container_port = 8080",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(is_public, 1, "port was silently unpublished");
        assert_eq!(public_port, Some(3050));
    }

    /// Without the re-tag the same sequence produces the outage, so the test
    /// above is pinning a real behaviour change rather than a tautology.
    #[test]
    fn without_retag_the_upsert_shadows_the_orphan() {
        let db = fresh_ports_db();
        insert_orphan(&db, "p1", 3050, 8080);

        upsert_port_rows(
            &db,
            "svc-web",
            &[(Some("app".into()), "primary".into(), 3051, 8080)],
            &[],
        );

        let rows = dump_ports(&db, "svc-web");
        assert_eq!(rows.len(), 2, "expected the shadowing row: {rows:?}");
        let tagged_public: i64 = db
            .query_row(
                "SELECT is_public FROM port_allocations                  WHERE service_id = 'svc-web' AND compose_service = 'app'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tagged_public, 0, "the shadowing row is the private default");
    }

    #[test]
    fn upsert_port_rows_keeps_distinct_compose_services_under_same_port_name() {
        // Regression: two compose services both have port_name="primary" for
        // their first port; the buggy SELECT keyed only on
        // (service_id, port_name) and let max-bot overwrite api's row.
        let db = fresh_ports_db();
        let flat = vec![
            (
                Some("api".to_string()),
                "primary".to_string(),
                3050u16,
                3050u16,
            ),
            (
                Some("max-bot".to_string()),
                "primary".to_string(),
                3054u16,
                3054u16,
            ),
        ];

        upsert_port_rows(&db, "svc-flowfin", &flat, &[]);

        let rows = dump_ports(&db, "svc-flowfin");
        assert_eq!(
            rows.len(),
            2,
            "both compose services must keep their own row: {rows:?}"
        );
        assert_eq!(rows[0], (Some("api".into()), "primary".into(), 3050, 3050));
        assert_eq!(
            rows[1],
            (Some("max-bot".into()), "primary".into(), 3054, 3054)
        );
    }

    #[test]
    fn upsert_port_rows_handles_n_ports_per_service_across_multi_service_compose() {
        // svc-A has 2 ports, svc-B has 3 ports — verifies the fix scales to
        // any N because port_name is unique within a compose service and
        // compose_service disambiguates across services.
        let db = fresh_ports_db();
        let flat = vec![
            (
                Some("svc-A".to_string()),
                "primary".to_string(),
                3050u16,
                3050u16,
            ),
            (
                Some("svc-A".to_string()),
                "port-1".to_string(),
                9090u16,
                9090u16,
            ),
            (
                Some("svc-B".to_string()),
                "primary".to_string(),
                3054u16,
                3054u16,
            ),
            (
                Some("svc-B".to_string()),
                "port-1".to_string(),
                4001u16,
                4001u16,
            ),
            (
                Some("svc-B".to_string()),
                "port-2".to_string(),
                4002u16,
                4002u16,
            ),
        ];

        upsert_port_rows(&db, "svc-multi", &flat, &[]);

        let rows = dump_ports(&db, "svc-multi");
        assert_eq!(
            rows.len(),
            5,
            "all 5 (compose_service, port_name) slots must persist: {rows:?}"
        );
        assert_eq!(rows[0], (Some("svc-A".into()), "port-1".into(), 9090, 9090));
        assert_eq!(
            rows[1],
            (Some("svc-A".into()), "primary".into(), 3050, 3050)
        );
        assert_eq!(rows[2], (Some("svc-B".into()), "port-1".into(), 4001, 4001));
        assert_eq!(rows[3], (Some("svc-B".into()), "port-2".into(), 4002, 4002));
        assert_eq!(
            rows[4],
            (Some("svc-B".into()), "primary".into(), 3054, 3054)
        );
    }

    #[test]
    fn upsert_port_rows_self_heals_existing_broken_row() {
        // Pre-fix DB state: only max-bot survived (its row overwrote api).
        // After the fix, a redeploy must INSERT the missing api row and
        // UPDATE the existing max-bot row in place — no UNIQUE collision on
        // host_port (3050 is free, 3054 stays on its row via UPDATE).
        let db = fresh_ports_db();
        db.execute(
            "INSERT INTO port_allocations \
             (id, service_id, port_name, host_port, container_port, compose_service) \
             VALUES ('old', 'svc-flowfin', 'primary', 3054, 3054, 'max-bot')",
            [],
        )
        .unwrap();

        let flat = vec![
            (
                Some("api".to_string()),
                "primary".to_string(),
                3050u16,
                3050u16,
            ),
            (
                Some("max-bot".to_string()),
                "primary".to_string(),
                3054u16,
                3054u16,
            ),
        ];

        upsert_port_rows(&db, "svc-flowfin", &flat, &[]);

        let rows = dump_ports(&db, "svc-flowfin");
        assert_eq!(
            rows.len(),
            2,
            "redeploy must heal the missing api row: {rows:?}"
        );
        assert_eq!(rows[0], (Some("api".into()), "primary".into(), 3050, 3050));
        assert_eq!(
            rows[1],
            (Some("max-bot".into()), "primary".into(), 3054, 3054)
        );
    }

    #[test]
    fn upsert_port_rows_handles_single_service_null_compose() {
        // Single-service composes store compose_service = NULL. The
        // COALESCE(..., '') matching must treat NULL = NULL as equal so
        // repeated redeploys UPDATE the same row instead of trying to
        // INSERT a duplicate (which would trip the UNIQUE on host_port).
        let db = fresh_ports_db();
        let flat = vec![(None, "primary".to_string(), 8080u16, 8080u16)];

        upsert_port_rows(&db, "svc-single", &flat, &[]);
        upsert_port_rows(&db, "svc-single", &flat, &[]);

        let rows = dump_ports(&db, "svc-single");
        assert_eq!(
            rows.len(),
            1,
            "second call must UPDATE, not INSERT: {rows:?}"
        );
        assert_eq!(rows[0], (None, "primary".into(), 8080, 8080));
    }

    #[test]
    fn upsert_port_rows_preserves_is_public_across_redeploy() {
        // The whole reason this code is a UPSERT (not DELETE+INSERT) is to
        // keep the operator's is_public/public_port toggles across redeploys.
        // Verify the UPDATE branch leaves them untouched.
        let db = fresh_ports_db();
        let flat = vec![(
            Some("api".to_string()),
            "primary".to_string(),
            3050u16,
            3050u16,
        )];

        upsert_port_rows(&db, "svc-x", &flat, &[]);

        // Operator flips is_public + assigns a public_port via the UI.
        db.execute(
            "UPDATE port_allocations \
             SET is_public = 1, public_port = 9999 \
             WHERE service_id = 'svc-x' AND port_name = 'primary'",
            [],
        )
        .unwrap();

        // Redeploy with the same compose declaration.
        upsert_port_rows(&db, "svc-x", &flat, &[]);

        let (is_public, public_port): (i64, Option<i64>) = db
            .query_row(
                "SELECT is_public, public_port FROM port_allocations \
                 WHERE service_id = 'svc-x' AND port_name = 'primary'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(is_public, 1, "is_public toggle must survive redeploy");
        assert_eq!(public_port, Some(9999), "public_port must survive redeploy");
    }

    fn hosts() -> Vec<(String, String)> {
        vec![
            ("vps1.mesh".into(), "10.42.0.1".into()),
            ("vps2.mesh".into(), "10.42.0.2".into()),
        ]
    }

    #[test]
    fn mesh_hosts_inject_into_service_without_extra_hosts() {
        let yaml = "services:\n  backend:\n    image: foo:bar\n";
        let out = inject_mesh_extra_hosts_into_services(yaml, &hosts());
        assert!(out.contains("extra_hosts:"));
        assert!(out.contains(r#"- "vps1.mesh:10.42.0.1""#));
        assert!(out.contains(r#"- "vps2.mesh:10.42.0.2""#));
        assert_eq!(out.matches("extra_hosts:").count(), 1);
    }

    #[test]
    fn mesh_hosts_skip_service_with_user_extra_hosts() {
        // The operator put their own extra_hosts in — don't clobber it.
        // They miss out on mesh-DNS for this service; that's the trade.
        let yaml =
            "services:\n  backend:\n    image: foo:bar\n    extra_hosts:\n      - \"db:1.2.3.4\"\n";
        let out = inject_mesh_extra_hosts_into_services(yaml, &hosts());
        assert!(out.contains("db:1.2.3.4"));
        assert_eq!(out.matches("extra_hosts:").count(), 1);
        assert!(!out.contains("vps1.mesh"));
    }

    #[test]
    fn mesh_hosts_inject_into_every_service_in_multi_service_compose() {
        let yaml = "services:\n  backend:\n    image: foo:bar\n  worker:\n    image: baz:qux\n";
        let out = inject_mesh_extra_hosts_into_services(yaml, &hosts());
        assert_eq!(out.matches("extra_hosts:").count(), 2);
        assert_eq!(out.matches("vps1.mesh:10.42.0.1").count(), 2);
    }

    #[test]
    fn mesh_hosts_noop_on_empty_list() {
        // When mesh is disabled or has no active peers, the helper hands
        // us an empty slice and the YAML must round-trip unchanged.
        let yaml = "services:\n  backend:\n    image: foo:bar\n";
        let out = inject_mesh_extra_hosts_into_services(yaml, &[]);
        assert_eq!(out, yaml);
    }

    #[test]
    fn mesh_hosts_noop_without_services_block() {
        let yaml = "version: '3'\nnetworks:\n  pier-net:\n    external: true\n";
        let out = inject_mesh_extra_hosts_into_services(yaml, &hosts());
        assert!(!out.contains("extra_hosts:"));
    }

    #[test]
    fn mesh_hosts_does_not_leak_into_top_level_networks() {
        let yaml = "services:\n  backend:\n    image: foo:bar\nnetworks:\n  pier-net:\n    external: true\n";
        let out = inject_mesh_extra_hosts_into_services(yaml, &hosts());
        let extra_pos = out.find("extra_hosts:").expect("must inject");
        let networks_pos = out
            .find("\nnetworks:")
            .expect("must preserve top-level networks");
        assert!(extra_pos < networks_pos);
        assert_eq!(out.matches("extra_hosts:").count(), 1);
    }

    #[test]
    fn normalize_lowercases_and_replaces_spaces() {
        assert_eq!(normalize_mesh_hostname("VPS 1 Master"), "vps-1-master.mesh");
    }

    #[test]
    fn normalize_keeps_dots_and_dashes() {
        assert_eq!(
            normalize_mesh_hostname("vps1.master-eu"),
            "vps1.master-eu.mesh"
        );
    }

    #[test]
    fn normalize_collapses_punctuation_runs() {
        // `__` and `&` both unmap to `-`; consecutive disallowed chars
        // collapse so we don't end up with `vps---1.mesh`.
        assert_eq!(normalize_mesh_hostname("vps__&1"), "vps-1.mesh");
    }

    #[test]
    fn normalize_strips_trailing_punctuation() {
        assert_eq!(normalize_mesh_hostname("vps1!!!"), "vps1.mesh");
    }

    #[test]
    fn normalize_falls_back_when_input_is_all_garbage() {
        // All disallowed chars → empty → fall back to "peer.mesh" so
        // we never emit a malformed `extra_hosts: - ":10.42.0.1"`.
        assert_eq!(normalize_mesh_hostname("!!!"), "peer.mesh");
    }

    #[test]
    fn inject_env_file_adds_to_service_without_it() {
        let yaml = "services:\n  backend:\n    image: foo:bar\n";
        let out = inject_env_file_into_services(yaml);
        assert!(out.contains("env_file:"));
        assert!(out.contains("- .env"));
        assert!(out.contains("image: foo:bar"));
    }

    #[test]
    fn inject_env_file_skips_service_with_existing_env_file() {
        let yaml = "services:\n  backend:\n    image: foo:bar\n    env_file:\n      - custom.env\n";
        let out = inject_env_file_into_services(yaml);
        assert!(out.contains("custom.env"));
        // Only one env_file: line should remain — the user's.
        assert_eq!(out.matches("env_file:").count(), 1);
        assert!(!out.contains("- .env"));
    }

    #[test]
    fn inject_env_file_handles_multi_service_compose() {
        let yaml = "services:\n  backend:\n    image: foo:bar\n  worker:\n    image: baz:qux\n";
        let out = inject_env_file_into_services(yaml);
        assert_eq!(out.matches("env_file:").count(), 2);
        assert_eq!(out.matches("- .env").count(), 2);
    }

    #[test]
    fn inject_env_file_preserves_environment_section() {
        let yaml = "services:\n  backend:\n    image: foo:bar\n    environment:\n      - NODE_ENV=production\n      - DB_HOST=${DB_HOST}\n";
        let out = inject_env_file_into_services(yaml);
        assert!(out.contains("environment:"));
        assert!(out.contains("NODE_ENV=production"));
        assert!(out.contains("DB_HOST=${DB_HOST}"));
        assert!(out.contains("env_file:"));
        assert!(out.contains("- .env"));
    }

    #[test]
    fn inject_env_file_handles_4_space_indent() {
        let yaml = "services:\n    backend:\n        image: foo:bar\n";
        let out = inject_env_file_into_services(yaml);
        // env_file should be at the same prop indent (8 spaces) as image:.
        assert!(out.contains("        env_file:"));
        assert!(out.contains("        - .env"));
    }

    #[test]
    fn inject_env_file_does_not_leak_into_top_level_networks() {
        let yaml = "services:\n  backend:\n    image: foo:bar\nnetworks:\n  pier-net:\n    external: true\n";
        let out = inject_env_file_into_services(yaml);
        // env_file inserted *inside* backend, not under networks:
        let env_file_pos = out.find("env_file:").expect("env_file should be present");
        let networks_pos = out
            .find("\nnetworks:")
            .expect("networks: should be present");
        assert!(env_file_pos < networks_pos);
        assert_eq!(out.matches("env_file:").count(), 1);
    }

    #[test]
    fn inject_env_file_noop_without_services_block() {
        let yaml = "version: '3'\nnetworks:\n  pier-net:\n    external: true\n";
        let out = inject_env_file_into_services(yaml);
        assert!(!out.contains("env_file:"));
    }

    #[test]
    fn plaintext_json_renders_as_env_lines() {
        let json = r#"{"S3_RU_ENDPOINT":"https://s3.example.com","KEY":"VAL"}"#;
        let out = env_json_to_env_content(Some(json));
        assert!(out.contains("S3_RU_ENDPOINT=https://s3.example.com"));
        assert!(out.contains("KEY=VAL"));
        assert!(!out.contains("ENC:"));
    }

    #[test]
    fn encrypted_json_round_trips_to_env_lines() {
        let json = r#"{"S3_RU_ENDPOINT":"https://s3.example.com","KEY":"VAL"}"#;
        let encrypted = encrypt_env_json(json);
        let out = env_json_to_env_content(Some(&encrypted));
        assert!(out.contains("S3_RU_ENDPOINT=https://s3.example.com"));
        assert!(out.contains("KEY=VAL"));
    }

    #[test]
    fn null_or_empty_yields_empty_content() {
        assert!(env_json_to_env_content(None).is_empty());
        assert!(env_json_to_env_content(Some("")).is_empty());
        assert!(env_json_to_env_content(Some("null")).is_empty());
    }

    #[test]
    fn corrupted_ciphertext_yields_empty_not_panic() {
        let out = env_json_to_env_content(Some("ENC:notbase64:alsonotbase64"));
        assert!(out.is_empty());
    }

    // ─── inject_ports_into_yaml: idempotence + dedup ────────────────────

    fn row(cs: Option<&str>, cp: u16, is_public: bool, pp: Option<u16>) -> PortRow {
        (
            cs.map(String::from),
            cp,
            is_public,
            cp,
            pp,
            "tcp".to_string(),
        )
    }

    /// A UDP row keeps its protocol through the rewrite; TCP rows render
    /// exactly as before (no suffix), so existing services are unaffected.
    #[test]
    fn inject_ports_keeps_udp_and_leaves_tcp_unchanged() {
        let yaml = "services:\n  amneziawg:\n    image: wg:15\n";
        let rows: Vec<PortRow> = vec![
            (None, 51820, true, 51820, Some(51820), "udp".to_string()),
            (None, 51821, false, 51821, None, "tcp".to_string()),
        ];
        let out = inject_ports_into_yaml(yaml, &rows);
        assert!(out.contains("- \"0.0.0.0:51820:51820/udp\""), "{out}");
        assert!(out.contains("- \"127.0.0.1:51821:51821\"\n"), "{out}");
        assert_eq!(inject_ports_into_yaml(&out, &rows), out, "idempotent");
    }

    /// `both` publishes one port number on TCP and UDP (DNS, TURN): two
    /// compose lines from one row, and never a literal `/both`.
    #[test]
    fn inject_ports_both_emits_tcp_and_udp_lines() {
        let yaml = "services:\n  turn:\n    image: coturn:4\n";
        let rows: Vec<PortRow> = vec![(None, 3478, true, 3478, Some(3478), "both".to_string())];
        let out = inject_ports_into_yaml(yaml, &rows);
        assert!(out.contains("- \"0.0.0.0:3478:3478\"\n"), "{out}");
        assert!(out.contains("- \"0.0.0.0:3478:3478/udp\""), "{out}");
        assert!(!out.contains("both"), "{out}");
        assert_eq!(inject_ports_into_yaml(&out, &rows), out, "idempotent");
    }

    /// `/udp` only → udp, `/tcp` + `/udp` on one container port → both,
    /// anything else → tcp. The port list itself is parsed exactly as before.
    #[test]
    fn parse_compose_services_reads_port_protocols() {
        let yaml = "services:\n  turn:\n    image: coturn:4\n    ports:\n      - \"3478:3478\"\n      - \"3478:3478/udp\"\n      - \"5349:5349/udp\"\n      - \"8080:8080\"\n      - \"53:53/tcp\"\n";
        let svcs = super::parse_compose_services(yaml, &std::collections::HashMap::new());
        let s = &svcs[0];
        assert_eq!(s.ports.len(), 5, "{:?}", s.ports);
        assert_eq!(s.protocol_of(3478), "both");
        assert_eq!(s.protocol_of(5349), "udp");
        assert_eq!(s.protocol_of(8080), "tcp");
        assert_eq!(s.protocol_of(53), "tcp");
    }

    fn proto_of(db: &rusqlite::Connection, service_id: &str, port_name: &str) -> String {
        db.query_row(
            "SELECT protocol FROM port_allocations WHERE service_id = ?1 AND port_name = ?2",
            rusqlite::params![service_id, port_name],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// New rows take the declared protocol; an unsuffixed line never
    /// overwrites an existing protocol (UI choice); an explicit `/udp`
    /// heals a row that older versions stored as tcp.
    #[test]
    fn upsert_port_rows_records_protocol_without_touching_tcp_rows() {
        let db = fresh_ports_db();
        let flat = vec![
            (None, "primary".to_string(), 3478u16, 3478u16),
            (None, "port-1".to_string(), 8080u16, 8080u16),
        ];
        upsert_port_rows(&db, "svc-p", &flat, &["both", "tcp"]);
        assert_eq!(proto_of(&db, "svc-p", "primary"), "both");
        assert_eq!(proto_of(&db, "svc-p", "port-1"), "tcp");

        // Operator switched port-1 to udp in the UI; a compose line without a
        // suffix must not undo that.
        db.execute(
            "UPDATE port_allocations SET protocol = 'udp' WHERE port_name = 'port-1'",
            [],
        )
        .unwrap();
        upsert_port_rows(&db, "svc-p", &flat, &["tcp", "tcp"]);
        assert_eq!(proto_of(&db, "svc-p", "primary"), "both");
        assert_eq!(proto_of(&db, "svc-p", "port-1"), "udp");

        // A row stored as tcp by an older version heals once the compose says /udp.
        db.execute(
            "UPDATE port_allocations SET protocol = 'tcp' WHERE port_name = 'primary'",
            [],
        )
        .unwrap();
        upsert_port_rows(&db, "svc-p", &flat, &["udp", "tcp"]);
        assert_eq!(proto_of(&db, "svc-p", "primary"), "udp");
    }

    #[test]
    fn inject_ports_idempotent_across_repeated_calls() {
        // Calling inject twice in a row must produce the same YAML — a single
        // `ports:` block per service, no dual-block hazard. Regression for
        // the mqtt-server scenario where operator-authored ports + Pier-
        // injected ports doubled up after the b84aa79 sync.
        let yaml = "\
services:
  api:
    image: api:latest
";
        let rows = vec![row(Some("api"), 3050, true, Some(3050))];
        let once = inject_ports_into_yaml(yaml, &rows);
        let twice = inject_ports_into_yaml(&once, &rows);
        assert_eq!(once, twice, "second inject must be a no-op");
        assert_eq!(
            once.matches("ports:").count(),
            1,
            "must have exactly one ports: block, got: {once}"
        );
        assert!(once.contains("- \"0.0.0.0:3050:3050\""), "yaml = {once}");
    }

    #[test]
    fn inject_ports_replaces_operator_authored_block() {
        // Operator wrote `ports: - "3050:3050"` in their compose. Pier's
        // toggle says "go public on 0.0.0.0:3050". After inject the
        // operator-authored block must be GONE and replaced with the new
        // canonical form, NOT appended.
        let yaml = "\
services:
  api:
    image: api:latest
    ports:
      - \"3050:3050\"
    environment:
      - FOO=bar
";
        let rows = vec![row(Some("api"), 3050, true, Some(3050))];
        let out = inject_ports_into_yaml(yaml, &rows);
        assert_eq!(
            out.matches("ports:").count(),
            1,
            "exactly one ports: block expected, got: {out}"
        );
        assert!(out.contains("- \"0.0.0.0:3050:3050\""), "yaml = {out}");
        assert!(
            !out.contains("- \"3050:3050\""),
            "old operator block must be gone, yaml = {out}"
        );
        assert!(
            out.contains("FOO=bar"),
            "sibling environment block must be preserved, yaml = {out}"
        );
    }

    #[test]
    fn inject_ports_writes_one_mapping_per_container_port() {
        // db-postgresql had `primary` 10000->5432 and `port-1` 5432->5432.
        // Writing both made the next deploy parse two rows again, and going
        // public bound 0.0.0.0:5432 twice ("address already in use").
        let yaml = "\
services:
  db:
    image: postgres:17
";
        let rows: Vec<PortRow> = vec![
            (None, 5432, false, 10000, None, "tcp".to_string()),
            (None, 5432, false, 5432, None, "tcp".to_string()),
        ];
        let out = inject_ports_into_yaml(yaml, &rows);
        assert!(out.contains("- \"127.0.0.1:10000:5432\""), "yaml = {out}");
        assert!(!out.contains("127.0.0.1:5432:5432"), "yaml = {out}");

        let rows: Vec<PortRow> = vec![
            (None, 5432, true, 10000, Some(5432), "tcp".to_string()),
            (None, 5432, true, 5432, Some(5432), "tcp".to_string()),
        ];
        let out = inject_ports_into_yaml(yaml, &rows);
        assert_eq!(out.matches("0.0.0.0:5432:5432").count(), 1, "yaml = {out}");
    }

    #[test]
    fn inject_ports_binds_loopback_when_going_private() {
        // is_public=false → the host binding drops to loopback rather than
        // disappearing. The Ports card labels such a row "Local 127.0.0.1:…"
        // and the catalog emitter has always written exactly this line, so an
        // operator can reach the service from the host either way.
        let yaml = "\
services:
  api:
    image: api:latest
    ports:
      - \"0.0.0.0:3050:3050\"
";
        let rows = vec![row(Some("api"), 3050, false, None)];
        let out = inject_ports_into_yaml(yaml, &rows);
        assert!(
            out.contains("- \"127.0.0.1:3050:3050\""),
            "private mode must bind loopback, yaml = {out}"
        );
        assert!(
            !out.contains("0.0.0.0"),
            "private mode must not stay published to the world, yaml = {out}"
        );
        assert_eq!(out.matches("ports:").count(), 1, "{out}");
    }

    #[test]
    fn inject_ports_preserves_other_service_blocks() {
        // Multi-service compose: inject must only touch the service it has
        // rows for. Sibling service's ports block (if any) untouched.
        let yaml = "\
services:
  api:
    image: api:latest
  worker:
    image: worker:latest
    ports:
      - \"5000:5000\"
";
        let rows = vec![row(Some("api"), 3050, true, Some(3050))];
        let out = inject_ports_into_yaml(yaml, &rows);
        // worker's ports block must survive unchanged
        assert!(
            out.contains("- \"5000:5000\""),
            "worker ports must be preserved, yaml = {out}"
        );
        // api gets its new block
        assert!(
            out.contains("- \"0.0.0.0:3050:3050\""),
            "api must have new public ports block, yaml = {out}"
        );
    }

    #[test]
    fn inject_ports_handles_multi_service_with_mixed_public_private() {
        // flowfin-style: api public, max-bot private. Each service gets the
        // one binding its own row calls for:
        // - api     -> 0.0.0.0:3050:3050    (published to the world)
        // - max-bot -> 127.0.0.1:3054:3054  (host only)
        let yaml = "\
services:
  api:
    image: api:latest
  max-bot:
    image: bot:latest
";
        let rows = vec![
            row(Some("api"), 3050, true, Some(3050)),
            row(Some("max-bot"), 3054, false, None),
        ];
        let out = inject_ports_into_yaml(yaml, &rows);
        assert_eq!(
            out.matches("ports:").count(),
            2,
            "each service gets its own ports block, yaml = {out}"
        );
        assert!(out.contains("- \"0.0.0.0:3050:3050\""), "{out}");
        assert!(out.contains("- \"127.0.0.1:3054:3054\""), "{out}");
        assert!(
            !out.contains("0.0.0.0:3054"),
            "the private service must not be published, yaml = {out}"
        );
    }

    // ─── inject_pier_labels: map / list / absent + idempotency ──────────

    const SID: &str = "svc-123";
    const CID: &str = "docker-compose";

    #[test]
    fn labels_added_when_absent() {
        let yaml = "services:\n  web:\n    image: nginx\n";
        let out = inject_pier_labels(yaml, SID, CID);
        assert_eq!(out.matches("labels:").count(), 1);
        assert!(out.contains("      pier.service.id: \"svc-123\""));
        assert!(out.contains("      pier.catalog.id: \"docker-compose\""));
        assert!(out.contains("    image: nginx"));
    }

    #[test]
    fn labels_appended_into_existing_map() {
        let yaml = "services:\n  web:\n    image: nginx\n    labels:\n      foo: bar\n";
        let out = inject_pier_labels(yaml, SID, CID);
        // User's key survives, pier keys added, only one labels: block.
        assert_eq!(out.matches("labels:").count(), 1);
        assert!(out.contains("foo: bar"));
        assert!(out.contains("pier.service.id: \"svc-123\""));
        assert!(out.contains("pier.catalog.id: \"docker-compose\""));
        // Map form, not list form.
        assert!(!out.contains("- \"pier.service.id="));
    }

    #[test]
    fn labels_appended_into_existing_list() {
        let yaml = "services:\n  web:\n    image: nginx\n    labels:\n      - \"a=b\"\n";
        let out = inject_pier_labels(yaml, SID, CID);
        assert_eq!(out.matches("labels:").count(), 1);
        assert!(out.contains("- \"a=b\""));
        assert!(out.contains("- \"pier.service.id=svc-123\""));
        assert!(out.contains("- \"pier.catalog.id=docker-compose\""));
        // List form, not map form.
        assert!(!out.contains("pier.service.id: "));
    }

    #[test]
    fn labels_injected_into_every_service() {
        let yaml = "services:\n  web:\n    image: nginx\n  api:\n    image: api:latest\n";
        let out = inject_pier_labels(yaml, SID, CID);
        assert_eq!(out.matches("pier.service.id").count(), 2);
        assert_eq!(out.matches("labels:").count(), 2);
    }

    #[test]
    fn labels_are_idempotent() {
        let yaml = "services:\n  web:\n    image: nginx\n";
        let once = inject_pier_labels(yaml, SID, CID);
        let twice = inject_pier_labels(&once, SID, CID);
        assert_eq!(once, twice);
        assert_eq!(twice.matches("pier.service.id").count(), 1);
    }

    #[test]
    fn labels_noop_without_services_block() {
        let yaml = "version: '3'\nnetworks:\n  pier-net:\n    external: true\n";
        let out = inject_pier_labels(yaml, SID, CID);
        assert_eq!(out, yaml);
    }

    #[test]
    fn labels_respect_2space_and_4space_indent() {
        let two = inject_pier_labels("services:\n  web:\n    image: nginx\n", SID, CID);
        assert!(two.contains("    labels:"));
        assert!(two.contains("      pier.service.id: \"svc-123\""));

        let four = inject_pier_labels("services:\n    web:\n        image: nginx\n", SID, CID);
        assert!(four.contains("        labels:"));
        assert!(four.contains("          pier.service.id: \"svc-123\""));
    }

    #[test]
    fn labels_do_not_leak_into_top_level_networks() {
        let yaml =
            "services:\n  web:\n    image: nginx\nnetworks:\n  pier-net:\n    external: true\n";
        let out = inject_pier_labels(yaml, SID, CID);
        let labels_pos = out.find("labels:").expect("must inject");
        let networks_pos = out
            .find("\nnetworks:")
            .expect("must preserve top-level networks");
        assert!(labels_pos < networks_pos);
        assert_eq!(out.matches("labels:").count(), 1);
        assert!(out.contains("external: true"));
    }
}
