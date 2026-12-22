mod alerts;
mod api;
mod auth;
mod backup;
mod catalog;
mod config;
pub mod crypto;
mod crypto_recovery;
mod db;
mod deploy;
mod docker;
mod error;
mod export;
mod federation;
mod git;
mod i18n;
mod network;
mod proxy;
mod registry;
mod request_log;
mod s3;
mod safe_path;
mod scheduler;
mod state;
mod supervise;
mod sysmetrics;
mod system_backup;
mod tasks;
mod timezone;
mod tls;
mod transfer;
mod ui;
mod updates;

// Load the embedded translation catalog (`crates/pier-core/locales/*.yml`).
// English is the source/fallback locale. Must live at the crate root so the
// `t!` macro can resolve `crate::_rust_i18n_translate` anywhere in the crate.
rust_i18n::i18n!("locales", fallback = "en");

use std::sync::{Arc, Mutex};

use anyhow::Result;
use bollard::Docker;
use tracing_subscriber::EnvFilter;

use config::PierConfig;
use state::AppState;

#[tokio::main]
async fn main() -> Result<()> {
    // One-shot CLI modes handled before the long-lived server starts. Anything
    // unrecognised exits instead of falling through: `pier --version` used to
    // boot a second server (with its own data dir under the current directory).
    // `--import-bundle path/to/bundle.json` hydrates a fresh DB from a bundle
    // exported by another core's `/api/v1/servers/{id}/promote-bundle`.
    const USAGE: &str = "Usage: pier [restore <archive.tar.gz> | --import-bundle <bundle.json> | --version | --help]\n\
                         With no arguments, starts the Pier server.\n\
                         restore: puts a Pier backup in place of this server's data; stop Pier first.";
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => {}
        Some("--version" | "-V") => {
            println!("pier {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some("--import-bundle") if args.len() == 2 => return import_bundle_cli(&args[1]),
        Some("restore") if args.len() == 2 => return restore_cli(&args[1]),
        Some(_) => {
            eprintln!("error: unexpected arguments: {}\n{USAGE}", args.join(" "));
            std::process::exit(2);
        }
    }

    let config = PierConfig::from_env();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&config.log_level)),
        )
        .init();

    // Install a single rustls crypto provider for the whole process. Both
    // `axum-server[tls-rustls]` (aws-lc-rs) and `reqwest[rustls-tls]` (ring)
    // are pulled in, so rustls cannot auto-pick a default and panics on first
    // use that goes through `ClientConfig::builder()` without an explicit
    // provider. We pick aws-lc-rs because the panel listener requires it.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("install aws-lc-rs as rustls default crypto provider");

    tracing::info!("Pier v{}", env!("CARGO_PKG_VERSION"));

    // Crypto self-check: loads + caches PIER_SECRET and verifies encrypt/decrypt
    // roundtrip. Panics loudly if the key cannot be persisted or is broken —
    // we never want to run with a silently-wrong key that would corrupt user data.
    crypto::self_check();
    tracing::info!("Crypto self-check OK");

    // Initialize database
    let conn = db::init_db(&config.db_path)?;

    // SEC-007: restrict database file permissions
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&config.db_path, std::fs::Permissions::from_mode(0o600));
    }

    // Create pre-encryption backup of pier.db (one-time, before any encryption happens)
    {
        let backup_path = config.data_dir.join("pier.db.pre-encryption");
        if !backup_path.exists() {
            if let Err(e) = db::snapshot_to(&config.db_path, &backup_path) {
                tracing::warn!("Could not create pre-encryption DB backup: {e}");
            } else {
                tracing::info!("Created pre-encryption backup: {}", backup_path.display());
            }
        }
    }

    // Daily local backup of Pier's own state (database, .env, TLS, ACME certs)
    {
        let sources = system_backup::Sources::from_config(&config);
        supervise::spawn("system_backup", move || system_backup::run(sources.clone()));
    }

    // Check if setup is needed
    let user_count = db::user_count(&conn)?;
    if user_count == 0 {
        tracing::info!("No users found — visit /setup to create admin account");
    } else {
        tracing::info!("{user_count} user(s) in database");
    }

    // Connect to Docker
    let docker = match &config.docker_host {
        Some(host) => {
            Docker::connect_with_http(host, 120, docker::version_check::PINNED_API_VERSION)?
        }
        None => Docker::connect_with_local_defaults()?,
    };

    // Verify Docker connection
    let docker_ok = match docker.ping().await {
        Ok(_) => {
            tracing::info!("Docker connection OK");
            true
        }
        Err(e) => {
            tracing::warn!("Docker not available: {e} — container features will fail");
            false
        }
    };

    // Initialize templates
    let templates = ui::templates::init_templates();

    // Load service catalog
    let catalog = catalog::load_catalog();
    tracing::info!("Loaded {} catalog templates", catalog.len());

    // Spawn the Docker events fan-out before state is built so handlers can
    // subscribe from moment one (even before Traefik auto-deploy completes).
    let event_bus = docker::events::DockerEventBus::spawn(docker.clone());
    tracing::info!("Docker events bus started");

    // Load the one-shot /setup bootstrap token from disk (or fall back to
    // unset-mode with a warning). install.sh writes this file with 0400 pier:pier;
    // a missing file means we serve /setup unauthenticated until the first user
    // is created, matching pre-token behaviour.
    //
    // Passing `users_exist` lets the store proactively delete a stale token
    // file leftover from legacy installs where the admin was created before
    // consume() was wired up — install.sh treats file presence as the
    // canonical "no admin yet" signal, so cleanup here keeps the upgrade
    // output truthful.
    let setup_token_path = config.data_dir.join(".setup_token");
    let setup_token = Arc::new(auth::setup_token::SetupTokenStore::load(
        setup_token_path,
        user_count > 0,
    ));

    let partial_tokens = Arc::new(auth::partial_token::PartialTokenStore::new());

    // Resolve concurrent-Railpack-builds cap. Priority: env var > DB > 1.
    //   * env var: lets ops force a value without touching the panel
    //     (handy for tuning across `systemctl restart pier`).
    //   * DB: the admin Settings → Auto-build (Railpack) tab writes here.
    //   * 1: safe default for the 60% of installs sitting on small VPS.
    //
    // Read once at boot — the semaphore is created from this value and
    // is not recreated at runtime. The admin UI surfaces a «requires
    // restart» notice when the saved DB value diverges from what we
    // captured here (see `railpack_parallel_at_boot` in state).
    let railpack_parallel_env = std::env::var("PIER_RAILPACK_MAX_PARALLEL_BUILDS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| (1..=32).contains(n));
    let railpack_parallel_db: Option<usize> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'railpack.max_parallel_builds'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| (1..=32).contains(n));
    let railpack_parallel = railpack_parallel_env.or(railpack_parallel_db).unwrap_or(1);

    // Build shared state
    let state = Arc::new(AppState {
        db: Mutex::new(conn),
        docker,
        event_bus,
        templates,
        config: config.clone(),
        catalog,
        started_at: std::time::Instant::now(),
        ssl_notify: Arc::new(tokio::sync::Notify::new()),
        setup_token,
        partial_tokens,
        railpack_build_semaphore: Arc::new(tokio::sync::Semaphore::new(railpack_parallel)),
        railpack_parallel_at_boot: railpack_parallel,
    });

    // One-shot recovery of env_json entries encrypted with historical random
    // keys (install.sh drops .pier-recovery-keys from journald). No-op if the
    // file is absent. Runs synchronously — fast (a few dozen rows).
    crypto_recovery::run_recovery_if_needed(&state);

    // Resume any in-flight ad-hoc task runs that were active when the
    // previous core process exited.
    tasks::recover::run_on_boot(state.clone());

    // Settle services left at 'deploying' by a previous process. Nothing else
    // in the codebase moves such a row, so without this a crash or upgrade
    // mid-deploy pins the service until someone deletes it.
    docker::deploy_reconcile::run_on_boot(state.clone());

    // Unified cron scheduler. Owns the `task`, `backup`, and `cleanup`
    // action types — the per-feature loops that used to live here and
    // in `backup::scheduler` are gone (see Stage 3.5 of the refactor).
    scheduler::start(state.clone());
    tracing::info!("Unified scheduler started");

    // Start SSL certificate monitor (checks acme.json every 15 min)
    proxy::ssl_monitor::start_ssl_monitor(state.clone());
    tracing::info!("SSL monitor started");

    // Record where each domain's DNS points (6-hourly) so the panel can flag
    // domains that can never get a certificate on this server.
    proxy::dns_check::start(state.clone());

    // Start alerts scheduler (checks metrics every 30s)
    alerts::start_scheduler(state.clone());
    tracing::info!("Alerts scheduler started");

    // Federation read-only sync — polls every peer-kind server's
    // /api/v1/projects + /api/v1/stacks on a slow tick (~45s) so the
    // primary dashboard can show an aggregated view without N
    // synchronous HTTP calls per page load. Etap 1 of the federation
    // plan; write federation lives in a later phase.
    federation::sync::start_scheduler(state.clone());
    tracing::info!("Federation sync scheduler started");

    // Periodic agent_token rotation (default every 7 days, configurable
    // via settings.rotation.interval_days). Each tick collects every
    // agent older than the cutoff and runs the same rotate path as
    // the manual UI button. Etap 0.4 wrap-up.
    auth::rotation::start_scheduler(state.clone());
    tracing::info!("Token rotation scheduler started");

    // Persistent CPU sampler. `sysinfo` needs two samples to compute a
    // non-zero CPU delta, so a fresh `System` per request always reads 0.0%.
    // This keeps one `System` alive and caches the value for all metric readers.
    sysmetrics::spawn_sampler();
    tracing::info!("CPU sampler started");

    // Hourly check of the local Docker's API version: the panel warns while
    // it is older than Docker 29.10, which a future Pier release will require.
    docker::version_check::spawn_check(state.docker.clone());

    // New versions of Pier, Traefik, Docker and OS packages, every six hours.
    updates::spawn_checker(state.clone());

    // Daily BuildKit cache prune (Railpack auto-build only). The buildkit
    // container ships its own `buildctl`, so we exec into it — no extra
    // host binary required. Bounds disk usage at ~10 GB / 7 days; tolerates
    // the container being absent (e.g. installs that opted out via
    // PIER_SKIP_RAILPACK=1) because the docker exec just fails harmlessly.
    supervise::spawn("buildkit_prune", || async {
        // Wait an hour after boot so a freshly-restarted core doesn't
        // disrupt an in-flight build.
        tokio::time::sleep(std::time::Duration::from_secs(60 * 60)).await;
        let day = std::time::Duration::from_secs(24 * 60 * 60);
        loop {
            let res = tokio::process::Command::new("docker")
                .args([
                    "exec",
                    "buildkit",
                    "buildctl",
                    "prune",
                    "--keep-storage",
                    // buildctl takes MB (decimal), unlike `docker buildx
                    // prune`; the old byte count meant ~10 PB, a no-op.
                    "10000", // 10 GB
                    "--keep-duration",
                    "168h", // 7 days
                ])
                .output()
                .await;
            match res {
                Ok(o) if o.status.success() => tracing::debug!("buildkit prune ok"),
                Ok(o) => tracing::debug!(
                    "buildkit prune skipped (container absent or exec failed): {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
                Err(e) => tracing::debug!("buildkit prune spawn failed: {e}"),
            }
            tokio::time::sleep(day).await;
        }
    });
    tracing::info!("BuildKit prune scheduler started");

    // Cleanup invalid domains (with https:// prefix) and their Traefik configs
    {
        if let Ok(db) = state.db.lock() {
            let mut stmt = db.prepare("SELECT id FROM domains WHERE domain LIKE 'https://%' OR domain LIKE 'http://%'").unwrap();
            let invalid_ids: Vec<String> = stmt
                .query_map([], |row| row.get(0))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            for did in &invalid_ids {
                let _ = db.execute("DELETE FROM domains WHERE id = ?1", [did]);
                let config_path = state
                    .config
                    .data_dir
                    .join("traefik")
                    .join("dynamic")
                    .join(format!("{did}.yml"));
                let _ = std::fs::remove_file(&config_path);
            }
            if !invalid_ids.is_empty() {
                tracing::info!(
                    "Cleaned up {} invalid domain(s) with protocol prefix",
                    invalid_ids.len()
                );
            }
        }
    }

    // Auto-start proxy (Traefik) in background
    {
        let proxy_state = state.clone();
        let proxy_data_dir = config.data_dir.clone();
        let proxy_port = config.port;
        let proxy_tls_mode = config.tls_mode;
        tokio::spawn(async move {
            // Auto-detect public IPv4 + IPv6. The legacy
            // `server.public_ip` setting still holds whichever address
            // we'd historically have stored (currently v4) so callers
            // that haven't migrated keep working. New code reads
            // `server.public_ipv4` / `server.public_ipv6` for
            // explicit handling — see install.rs and the peer-reg UI.
            let public_ip = match proxy::config::detect_public_ip().await {
                Ok(ip) => {
                    tracing::info!("Detected public IPv4: {ip}");
                    if let Ok(db) = proxy_state.db.lock() {
                        let _ = db.execute(
                            "INSERT OR REPLACE INTO settings (key, value) VALUES ('server.public_ip', ?1)",
                            [&ip],
                        );
                        let _ = db.execute(
                            "INSERT OR REPLACE INTO settings (key, value) VALUES ('server.public_ipv4', ?1)",
                            [&ip],
                        );
                    }
                    Some(ip)
                }
                Err(e) => {
                    tracing::warn!("Could not detect public IPv4: {e}");
                    None
                }
            };
            // Best-effort v6 probe; absence is normal on v4-only hosts.
            if let Some(v6) = proxy::config::detect_public_ipv6().await {
                tracing::info!("Detected public IPv6: {v6}");
                if let Ok(db) = proxy_state.db.lock() {
                    let _ = db.execute(
                        "INSERT OR REPLACE INTO settings (key, value) VALUES ('server.public_ipv6', ?1)",
                        [&v6],
                    );
                }
            } else {
                tracing::debug!("No public IPv6 detected (likely v4-only host)");
            }

            // Ensure local server record exists + detect geolocation
            if let Some(ref ip) = public_ip {
                if let Ok(db) = proxy_state.db.lock() {
                    // Self-heal: fresh installs done after migration 31 was added
                    // ended up with kind='agent' on the local row because the INSERT
                    // below didn't set kind explicitly and the column's DEFAULT is 'agent'.
                    let _ = db.execute(
                        "UPDATE servers SET kind = 'local' WHERE is_local = 1 AND kind <> 'local'",
                        [],
                    );

                    // Deduplicate: keep only one local server
                    let local_count: i64 = db
                        .query_row(
                            "SELECT COUNT(*) FROM servers WHERE is_local = 1",
                            [],
                            |row| row.get(0),
                        )
                        .unwrap_or(0);

                    if local_count > 1 {
                        // Keep the first one, delete the rest
                        let first_id: String = db
                            .query_row(
                                "SELECT id FROM servers WHERE is_local = 1 ORDER BY created_at ASC LIMIT 1",
                                [],
                                |row| row.get(0),
                            )
                            .unwrap_or_else(|_| "local".to_string());
                        let _ = db.execute(
                            "DELETE FROM servers WHERE is_local = 1 AND id != ?1",
                            [&first_id],
                        );
                        tracing::info!("Removed duplicate local server records");
                    }

                    if local_count == 0 {
                        let hostname = sysinfo::System::host_name()
                            .unwrap_or_else(|_| "localhost".to_string());
                        let _ = db.execute(
                            "INSERT INTO servers (id, name, host, port, agent_token, status, is_local, kind, os_info)
                             VALUES ('local', ?1, ?2, 0, '', 'online', 1, 'local', ?3)",
                            rusqlite::params![
                                hostname,
                                ip,
                                format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
                            ],
                        );
                        tracing::info!("Created local server record: {hostname}");
                    } else {
                        // Update host IP and system info
                        let _ = db.execute(
                            "UPDATE servers SET host = ?1, status = 'online', os_info = ?2, updated_at = datetime('now') WHERE is_local = 1",
                            rusqlite::params![ip, format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)],
                        );
                    }
                }

                // Detect geolocation via ip-api.com (free, no key required)
                match detect_geolocation(ip).await {
                    Ok((country, city, code)) => {
                        tracing::info!("Server location: {city}, {country} ({code})");
                        if let Ok(db) = proxy_state.db.lock() {
                            let _ = db.execute(
                                "UPDATE servers SET country = ?1, city = ?2, country_code = ?3 WHERE is_local = 1",
                                rusqlite::params![country, city, code],
                            );
                        }
                    }
                    Err(e) => tracing::warn!("Geolocation detection failed: {e}"),
                }
            }

            // Everything below needs Docker, which may come up after Pier or be
            // fixed by the operator much later.
            if !docker_ok {
                docker::wait_ready(&proxy_state.docker, std::time::Duration::from_secs(5)).await;
                tracing::info!("Docker is available now, starting the proxy");
            }

            // Read only now: the settings may have changed during the wait.
            let setting = |key: &str| {
                proxy_state
                    .db
                    .lock()
                    .ok()
                    .and_then(|db| {
                        db.query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                            row.get::<_, String>(0)
                        })
                        .ok()
                    })
                    .unwrap_or_default()
            };
            let proxy_dashboard = setting("proxy.dashboard") == "true";
            let proxy_platform_domain = setting("proxy.platform_domain");
            let proxy_traefik_version = api::proxy::read_traefik_version(&proxy_state)
                .unwrap_or_else(|_| proxy::DEFAULT_TRAEFIK_VERSION.to_string());

            // Resolve ACME email at auto-start time (not at process start) so a
            // `/setup` that completes after Pier boots still gives Let's Encrypt
            // a valid contact instead of the hardcoded `admin@pier.local`.
            let acme_email = proxy_state
                .db
                .lock()
                .ok()
                .map(|db| proxy::read_acme_email(&db))
                .unwrap_or_else(|| "admin@pier.local".to_string());

            // Deploy Traefik FIRST so the new (port-less) static config takes
            // over: this releases host TCP ports (e.g. :5432) that the old
            // Traefik was holding as `tcp-NNNN` entryPoints. Without this
            // ordering, the migration below would recreate service containers
            // that try to bind those same host ports, hit a conflict with the
            // still-live old Traefik, and end up EXITED — taking pier-net
            // Docker DNS resolution (`getaddrinfo ENOTFOUND pier-<svc>`) down
            // with them for every consumer in the network.
            // Orphaned router files go first: their hosts would otherwise
            // count as routed and keep their certificates alive.
            let acme_keep = proxy_state.db.lock().ok().and_then(|db| {
                proxy::log_orphans_removed(&proxy::config::remove_orphan_service_configs(
                    &db,
                    &proxy_data_dir,
                ));
                proxy::acme_gc::domain_hosts(&db)
            });
            let traefik_result = proxy::deploy_traefik(
                &proxy_state.docker,
                &proxy_data_dir,
                &acme_email,
                proxy_dashboard,
                &proxy_traefik_version,
                acme_keep,
            )
            .await;

            // One-time migration: purges legacy `tcp-*.yml` files from
            // `traefik/dynamic/` and logs which services still carry
            // `is_public=1` so the operator knows their public binding will
            // re-apply on the next deliberate redeploy. Does NOT recreate
            // service containers — an earlier version did and caused a
            // production outage when the regenerated catalog YAML didn't
            // match real container names. See `reconcile_pier_managed_networks`
            // below for the self-healing path that repairs containers
            // detached from their networks by the previous buggy migration.
            if traefik_result.is_ok() {
                match proxy::migrate_public_ports_to_direct_binding(&proxy_state).await {
                    Ok((deferred, removed)) => {
                        if removed > 0 {
                            tracing::info!(
                                "Public-port migration: removed {removed} legacy tcp-*.yml file(s); {deferred} service(s) carry is_public=1 (binding deferred until next redeploy)"
                            );
                        }
                    }
                    Err(e) => tracing::warn!("Public-port migration failed: {e}"),
                }

                // Self-healing network reconcile. For every pier-managed
                // container (label pier.service.id), attach it to pier-net
                // and (if any) its per-project network. Idempotent — no-op
                // once each container is on its expected networks. Recovers
                // services that lost their networks from the buggy migration
                // that shipped in 0be7ecc / c2492cb.
                match proxy::reconcile_pier_managed_networks(&proxy_state).await {
                    Ok((attached, scanned)) => {
                        tracing::info!(
                            "Network reconcile: attached {attached} missing network(s) across {scanned} pier-managed container(s)"
                        );
                    }
                    Err(e) => tracing::warn!("Network reconcile failed: {e}"),
                }
            }

            // Handle the Traefik deploy outcome (status persistence + platform
            // domain wiring) — must run regardless of migration so we don't
            // lose error visibility on a deploy failure.
            match traefik_result {
                Ok(_) => {
                    tracing::info!("Proxy auto-started (Traefik)");
                    if let Ok(db) = proxy_state.db.lock() {
                        let _ = db.execute(
                            "INSERT OR REPLACE INTO settings (key, value) VALUES ('proxy.enabled', 'true')",
                            [],
                        );
                        // Clear any prior auto-start error so the /setup banner
                        // disappears once Traefik is up.
                        let _ = db.execute(
                            "DELETE FROM settings WHERE key IN ('proxy.last_error', 'proxy.last_error_at')",
                            [],
                        );
                    }
                    // Write platform domain config if set. Normalize the stored
                    // value on startup — older installs may have full URLs (with
                    // scheme/path) saved before normalization landed, which
                    // produced an invalid Traefik Host() rule.
                    let normalized = proxy::config::normalize_domain(&proxy_platform_domain);
                    if !normalized.is_empty() {
                        if normalized != proxy_platform_domain {
                            if let Ok(db) = proxy_state.db.lock() {
                                let _ = db.execute(
                                    "INSERT OR REPLACE INTO settings (key, value) VALUES ('proxy.platform_domain', ?1)",
                                    [&normalized],
                                );
                            }
                            tracing::info!(
                                "Platform domain normalized on startup: {proxy_platform_domain} -> {normalized}"
                            );
                        }
                        let (scheme, insecure) = match proxy_tls_mode {
                            config::TlsMode::SelfSigned => ("https", true),
                            config::TlsMode::Off => ("http", false),
                        };
                        let target = format!("{scheme}://host.docker.internal:{proxy_port}");
                        match proxy::config::write_platform_domain_config(
                            &proxy_data_dir,
                            &normalized,
                            &target,
                            insecure,
                        ) {
                            Ok(()) => tracing::info!(
                                "Platform domain bound: {normalized} -> {target} (Traefik dynamic config written)"
                            ),
                            Err(e) => tracing::warn!("Failed to write platform domain config: {e}"),
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("Proxy auto-start failed: {e}");
                    // Persist for /setup banner and operator visibility.
                    // The error message is rendered to the operator verbatim;
                    // pier's deploy_traefik already formats user-facing strings.
                    let msg = e.to_string();
                    let now = chrono::Utc::now().to_rfc3339();
                    if let Ok(db) = proxy_state.db.lock() {
                        let _ = db.execute(
                            "INSERT OR REPLACE INTO settings (key, value) VALUES ('proxy.last_error', ?1)",
                            [&msg],
                        );
                        let _ = db.execute(
                            "INSERT OR REPLACE INTO settings (key, value) VALUES ('proxy.last_error_at', ?1)",
                            [&now],
                        );
                    }
                }
            }

            // Domains of RabbitMQ used to route to its AMQP port instead of the
            // management UI. Rewrite their routes once Pier knows better; a
            // route already right is left as it is.
            let rabbits: Vec<String> = proxy_state
                .db
                .lock()
                .ok()
                .and_then(|db| {
                    let mut stmt = db
                        .prepare(
                            "SELECT DISTINCT s.id FROM services s JOIN domains d ON d.service_id = s.id
                             WHERE s.catalog_id = 'rabbitmq' AND d.is_active = 1",
                        )
                        .ok()?;
                    let ids = stmt
                        .query_map([], |row| row.get(0))
                        .ok()?
                        .filter_map(Result::ok)
                        .collect();
                    Some(ids)
                })
                .unwrap_or_default();
            for id in rabbits {
                if let Err(e) = api::domains::regenerate_for_service_routed(&proxy_state, &id).await
                {
                    tracing::warn!("Rewriting the RabbitMQ route of {id}: {e:?}");
                }
            }

            // Started only after the boot-time deploy so it never races it.
            proxy::watchdog::start(proxy_state.clone());
        });
    }

    // Build router: UI + API
    // Docker cleanup is owned by the unified scheduler now (the
    // 'sched-cleanup-default' row seeded by migration 49). Operators can
    // re-tune cadence + prune flags via the Schedules UI; settings keys
    // remain readable for back-compat but no longer drive a separate loop.

    // Auth audit log retention: daily sweep of old `auth_events` rows. Two
    // thresholds — `audit.retention_days` (default 90) and
    // `audit.retention_days_sensitive` (default 365 for password/2FA/setup events).
    {
        let s = state.clone();
        supervise::spawn("audit_retention", move || {
            let s = s.clone();
            async move {
                // First tick after 1 hour so we don't compete with startup work.
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                loop {
                    let (n, ns) = auth::audit::retention_sweep(&s);
                    if n + ns > 0 {
                        tracing::info!(
                            "audit retention: pruned {n} normal + {ns} sensitive auth_events rows"
                        );
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(86400)).await;
                }
            }
        });
    }

    // Peer-core heartbeat: refresh status for every registered federated core.
    api::servers::spawn_heartbeat_task(state.clone());

    // Drop orphan registry tarballs from a publish that crashed between
    // FS write and DB insert. Best-effort; never fails startup.
    {
        let s = state.clone();
        tokio::spawn(async move {
            if let Err(e) = registry::storage::gc_orphans(&s).await {
                tracing::warn!("registry: orphan gc skipped: {e:#}");
            }
        });
    }

    // Sweep expired `npm login --auth-type=web` sessions every 5 minutes.
    api::npm_web_login::spawn_sweep_task(state.clone());

    // Sweep expired / absolute-lifetime-exceeded panel session rows every 15 min.
    auth::middleware::spawn_session_gc_task(state.clone());

    // Upstream-proxy LRU GC. No-ops when proxy is disabled or
    // `registry.proxy.max_cache_size_mb = 0` (unlimited).
    registry::upstream::spawn_gc_task(state.clone());

    let app = ui::ui_router(state.clone())
        .merge(api::api_router(state.clone()))
        // Embedded npm-compatible registry. Lives outside `/api/v1/` because
        // npm clients expect `<registry-url>/{package}` to be the canonical
        // packument path — they don't accept extra prefixes.
        .nest("/registry/npm", api::npm::router(state.clone()))
        // Method, matched route, status and latency of every request (see
        // `request_log` for why the raw path is never logged).
        .layer(axum::middleware::from_fn(request_log::log_requests))
        // Resolve the request locale (Accept-Language → compiled-in locales) and
        // bind it to a task-local for every downstream handler. Outermost layer
        // so the binding is live before auth middleware and page rendering run.
        .layer(axum::middleware::from_fn(i18n::locale_layer))
        .with_state(state.clone());

    // Kept past `with_state` so the shutdown path below can still reach the DB.
    let shutdown_state = state;

    // Start server
    let addr_str = config.listen_addr();
    let sock_addr: std::net::SocketAddr = addr_str
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid listen address {addr_str}: {e}"))?;

    match config.tls_mode {
        config::TlsMode::SelfSigned => {
            let tls = tls::load_or_generate_cert(&config).await?;
            tracing::info!("Listening on https://{addr_str} (self-signed TLS)");
            // axum_server has no `with_graceful_shutdown`; shutdown is driven
            // through a Handle instead.
            let handle = axum_server::Handle::new();
            let signal_handle = handle.clone();
            tokio::spawn(async move {
                shutdown_signal().await;
                signal_handle.graceful_shutdown(Some(std::time::Duration::from_secs(15)));
            });
            axum_server::bind_rustls(sock_addr, tls)
                .handle(handle)
                .serve(app.into_make_service_with_connect_info::<std::net::SocketAddr>())
                .await?;
        }
        config::TlsMode::Off => {
            tracing::warn!(
                "TLS DISABLED — listening on http://{addr_str}. Use only behind a TLS-terminating proxy."
            );
            let listener = tokio::net::TcpListener::bind(&addr_str).await?;
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown_signal())
            .await?;
        }
    }

    checkpoint_on_shutdown(&shutdown_state);

    Ok(())
}

