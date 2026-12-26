use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use bollard::auth::DockerCredentials;
use bollard::query_parameters::BuildImageOptions;
use bollard::Docker;
use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::Full;

use crate::state::AppState;

use super::GitRef;

/// How long `git ls-remote` may take: the panel waits for the answer.
const LS_REMOTE_TIMEOUT: Duration = Duration::from_secs(20);

/// Check out a branch or tag of a git repo into a temporary directory.
///
/// `ssh_key_path` — if `Some`, the key file is used for SSH authentication
/// via `GIT_SSH_COMMAND`. Required for `git@host:owner/repo.git` clones
/// (Deploy Key flow). HTTPS clones ignore it.
pub async fn clone_repo(
    url: &str,
    git_ref: &GitRef,
    dest: &Path,
    ssh_key_path: Option<&Path>,
) -> Result<String> {
    tokio::fs::create_dir_all(dest).await?;

    let tag = match git_ref {
        GitRef::Branch(branch) => {
            // `--` ends the options: a URL can never be read as one.
            let mut cmd = git_command(ssh_key_path);
            cmd.args(["clone", "--depth", "1", "--branch", branch, "--", url])
                .arg(dest);
            return run_git(cmd).await;
        }
        GitRef::Tag(tag) => tag,
    };

    // `clone --branch <name>` prefers a branch of the same name, so a tag is
    // fetched by its full ref.
    let full = format!("refs/tags/{tag}");
    let mut init = git_command(None);
    init.args(["init", "-q"]).arg(dest);
    let mut log = run_git(init).await?;

    let mut fetch = git_command(ssh_key_path);
    fetch
        .current_dir(dest)
        .args(["fetch", "--depth", "1", "--no-tags", "--", url])
        .arg(format!("{full}:{full}"));
    log.push_str(&run_git(fetch).await?);

    let mut checkout = git_command(None);
    checkout
        .current_dir(dest)
        .args(["checkout", "-q", "--detach", &full]);
    log.push_str(&run_git(checkout).await?);
    Ok(log)
}

/// The commit checked out in `repo`. `None` if git cannot tell.
pub async fn head_commit(repo: &Path) -> Option<String> {
    let mut cmd = git_command(None);
    cmd.current_dir(repo).args(["rev-parse", "HEAD"]);
    let out = run_git(cmd).await.ok()?;
    Some(out.trim().to_string()).filter(|sha| super::is_real_git_sha(sha))
}

/// Tag names of a remote repository, highest version first.
pub async fn ls_remote_tags(url: &str, ssh_key_path: Option<&Path>) -> Result<Vec<String>> {
    // `--refs` leaves out the peeled `v1^{}` lines of annotated tags.
    let args = ["--tags", "--refs", "--sort=-v:refname"];
    ls_remote(url, ssh_key_path, &args, "refs/tags/").await
}

/// Branches of a remote repository, by name.
pub async fn ls_remote_branches(url: &str) -> Result<Vec<String>> {
    ls_remote(url, None, &["--heads"], "refs/heads/").await
}

async fn ls_remote(
    url: &str,
    ssh_key_path: Option<&Path>,
    args: &[&str],
    prefix: &str,
) -> Result<Vec<String>> {
    let mut cmd = git_command(ssh_key_path);
    cmd.arg("ls-remote")
        .args(args)
        .args(["--", url])
        .kill_on_drop(true);
    let output = tokio::time::timeout(LS_REMOTE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("git ls-remote timed out"))??;
    if !output.status.success() {
        anyhow::bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once(prefix))
        .map(|(_, name)| name.to_string())
        .collect())
}

/// A `git` command with the environment every remote operation needs.
fn git_command(ssh_key_path: Option<&Path>) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "HOME",
            std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string()),
        );
    if let Some(key) = ssh_key_path {
        let key_str = key.to_string_lossy();
        cmd.env(
            "GIT_SSH_COMMAND",
            format!("ssh -i {key_str} -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"),
        );
    }
    cmd
}

/// Run a git command; its combined output is the result or the error.
async fn run_git(mut cmd: tokio::process::Command) -> Result<String> {
    let output = cmd.output().await?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");

    if !output.status.success() {
        anyhow::bail!("{combined}");
    }

    Ok(combined)
}