/// Resolve once the process is asked to stop (SIGTERM from systemd, Ctrl-C
/// interactively).
///
/// Without this the process had no signal handler at all, so SIGTERM took its
/// default disposition and killed it outright — no destructors, no chance to
/// flush anything.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                tracing::warn!("Could not install SIGTERM handler: {e}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }

    tracing::info!("Shutdown signal received — draining connections");
}

/// Fold the write-ahead log back into the database file before exiting.
///
/// SQLite only checkpoints when the WAL passes its page threshold, so on a
/// quiet control plane the main file can lag hours behind. That is normally
/// safe — the next open replays the WAL — but it means every restart depends
/// on that replay working, and a WAL that fails validation is discarded whole
/// and without complaint. Checkpointing here makes the on-disk database
/// complete at the moment an upgrade or restart takes the process down, so
/// there is nothing left to replay and nothing left to lose.
fn checkpoint_on_shutdown(state: &state::SharedState) {
    match state.db.lock() {
        Ok(db) => match db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);") {
            Ok(()) => tracing::info!("Database checkpointed — WAL folded into pier.db"),
            Err(e) => tracing::warn!("Checkpoint on shutdown failed: {e}"),
        },
        Err(e) => tracing::warn!("Could not lock DB for shutdown checkpoint: {e}"),
    }
}

/// Hydrate a fresh pier-core DB from a bundle file. Invoked via `--import-bundle`.
/// Exits the process on completion — the server does not start afterward, so the
/// operator can inspect the import result before running pier normally.
///
/// A password-sealed bundle is imported at once when `PIER_TRANSFER_PASSWORD`
/// is set; otherwise it is staged and imported when the operator enters the
/// transfer password on `/setup`.
fn import_bundle_cli(path: &str) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config = PierConfig::from_env();
    tracing::info!(
        "Importing bundle from {path} into {}",
        config.db_path.display()
    );

    crypto::self_check();

    let raw =
        std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("reading bundle {path}: {e}"))?;
    let value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| anyhow::anyhow!("parsing bundle: {e}"))?;

    let bundle: api::promote::PromoteBundle = if transfer::is_sealed(&value) {
        let sealed: transfer::Sealed =
            serde_json::from_value(value).map_err(|e| anyhow::anyhow!("parsing bundle: {e}"))?;
        tracing::info!(
            "Password-protected bundle from server '{}', exported {}, pier v{}",
            sealed.source_server_name,
            sealed.exported_at,
            sealed.pier_version
        );
        let password = std::env::var("PIER_TRANSFER_PASSWORD").unwrap_or_default();
        if password.is_empty() {
            let conn = db::init_db(&config.db_path)?;
            let users: i64 = conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?;
            drop(conn);
            if users > 0 {
                anyhow::bail!(
                    "this panel already has users, so /setup will not ask for the transfer \
                     password. Run again with PIER_TRANSFER_PASSWORD set"
                );
            }
            let at = transfer::stage(&config.data_dir, &sealed)?;
            tracing::info!(
                "Bundle saved as {}. Start Pier, open /setup, create the admin account \
                 and enter the transfer password: the data is imported then.",
                at.display()
            );
            return Ok(());
        }
        let plain = transfer::open(&sealed, &password)?;
        serde_json::from_slice(&plain).map_err(|e| anyhow::anyhow!("parsing bundle: {e}"))?
    } else {
        tracing::warn!(
            "This bundle was made by an older Pier and is not password-protected. \
             Values the old panel encrypted stay unreadable here unless this panel \
             uses the same PIER_SECRET."
        );
        serde_json::from_value(value).map_err(|e| anyhow::anyhow!("parsing bundle: {e}"))?
    };

    tracing::info!(
        "Bundle source: server '{}' (id {}), exported {}, pier v{}",
        bundle.source_server_name,
        bundle.source_server_id,
        bundle.exported_at,
        bundle.pier_version
    );

    let conn = db::init_db(&config.db_path)?;
    let summary = api::promote::import_bundle(&conn, &bundle, &crypto::get_secret_key())?;
    tracing::info!(
        "Import complete: {} rows across {} tables",
        summary.total_rows,
        summary.per_table.len()
    );
    for (table, count) in &summary.per_table {
        tracing::info!("  {table}: {count}");
    }
    for (table, count) in &summary.skipped {
        tracing::warn!("  {table}: {count} skipped (refer to data not in the bundle)");
    }
    Ok(())
}