/// Build a Docker image from a Dockerfile in the given directory.
///
/// `context_dir` is the build context root (a per-service subdirectory for
/// monorepo services). `dockerfile_rel` is the Dockerfile path **relative to
/// that context** (usually `"Dockerfile"`).
///
/// `auth_map` provides registry credentials keyed by host — Bollard forwards
/// them as `X-Registry-Config` so that `FROM` pulls from private registries
/// succeed. Pass `None` to fall back to the Docker daemon's default auth.
///
/// `no_cache` skips the layer cache and re-pulls the base images.
pub async fn docker_build(
    docker: &Docker,
    context_dir: &Path,
    dockerfile_rel: &str,
    image_tag: &str,
    auth_map: Option<HashMap<String, DockerCredentials>>,
    no_cache: bool,
) -> Result<String> {
    // Create a tar archive of the build context
    let tar_bytes = create_tar_archive(context_dir).await?;

    let options = BuildImageOptions {
        t: Some(image_tag.to_string()),
        dockerfile: dockerfile_rel.to_string(),
        rm: true,
        forcerm: true,
        nocache: no_cache,
        pull: no_cache.then(|| "true".to_string()),
        ..Default::default()
    };

    let body = http_body_util::Either::Left(Full::new(Bytes::from(tar_bytes)));
    let mut stream = docker.build_image(options, auth_map, Some(body));
    let mut log = String::new();

    while let Some(result) = stream.next().await {
        match result {
            Ok(info) => {
                if let Some(s) = info.stream {
                    log.push_str(&s);
                }
                if let Some(err_detail) = &info.error_detail {
                    let msg = err_detail
                        .message
                        .as_deref()
                        .unwrap_or("Unknown build error");
                    log.push_str(&format!("ERROR: {msg}\n"));
                    anyhow::bail!("Build error: {msg}");
                }
            }
            Err(e) => {
                log.push_str(&format!("Stream error: {e}\n"));
                anyhow::bail!("Build stream error: {e}");
            }
        }
    }

    Ok(log)
}

/// Create a tar archive from a directory for Docker build context.
async fn create_tar_archive(dir: &Path) -> Result<Vec<u8>> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use std::fs;
        let mut ar = tar::Builder::new(Vec::new());

        fn add_dir_recursive(
            ar: &mut tar::Builder<Vec<u8>>,
            base: &Path,
            current: &Path,
        ) -> Result<()> {
            for entry in fs::read_dir(current)? {
                let entry = entry?;
                let path = entry.path();
                let name = path.strip_prefix(base)?;

                // Skip .git directory
                if name.starts_with(".git") {
                    continue;
                }

                if path.is_dir() {
                    add_dir_recursive(ar, base, &path)?;
                } else {
                    ar.append_path_with_name(&path, name)?;
                }
            }
            Ok(())
        }

        add_dir_recursive(&mut ar, &dir, &dir)?;
        Ok(ar.into_inner()?)
    })
    .await?
}