/// `pier restore <archive>`: put a Pier backup in place of this server's data.
///
/// Paths come from the installation's `.env`, as the service sees them, not
/// from the shell that runs the command.
fn restore_cli(archive: &str) -> Result<()> {
    let archive = std::fs::canonicalize(archive)
        .map_err(|e| anyhow::anyhow!("cannot open {archive}: {e}"))?;
    let env_file = system_backup::installed_env_file()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no Pier installation found (no /opt/pier/.env). Install Pier first, stop it, then restore"
            )
        })?;
    let env_file = std::fs::canonicalize(&env_file)?;
    let text = std::fs::read_to_string(&env_file)
        .map_err(|e| anyhow::anyhow!("reading {}: {e}", env_file.display()))?;
    for (k, v) in system_backup::parse_env_file(&text) {
        std::env::set_var(k, v);
    }
    // Relative paths in .env are relative to the service's working directory,
    // which is the directory of .env.
    if let Some(dir) = env_file.parent() {
        std::env::set_current_dir(dir)?;
    }
    let config = PierConfig::from_env();

    if let Err(e) = std::net::TcpListener::bind(config.listen_addr()) {
        if e.kind() == std::io::ErrorKind::AddrInUse {
            anyhow::bail!(
                "Pier is running (port {} is in use). Stop it first: systemctl stop pier",
                config.port
            );
        }
    }

    let targets = system_backup::Targets {
        data_dir: config.data_dir.clone(),
        db_path: config.db_path.clone(),
        tls_dir: config.tls_cert_dir.clone(),
        env_file: env_file.clone(),
    };
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let done = system_backup::restore(&archive, &targets, &stamp)?;

    println!(
        "Restored a backup of Pier {} made {}:",
        done.pier_version, done.created_at
    );
    for p in &done.restored {
        println!("  {}", p.display());
    }
    if !done.kept.is_empty() {
        println!("The previous files are kept:");
        for p in &done.kept {
            println!("  {}", p.display());
        }
    }

    // The restored .env may point Pier at another data directory.
    let restored_env = std::fs::read_to_string(&env_file).unwrap_or_default();
    if let Some((_, dir)) = system_backup::parse_env_file(&restored_env)
        .into_iter()
        .find(|(k, _)| k == "PIER_DATA_DIR")
    {
        let same = std::fs::canonicalize(&dir).ok() == std::fs::canonicalize(&config.data_dir).ok();
        if !same {
            println!(
                "\nWarning: the restored .env sets PIER_DATA_DIR={dir}, but the data was restored to {}. \
                 Edit {} before starting Pier.",
                config.data_dir.display(),
                env_file.display()
            );
        }
    }
    println!(
        "\nNext: systemctl start pier, then redeploy the services \
         (see \"Restoring Pier\" in INSTALL.md)."
    );
    Ok(())
}

/// Detect server geolocation from public IP using ip-api.com (free, no API key).
async fn detect_geolocation(ip: &str) -> anyhow::Result<(String, String, String)> {
    let url = format!("http://ip-api.com/json/{ip}?fields=country,city,countryCode");
    let resp: serde_json::Value = reqwest::get(&url).await?.json().await?;
    let country = resp["country"].as_str().unwrap_or("Unknown").to_string();
    let city = resp["city"].as_str().unwrap_or("Unknown").to_string();
    let code = resp["countryCode"].as_str().unwrap_or("XX").to_string();
    Ok((country, city, code))
}