/// Generate a compose YAML for a built image.
///
/// A service scaled through the load balancer gets one container per replica
/// (see [`compose_for_image_replicas`]), so a redeploy keeps its replicas.
pub fn generate_compose_for_image(
    _name: &str,
    stack_name: &str,
    image_tag: &str,
    state: &AppState,
    service_id: &str,
) -> String {
    let network_name = service_network_name(state, service_id);
    let scaled = state
        .db
        .lock()
        .ok()
        .and_then(|db| scaled_replica_slots(&db, service_id));
    if let Some(slots) = scaled {
        return compose_for_image_replicas(
            stack_name,
            image_tag,
            service_id,
            &network_name,
            &slots,
        );
    }

    // Read current port from DB
    let port: u16 = state
        .db
        .lock()
        .ok()
        .and_then(|db| {
            db.query_row(
                "SELECT port FROM services WHERE id = ?1",
                [service_id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten()
            .map(|p| p as u16)
        })
        .unwrap_or(3000);

    // Read container port + public exposure flag from port_allocations.
    // `public_port` (Some) → bind an extra `0.0.0.0:{public}:{container}` line
    // so the operator-toggled public port is reachable from outside the host
    // directly via Docker (no Traefik TCP routing).
    let (container_port, public_port): (u16, Option<u16>) = state
        .db
        .lock()
        .ok()
        .and_then(|db| {
            db.query_row(
                "SELECT container_port, is_public, public_port \
                 FROM port_allocations WHERE service_id = ?1 LIMIT 1",
                [service_id],
                |row| {
                    let cp: i64 = row.get(0)?;
                    let is_pub: i64 = row.get(1)?;
                    let pp: Option<i64> = row.get(2)?;
                    Ok((
                        cp as u16,
                        if is_pub == 1 {
                            pp.map(|p| p as u16)
                        } else {
                            None
                        },
                    ))
                },
            )
            .ok()
        })
        .unwrap_or((3000, None));

    // A container joins a network only when it is listed under the container's
    // own `networks:`. The top-level block below declared `pier-net` but
    // nothing attached it, so a service on a project network was invisible to
    // Traefik — which lives on `pier-net` — and its domain answered 502 until
    // the boot reconciler patched it up on the next restart.
    let net_extra = if network_name == "pier-net" {
        String::new()
    } else {
        "\x20     - pier-net\n".to_string()
    };

    let public_line = match public_port {
        Some(p) if p != port => format!("\x20     - \"0.0.0.0:{p}:{container_port}\"\n"),
        _ => String::new(),
    };

    let mut yaml = format!(
        "services:\n\
         \x20 app:\n\
         \x20   image: {image_tag}\n\
         \x20   container_name: {stack_name}\n\
         \x20   ports:\n\
         \x20     - \"127.0.0.1:{port}:{container_port}\"\n\
         {public_line}\
         \x20   env_file: .env\n\
         \x20   restart: unless-stopped\n\
         \x20   dns:\n\
         \x20     - 8.8.8.8\n\
         \x20     - 1.1.1.1\n\
         \x20   networks:\n\
         \x20     - {network_name}\n\
{net_extra}\
         \x20   labels:\n\
         \x20     pier.service.id: \"{service_id}\"\n"
    );
    yaml.push_str(&format!(
        "networks:\n\
         \x20 {network_name}:\n\
         \x20   external: true\n"
    ));
    if network_name != "pier-net" {
        yaml.push_str(
            "\x20 pier-net:\n\
             \x20   external: true\n",
        );
    }
    yaml
}

/// The Docker network a service is attached to: its project network, or
/// `pier-net` when it has none.
pub(crate) fn service_network_name(state: &AppState, service_id: &str) -> String {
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
        .unwrap_or_else(|| "pier-net".to_string())
}

/// The replica plan of a service scaled through the load balancer, read back
/// from its `replica_N` rows in `port_allocations` and ordered by N.
///
/// `None` when the service was never scaled (it has no `replica_N` rows).
/// Docker binds a host port only once, so an operator-toggled public port
/// goes to the first replica alone — the rule `load_balance` applies too.
pub(crate) fn scaled_replica_slots(
    db: &rusqlite::Connection,
    service_id: &str,
) -> Option<Vec<crate::catalog::ReplicaSlot>> {
    let mut stmt = db
        .prepare(
            "SELECT port_name, host_port, container_port, is_public, public_port
             FROM port_allocations WHERE service_id = ?1",
        )
        .ok()?;
    let mut rows: Vec<(i64, String, u16, u16, Option<u16>)> = stmt
        .query_map([service_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, bool>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|(name, host, container, is_public, public)| {
            let idx = name.strip_prefix("replica_")?.parse::<i64>().ok()?;
            let public = if is_public {
                public.map(|p| p as u16)
            } else {
                None
            };
            Some((idx, name, host as u16, container as u16, public))
        })
        .collect();
    if rows.is_empty() {
        return None;
    }
    rows.sort_by_key(|r| r.0);
    let public = rows.iter().find_map(|r| r.4);
    Some(
        rows.into_iter()
            .enumerate()
            .map(|(i, (idx, name, host, container, _))| {
                let public = if i == 0 { public } else { None };
                (idx, vec![(name, host, container, public)])
            })
            .collect(),
    )
}

/// Compose YAML running a built image as N replicas.
///
/// One replica keeps the shape of [`generate_compose_for_image`] (service
/// `app`, container named after the stack); more get `app_<idx>` services and
/// `<stack>-<idx>` containers, which is what the load balancer routes to.
pub fn compose_for_image_replicas(
    stack_name: &str,
    image_tag: &str,
    service_id: &str,
    network_name: &str,
    replicas: &[crate::catalog::ReplicaSlot],
) -> String {
    let single = replicas.len() == 1;
    let net_extra = if network_name == "pier-net" {
        ""
    } else {
        "      - pier-net\n"
    };

    let mut yaml = String::from("services:\n");
    for (idx, ports) in replicas {
        let (key, container_name) = if single {
            ("app".to_string(), stack_name.to_string())
        } else {
            (format!("app_{idx}"), format!("{stack_name}-{idx}"))
        };
        yaml.push_str(&format!(
            "  {key}:\n    image: {image_tag}\n    container_name: {container_name}\n"
        ));
        if !ports.is_empty() {
            yaml.push_str("    ports:\n");
            for (_, host, container, public) in ports {
                yaml.push_str(&format!("      - \"127.0.0.1:{host}:{container}\"\n"));
                if let Some(p) = public.filter(|p| p != host) {
                    yaml.push_str(&format!("      - \"0.0.0.0:{p}:{container}\"\n"));
                }
            }
        }
        yaml.push_str(&format!(
            "    env_file: .env\n\
             \x20   restart: unless-stopped\n\
             \x20   dns:\n\
             \x20     - 8.8.8.8\n\
             \x20     - 1.1.1.1\n\
             \x20   networks:\n\
             \x20     - {network_name}\n\
             {net_extra}\
             \x20   labels:\n\
             \x20     pier.service.id: \"{service_id}\"\n\
             \x20     pier.replica.idx: \"{idx}\"\n"
        ));
    }
    yaml.push_str(&format!(
        "networks:\n\x20 {network_name}:\n\x20   external: true\n"
    ));
    if network_name != "pier-net" {
        yaml.push_str("\x20 pier-net:\n\x20   external: true\n");
    }
    yaml
}

/// Parse a textarea-style KEY=VALUE block (one per line) into pairs.
///
/// Lines that are blank or have no `=` are skipped. Whitespace around the
/// key is trimmed; values are kept verbatim (including embedded `=` signs
/// and trailing whitespace, since some configs legitimately need spaces).
pub fn parse_kv_lines(blob: Option<&str>) -> Vec<(String, String)> {
    let Some(blob) = blob else {
        return Vec::new();
    };
    blob.lines()
        .filter_map(|line| {
            let line = line.trim_start();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (k, v) = line.split_once('=')?;
            let k = k.trim();
            if k.is_empty() {
                return None;
            }
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

/// Build an OCI image from source using the `railpack` CLI.
///
/// Pier shells out to the `railpack` binary (zero-config builder by Railway,
/// successor to Nixpacks; talks to a moby/buildkit daemon over BUILDKIT_HOST).
/// Both prerequisites are provisioned by `install.sh` — see that script for
/// the BuildKit container setup and the PIER_BUILDKIT_MEMORY env var.
///
/// `repo_dir`     — path to a freshly cloned git working tree.
/// `image_tag`    — local tag the resulting image will be named with so the
///                  later `docker compose up` step can reference it.
/// `env_vars`     — build-time env passed as repeated `--env KEY=VALUE`.
/// `start_cmd`    — optional override for the container start command. When
///                  `None`, railpack auto-detects from the project (e.g.
///                  `npm start`, `python app.py`).
/// `no_cache`     — pass `--no-cache` (force deploy).
/// `log_sink`     — invoked once per stdout/stderr line; the caller is
///                  expected to batch writes into the `deployments.build_log`
///                  column (same flush-every-N-lines pattern as the
///                  docker-compose branch in `deploy::run_pipeline`).
pub async fn railpack_build(
    repo_dir: &Path,
    image_tag: &str,
    env_vars: &[(String, String)],
    start_cmd: Option<&str>,
    no_cache: bool,
    mut log_sink: impl FnMut(&str),
) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, BufReader};

    // Friendly upfront check — surface a clear message instead of the cryptic
    // "No such file or directory" from spawn() when the operator hasn't run
    // the updated install.sh yet.
    let which = tokio::process::Command::new("railpack")
        .arg("--version")
        .output()
        .await;
    match which {
        Ok(o) if o.status.success() => {}
        _ => anyhow::bail!(
            "railpack binary not found in PATH — run install.sh to provision it, \
             or install manually from https://github.com/railwayapp/railpack/releases"
        ),
    }

    let mut cmd = tokio::process::Command::new("railpack");
    cmd.arg("build").arg(repo_dir).args(["--name", image_tag]);
    if no_cache {
        cmd.arg("--no-cache");
    }

    for (k, v) in env_vars {
        cmd.args(["--env", &format!("{k}={v}")]);
    }
    if let Some(sc) = start_cmd {
        let sc = sc.trim();
        if !sc.is_empty() {
            cmd.args(["--start-cmd", sc]);
        }
    }

    // Merge stderr into stdout so progress + errors arrive in one ordered
    // stream — same trick as the docker-compose branch (`sh -c "... 2>&1"`).
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("spawn railpack: {e}"))?;

    // Stream stdout
    if let Some(out) = child.stdout.take() {
        let mut reader = BufReader::new(out).lines();
        while let Ok(Some(line)) = reader.next_line().await {
            log_sink(&line);
        }
    }
    // Drain stderr separately — railpack writes most progress to stdout but
    // BuildKit errors land here, so we surface them in the deployment log.
    if let Some(err) = child.stderr.take() {
        let mut reader = BufReader::new(err).lines();
        while let Ok(Some(line)) = reader.next_line().await {
            log_sink(&line);
        }
    }

    let status = child
        .wait()
        .await
        .map_err(|e| anyhow::anyhow!("wait railpack: {e}"))?;

    if !status.success() {
        anyhow::bail!(
            "railpack build failed (exit {}). Check BUILDKIT_HOST and ensure the buildkit container is running.",
            status.code().unwrap_or(-1)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{clone_repo, head_commit, ls_remote_tags, parse_kv_lines};
    use crate::deploy::GitRef;
    use std::path::Path;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Lightweight and annotated tags check out the commit they point at, also
    /// when the branch moved on or a branch carries the same name.
    #[tokio::test]
    async fn clone_checks_out_the_commit_of_a_tag() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let commit = |msg: &str| {
            git(&repo, &["commit", "-q", "--allow-empty", "-m", msg]);
            git(&repo, &["rev-parse", "HEAD"])
        };
        let first = commit("first");
        git(&repo, &["tag", "v1.9.0"]);
        let second = commit("second");
        git(&repo, &["tag", "-a", "v1.10.0", "-m", "release"]);
        let third = commit("third");
        // A branch named like the tag, on another commit.
        git(&repo, &["branch", "v1.9.0"]);

        let url = format!("file://{}", repo.display());
        for (name, git_ref, want) in [
            ("light", GitRef::Tag("v1.9.0".into()), &first),
            ("annotated", GitRef::Tag("v1.10.0".into()), &second),
            ("branch", GitRef::Branch("main".into()), &third),
        ] {
            let dest = tmp.path().join(name);
            clone_repo(&url, &git_ref, &dest, None).await.unwrap();
            assert_eq!(head_commit(&dest).await.as_ref(), Some(want), "{name}");
        }

        let missing = GitRef::Tag("v9".into());
        assert!(
            clone_repo(&url, &missing, &tmp.path().join("missing"), None)
                .await
                .is_err()
        );
        // Version order, not alphabetical: 1.10 is newer than 1.9.
        assert_eq!(
            ls_remote_tags(&url, None).await.unwrap(),
            ["v1.10.0", "v1.9.0"]
        );
    }

    #[test]
    fn parse_kv_lines_basic() {
        let got = parse_kv_lines(Some("FOO=bar\nBAZ=qux"));
        assert_eq!(
            got,
            vec![
                ("FOO".to_string(), "bar".to_string()),
                ("BAZ".to_string(), "qux".to_string()),
            ]
        );
    }

    #[test]
    fn parse_kv_lines_skips_blank_and_comments() {
        let got = parse_kv_lines(Some(
            "\n# a comment\nFOO=bar\n   \n  # indented comment\nBAZ=qux\n",
        ));
        assert_eq!(
            got,
            vec![
                ("FOO".to_string(), "bar".to_string()),
                ("BAZ".to_string(), "qux".to_string()),
            ]
        );
    }

    #[test]
    fn parse_kv_lines_keeps_value_equals() {
        let got = parse_kv_lines(Some("URL=https://example.com/?a=1&b=2"));
        assert_eq!(
            got,
            vec![(
                "URL".to_string(),
                "https://example.com/?a=1&b=2".to_string()
            )]
        );
    }

    #[test]
    fn parse_kv_lines_skips_lines_without_equals() {
        let got = parse_kv_lines(Some("FOO=bar\nnotakv\nBAZ=qux"));
        assert_eq!(
            got,
            vec![
                ("FOO".to_string(), "bar".to_string()),
                ("BAZ".to_string(), "qux".to_string()),
            ]
        );
    }

    #[test]
    fn parse_kv_lines_none_returns_empty() {
        assert!(parse_kv_lines(None).is_empty());
    }

    fn ports_db() -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::schema::run_migrations(&db).unwrap();
        db.execute(
            "INSERT INTO services (id, name, service_type) VALUES ('svc', 'api', 'compose')",
            [],
        )
        .unwrap();
        db
    }

    fn add_port(db: &rusqlite::Connection, name: &str, host: i64, public: Option<i64>) {
        db.execute(
            "INSERT INTO port_allocations
                 (id, service_id, port_name, host_port, container_port, is_public, public_port)
             VALUES (?1, 'svc', ?2, ?3, 8080, ?4, ?5)",
            rusqlite::params![format!("p-{host}"), name, host, public.is_some(), public],
        )
        .unwrap();
    }

    #[test]
    fn scaled_replica_slots_none_for_unscaled_service() {
        let db = ports_db();
        add_port(&db, "primary", 10001, None);
        assert!(super::scaled_replica_slots(&db, "svc").is_none());
    }

    #[test]
    fn scaled_replica_slots_ordered_with_public_port_on_first_only() {
        let db = ports_db();
        // `load_balance` marks every replica row public; Docker can bind the
        // public port once, so only the first replica may carry it.
        add_port(&db, "replica_10", 10010, Some(9000));
        add_port(&db, "replica_2", 10002, Some(9000));
        add_port(&db, "replica_1", 10001, Some(9000));
        let slots = super::scaled_replica_slots(&db, "svc").unwrap();
        let got: Vec<(i64, u16, Option<u16>)> = slots
            .iter()
            .map(|(idx, ports)| (*idx, ports[0].1, ports[0].3))
            .collect();
        assert_eq!(
            got,
            vec![(1, 10001, Some(9000)), (2, 10002, None), (10, 10010, None)]
        );
        assert!(slots.iter().all(|(_, ports)| ports[0].2 == 8080));
    }

    #[test]
    fn compose_for_image_replicas_one_container_per_replica() {
        let slots = vec![
            (1, vec![("replica_1".to_string(), 10001, 8080, Some(9000))]),
            (2, vec![("replica_2".to_string(), 10002, 8080, None)]),
        ];
        let yaml = super::compose_for_image_replicas(
            "pier-api",
            "pier-api:abc123",
            "svc",
            "proj-net",
            &slots,
        );
        assert!(
            yaml.contains("  app_1:\n    image: pier-api:abc123\n    container_name: pier-api-1\n")
        );
        assert!(
            yaml.contains("  app_2:\n    image: pier-api:abc123\n    container_name: pier-api-2\n")
        );
        assert!(yaml.contains("- \"127.0.0.1:10001:8080\"\n      - \"0.0.0.0:9000:8080\"\n"));
        assert!(yaml.contains("- \"127.0.0.1:10002:8080\"\n    env_file: .env\n"));
        assert_eq!(yaml.matches("pier.replica.idx").count(), 2);
        // Project network plus pier-net, which Traefik lives on.
        assert_eq!(yaml.matches("      - pier-net\n").count(), 2);
        assert!(yaml.ends_with(
            "networks:\n  proj-net:\n    external: true\n  pier-net:\n    external: true\n"
        ));
    }

    #[test]
    fn compose_for_image_replicas_single_keeps_unscaled_names() {
        let slots = vec![(1, vec![("replica_1".to_string(), 10001, 8080, None)])];
        let yaml = super::compose_for_image_replicas(
            "pier-api",
            "pier-api:abc",
            "svc",
            "pier-net",
            &slots,
        );
        assert!(yaml.starts_with(
            "services:\n  app:\n    image: pier-api:abc\n    container_name: pier-api\n"
        ));
        assert_eq!(yaml.matches("pier-net").count(), 2);
    }
}
