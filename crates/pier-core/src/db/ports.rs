use anyhow::{bail, Result};
use rusqlite::Connection;

use super::models::PortAllocation;

/// Docker protocols a `port_allocations.protocol` value publishes: `tcp`,
/// `udp`, or both for `both` (DNS, TURN, HTTP/3 use one port number on each).
/// Every place that builds `"<port>/<proto>"` bindings goes through this, so
/// a `both` row can never reach Docker as `5432/both`. Unknown or empty
/// values mean TCP, which is what every row was before protocols existed.
pub fn docker_protocols(protocol: &str) -> &'static [&'static str] {
    match protocol {
        "udp" => &["udp"],
        "both" => &["tcp", "udp"],
        _ => &["tcp"],
    }
}

/// Ask the host whether a port can actually be bound right now.
///
/// `port_allocations` only knows what Pier itself handed out. Anything else
/// holding a port — a container left over from a deleted service, a system
/// daemon, a stack someone deployed outside Pier — is invisible to it, and the
/// deploy finds out only when `docker compose up` fails to create the
/// container. This is the same pre-flight the public-port toggle already does
/// in [`crate::docker::recreate`].
///
/// Both addresses are probed on purpose. Pier publishes private ports on
/// `127.0.0.1` and public ones on `0.0.0.0`, and `TcpListener::bind` sets
/// `SO_REUSEADDR`, so a wildcard-only probe can bind successfully alongside a
/// loopback-bound holder and report a taken port as free.
///
/// `PermissionDenied` counts as free: it means the port is privileged and
/// *we* may not bind it, but docker-proxy runs as root and still can.
fn host_port_free(port: u16) -> bool {
    use std::net::{Ipv4Addr, TcpListener};

    for addr in [Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED] {
        match TcpListener::bind((addr, port)) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {}
            Err(_) => return false,
        }
    }
    true
}

/// Check candidate ports against this host before handing them out.
///
/// Only meaningful when the port will be published on the machine running
/// this code. Cross-server cluster nodes publish elsewhere, so they pass
/// `None` to [`allocate_ports`] instead — probing locally would both reject
/// ports that are free on the target and accept ones that are taken there.
pub struct HostProbe<'a> {
    /// Ports the caller already owns and is about to re-take.
    ///
    /// `load_balance` frees a service's allocations and immediately
    /// reallocates; its own containers are still running and still holding
    /// those ports, so without this the service would be handed different
    /// ports on every call. Mirrors `our_host_ports` in `docker::recreate`.
    pub exempt: &'a [u16],
}

/// Resolve the host ports a `[compose]` catalog template asks for (its
/// `port` / `*_port` form fields) **without** recording them in
/// `port_allocations` — those stacks keep publishing exactly what their
/// template writes. Without this the form default (`3000`, `8055`, …) went
/// into the YAML verbatim and `docker compose up` failed when anything else
/// already held it.
///
/// `wanted[i] = (port, explicit)`. An explicit port (the operator typed a value
/// other than the default) must be free or this bails, like an override in
/// [`allocate_ports`]. A default that is taken falls back to the first free
/// port in `[start, end)`.
pub fn pick_free_host_ports(
    conn: &Connection,
    wanted: &[(u16, bool)],
    start: u16,
    end: u16,
    host_probe: Option<HostProbe<'_>>,
) -> Result<Vec<u16>> {
    let mut stmt = conn.prepare("SELECT host_port FROM port_allocations ORDER BY host_port")?;
    let all_used: Vec<u16> = stmt
        .query_map([], |row| row.get::<_, i64>(0).map(|p| p as u16))?
        .filter_map(|r| r.ok())
        .collect();
    let host_taken = |p: u16| match &host_probe {
        Some(probe) => !probe.exempt.contains(&p) && !host_port_free(p),
        None => false,
    };
    let mut chosen: Vec<u16> = Vec::with_capacity(wanted.len());
    let is_used = |p: u16, chosen: &[u16]| {
        all_used.binary_search(&p).is_ok() || chosen.contains(&p) || host_taken(p)
    };

    for &(port, explicit) in wanted {
        if !is_used(port, &chosen) {
            chosen.push(port);
            continue;
        }
        if explicit {
            if all_used.binary_search(&port).is_ok() || chosen.contains(&port) {
                bail!(
                    "Requested host port {port} is already in use by another Pier \
                     allocation; pick a different one or leave the default."
                );
            }
            bail!(
                "Requested host port {port} is held by a process outside Pier. \
                 Free it (e.g. `sudo ss -tlnp '( sport = :{port} )'`) or pick a \
                 different port."
            );
        }
        let mut p = start;
        loop {
            if p >= end {
                bail!("Not enough free ports in pool range {start}-{end}");
            }
            if !is_used(p, &chosen) {
                break;
            }
            p += 1;
        }
        chosen.push(p);
    }
    Ok(chosen)
}

/// Allocate N free host ports for a service, one per `port_specs` entry.
///
/// Per-port resolution order:
///   1. If `host_port_overrides[i] = Some(p)` and `p` is free → use `p`. If
///      `p` is taken, bail — the operator explicitly asked for it.
///   2. Otherwise, try the **standard port** = container_port (e.g. 5432 for
///      Postgres). If free and ≥ 1024 (avoid privileged-port range) → use it.
///      This gives `psql -h host -p 5432` ergonomics on first deploy.
///   3. Otherwise, scan `[start, end)` for the next free port and pick it.
///
/// Earlier this function always picked from `[start, end)` to reserve
/// standard ports for an in-process Traefik TCP proxy. After the Round 1-2
/// public-access refactor, raw-TCP exposure is direct docker port binding
/// (not Traefik), so there's no reason to lock standard ports any more.
///
/// `host_port_overrides`, when non-empty, must have exactly `port_specs.len()`
/// entries — one per port spec. Pass an empty slice for "auto for all".
///
/// `pool_only` skips step 2 (the standard-port shortcut) and allocates strictly
/// from `[start, end)`. Cross-server CLUSTER nodes MUST use this: their published
/// ports have to land in the mesh firewall band (the pool range), otherwise a
/// node can't reach its own published port for replica-set/sentinel self-checks.
#[allow(clippy::too_many_arguments)]
pub fn allocate_ports(
    conn: &Connection,
    service_id: &str,
    port_specs: &[(String, u16)], // (port_name, container_port)
    start: u16,
    end: u16,
    host_port_overrides: &[Option<u16>],
    pool_only: bool,
    host_probe: Option<HostProbe<'_>>,
) -> Result<Vec<PortAllocation>> {
    let count = port_specs.len();
    if count == 0 {
        return Ok(Vec::new());
    }
    if !host_port_overrides.is_empty() && host_port_overrides.len() != count {
        bail!(
            "host_port_overrides length ({}) must match port_specs length ({count})",
            host_port_overrides.len()
        );
    }

    // Snapshot every currently-allocated host port (across all services) so
    // step 2 can check "is 5432 free?" without another query per spec.
    let mut stmt = conn.prepare("SELECT host_port FROM port_allocations ORDER BY host_port")?;
    let all_used: Vec<u16> = stmt
        .query_map([], |row| row.get::<_, i64>(0).map(|p| p as u16))?
        .filter_map(|r| r.ok())
        .collect();

    // DB first (cheap, in memory), host probe only for what the DB thinks is
    // free — so scanning the pool does not syscall over ports we already know
    // are taken.
    let host_taken = |p: u16| match &host_probe {
        Some(probe) => !probe.exempt.contains(&p) && !host_port_free(p),
        None => false,
    };
    let is_port_used = |p: u16| all_used.binary_search(&p).is_ok() || host_taken(p);

    let mut free = Vec::with_capacity(count);
    let mut newly_allocated: Vec<u16> = Vec::with_capacity(count);

    for (i, (_port_name, container_port)) in port_specs.iter().enumerate() {
        let override_value = host_port_overrides.get(i).copied().flatten();
        let chosen = match override_value {
            Some(requested) => {
                // Split by who holds it: one is fixable inside Pier, the other
                // needs the operator to go look at the host.
                if all_used.binary_search(&requested).is_ok()
                    || newly_allocated.contains(&requested)
                {
                    bail!(
                        "Requested host port {requested} is already in use by another Pier \
                         allocation; pick a different one or leave empty for auto."
                    );
                }
                if host_taken(requested) {
                    bail!(
                        "Requested host port {requested} is held by a process outside Pier. \
                         Free it (e.g. `sudo ss -tlnp '( sport = :{requested} )'`) or pick a \
                         different port."
                    );
                }
                requested
            }
            None => {
                let standard = *container_port;
                if !pool_only
                    && standard >= 1024
                    && !is_port_used(standard)
                    && !newly_allocated.contains(&standard)
                {
                    standard
                } else {
                    // Pool fallback — scan [start, end) for the next free slot.
                    let mut p = start;
                    loop {
                        if p >= end {
                            bail!("Not enough free ports in pool range {start}-{end}");
                        }
                        if !is_port_used(p) && !newly_allocated.contains(&p) {
                            break p;
                        }
                        p += 1;
                    }
                }
            }
        };
        free.push(chosen);
        newly_allocated.push(chosen);
    }

    let mut allocations = Vec::with_capacity(count);
    for (i, (port_name, container_port)) in port_specs.iter().enumerate() {
        let id = uuid::Uuid::new_v4().to_string();
        let host_port = free[i];

        conn.execute(
            "INSERT INTO port_allocations (id, service_id, port_name, host_port, container_port, protocol, is_public)
             VALUES (?1, ?2, ?3, ?4, ?5, 'tcp', 0)",
            rusqlite::params![id, service_id, port_name, host_port as i64, *container_port as i64],
        )?;

        allocations.push(PortAllocation {
            id,
            service_id: service_id.to_string(),
            port_name: port_name.clone(),
            host_port: host_port as i64,
            container_port: *container_port as i64,
            protocol: "tcp".to_string(),
            is_public: false,
            public_port: None,
            created_at: String::new(),
            compose_service: None,
        });
    }

    Ok(allocations)
}

/// Free all port allocations for a service.
pub fn free_ports(conn: &Connection, service_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM port_allocations WHERE service_id = ?1",
        [service_id],
    )?;
    Ok(())
}

/// Get all port allocations for a service.
///
/// Rows are returned in a deterministic order: by `compose_service` (NULLs
/// first — single-service catalog deployments) then by `port_name`. Without
/// the ORDER BY clause SQLite returns rows in `rowid` order, and after
/// commit b84aa79 (UPSERT keyed by `compose_service`) the rowid of existing
/// multi-service compose stacks no longer matches the order they appear in
/// `docker-compose.yml` — the UI's Ports list visibly reshuffled between
/// loads. Alphabetical by compose_service is stable and good enough for the
/// common case; callers that need YAML-declaration order should re-sort
/// against `services.compose_content` after the fact.
pub fn get_ports(conn: &Connection, service_id: &str) -> Result<Vec<PortAllocation>> {
    let mut stmt = conn.prepare(
        "SELECT id, service_id, port_name, host_port, container_port, protocol, is_public, public_port, created_at, compose_service
         FROM port_allocations WHERE service_id = ?1
         ORDER BY compose_service IS NULL DESC, compose_service ASC, port_name ASC",
    )?;

    let ports = stmt
        .query_map([service_id], |row| {
            Ok(PortAllocation {
                id: row.get(0)?,
                service_id: row.get(1)?,
                port_name: row.get(2)?,
                host_port: row.get(3)?,
                container_port: row.get(4)?,
                protocol: row.get(5)?,
                is_public: row.get::<_, i64>(6)? != 0,
                public_port: row.get(7)?,
                created_at: row.get(8)?,
                compose_service: row.get(9)?,
            })
        })?
        .filter_map(|r| r.ok())
        .collect();

    Ok(ports)
}

/// Set public visibility for all ports of a service.
#[allow(dead_code)]
pub fn set_ports_public(conn: &Connection, service_id: &str, is_public: bool) -> Result<()> {
    conn.execute(
        "UPDATE port_allocations SET is_public = ?1 WHERE service_id = ?2",
        rusqlite::params![is_public as i64, service_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema;

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory db");
        schema::run_migrations(&conn).expect("migrations");
        conn.execute(
            "INSERT INTO services (id, name, service_type) VALUES ('svc-1', 'flowfin', 'compose')",
            [],
        )
        .expect("seed service");
        conn
    }

    fn insert_alloc(
        conn: &Connection,
        id: &str,
        port_name: &str,
        host: i64,
        compose_service: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO port_allocations \
             (id, service_id, port_name, host_port, container_port, protocol, is_public, public_port, compose_service) \
             VALUES (?1, 'svc-1', ?2, ?3, ?3, 'tcp', 0, NULL, ?4)",
            rusqlite::params![id, port_name, host, compose_service],
        )
        .expect("insert alloc");
    }

    /// Compose-template port fields: a free default stays, a taken default
    /// moves to the pool, a taken explicit port is refused, and two fields of
    /// one template never get the same port. Nothing is written to the table.
    #[test]
    fn pick_free_host_ports_resolves_compose_template_fields() {
        let conn = test_conn();
        insert_alloc(&conn, "p1", "primary", 3000, None);
        insert_alloc(&conn, "p2", "port-1", 10000, None);

        let got = pick_free_host_ports(&conn, &[(3000, false), (2222, false)], 10000, 10100, None)
            .unwrap();
        assert_eq!(
            got,
            vec![10001, 2222],
            "taken default → first free pool port"
        );

        let got = pick_free_host_ports(&conn, &[(3000, false), (3000, false)], 10000, 10100, None)
            .unwrap();
        assert_eq!(got, vec![10001, 10002], "two fields never share a port");

        assert!(pick_free_host_ports(&conn, &[(3000, true)], 10000, 10100, None).is_err());
        assert_eq!(
            pick_free_host_ports(&conn, &[(4000, true)], 10000, 10100, None).unwrap(),
            vec![4000]
        );

        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM port_allocations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2, "nothing is recorded");
    }

    #[test]
    fn docker_protocols_never_yields_both() {
        assert_eq!(docker_protocols("tcp"), &["tcp"]);
        assert_eq!(docker_protocols("udp"), &["udp"]);
        assert_eq!(docker_protocols("both"), &["tcp", "udp"]);
        assert_eq!(docker_protocols(""), &["tcp"]);
        assert_eq!(docker_protocols("weird"), &["tcp"]);
    }

    #[test]
    fn get_ports_stable_alphabetical_order_by_compose_service() {
        let conn = test_conn();
        // Insert in REVERSE order so naive rowid-sort would put max-bot first.
        // The ORDER BY in get_ports must override that and return api first.
        insert_alloc(&conn, "p2", "primary", 3054, Some("max-bot"));
        insert_alloc(&conn, "p1", "primary", 3050, Some("api"));

        let rows = get_ports(&conn, "svc-1").expect("get_ports");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].compose_service.as_deref(), Some("api"));
        assert_eq!(rows[0].host_port, 3050);
        assert_eq!(rows[1].compose_service.as_deref(), Some("max-bot"));
        assert_eq!(rows[1].host_port, 3054);
    }

    #[test]
    fn get_ports_legacy_null_compose_service_sorted_by_port_name() {
        let conn = test_conn();
        // Single-container service (catalog or pre-b84aa79): every row has
        // compose_service = NULL. Fall back to port_name for stable order.
        insert_alloc(&conn, "p1", "primary", 4471, None);
        insert_alloc(&conn, "p2", "port-1", 1883, None);

        let rows = get_ports(&conn, "svc-1").expect("get_ports");
        assert_eq!(rows.len(), 2);
        // "port-1" sorts before "primary" alphabetically.
        assert_eq!(rows[0].port_name, "port-1");
        assert_eq!(rows[1].port_name, "primary");
    }

    // ─── allocate_ports: standard-first + optional override ──────────────

    fn seed_alt_service(conn: &Connection, id: &str) {
        conn.execute(
            "INSERT INTO services (id, name, service_type) VALUES (?1, ?1, 'compose')",
            [id],
        )
        .expect("seed alt service");
    }

    #[test]
    fn allocate_standard_port_when_free() {
        // Brand-new postgres: container_port=5432, no one holds 5432 yet →
        // host_port=5432 (NOT a number from the 10000+ pool). Round 5 fix.
        let conn = test_conn();
        let specs = vec![("primary".to_string(), 5432u16)];
        let allocs = allocate_ports(&conn, "svc-1", &specs, 10000, 20000, &[], false, None)
            .expect("allocate");
        assert_eq!(allocs.len(), 1);
        assert_eq!(
            allocs[0].host_port, 5432,
            "standard port must be picked when free"
        );
    }

    #[test]
    fn allocate_falls_back_to_pool_when_standard_taken() {
        // Two postgres services in a row. First gets 5432; second can't, so
        // falls back to the first free slot in the pool (10000).
        let conn = test_conn();
        seed_alt_service(&conn, "svc-2");

        let specs = vec![("primary".to_string(), 5432u16)];
        let first = allocate_ports(&conn, "svc-1", &specs, 10000, 20000, &[], false, None).unwrap();
        assert_eq!(first[0].host_port, 5432);

        let second =
            allocate_ports(&conn, "svc-2", &specs, 10000, 20000, &[], false, None).unwrap();
        assert_eq!(
            second[0].host_port, 10000,
            "second standard-port request must fall through to pool start"
        );
    }

    #[test]
    fn allocate_honours_explicit_override() {
        // Operator explicitly asked for host_port=15432 → it's free, give it.
        let conn = test_conn();
        let specs = vec![("primary".to_string(), 5432u16)];
        let allocs = allocate_ports(
            &conn,
            "svc-1",
            &specs,
            10000,
            20000,
            &[Some(15432)],
            false,
            None,
        )
        .expect("allocate");
        assert_eq!(allocs[0].host_port, 15432);
    }

    #[test]
    fn allocate_errors_when_override_taken() {
        // Standard 5432 already taken by an existing allocation; operator
        // explicitly requests 5432 for a NEW service → bail (not silently
        // fall through to pool — they asked for THIS port).
        let conn = test_conn();
        seed_alt_service(&conn, "svc-2");
        let specs = vec![("primary".to_string(), 5432u16)];
        allocate_ports(&conn, "svc-1", &specs, 10000, 20000, &[], false, None).unwrap();

        let err = allocate_ports(
            &conn,
            "svc-2",
            &specs,
            10000,
            20000,
            &[Some(5432)],
            false,
            None,
        )
        .expect_err("must bail");
        assert!(
            err.to_string().contains("already in use"),
            "error must mention the conflict, got: {err}"
        );
    }

    #[test]
    fn allocate_skips_standard_below_1024() {
        // Privileged ports (<1024) need root to bind. Even if container_port=80
        // is "free" by DB lookup, don't try to give it as host_port — go to
        // the pool. Otherwise docker-proxy startup would fail on a non-root
        // pier-core.
        let conn = test_conn();
        let specs = vec![("primary".to_string(), 80u16)];
        let allocs =
            allocate_ports(&conn, "svc-1", &specs, 10000, 20000, &[], false, None).unwrap();
        assert!(
            allocs[0].host_port >= 10000,
            "privileged container port must NOT be picked; got {}",
            allocs[0].host_port
        );
    }

    // ─── allocate_ports: the host, not just the DB ───────────────────────

    /// Bind a real port and hand back both the listener (keep it alive) and
    /// the port number, so the assertions carry no magic numbers.
    fn hold_a_port() -> (std::net::TcpListener, u16) {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
        let port = l.local_addr().expect("local_addr").port();
        (l, port)
    }

    #[test]
    fn allocate_skips_port_held_outside_pier() {
        // The port is free as far as `port_allocations` is concerned — nothing
        // in the DB mentions it — but something on the host is listening. This
        // is the shape of the failure it was written for: an orphaned
        // container from a deleted service still holding 6379, so the deploy
        // died at container start with "port is already allocated".
        let conn = test_conn();
        let (_listener, held) = hold_a_port();

        let specs = vec![("primary".to_string(), held)];
        let allocs = allocate_ports(
            &conn,
            "svc-1",
            &specs,
            held, // pool starts *at* the held port, so the scan must step over it
            held + 50,
            &[],
            false,
            Some(HostProbe { exempt: &[] }),
        )
        .expect("allocate");

        assert_ne!(
            allocs[0].host_port, held as i64,
            "a port held on the host must not be handed out"
        );
        assert!(allocs[0].host_port > held as i64);
    }

    #[test]
    fn allocate_errors_when_requested_port_held_outside_pier() {
        // Explicit operator request for a port the host will not give us. The
        // message has to say the holder is outside Pier — "in use by another
        // allocation" would send them looking through the panel for a service
        // that isn't there.
        let conn = test_conn();
        let (_listener, held) = hold_a_port();

        let specs = vec![("primary".to_string(), 5432u16)];
        let err = allocate_ports(
            &conn,
            "svc-1",
            &specs,
            10000,
            20000,
            &[Some(held)],
            false,
            Some(HostProbe { exempt: &[] }),
        )
        .expect_err("must bail");

        let msg = err.to_string();
        assert!(
            msg.contains("outside Pier"),
            "error must name the holder, got: {msg}"
        );
    }

    #[test]
    fn allocate_reuses_exempt_port_the_caller_already_holds() {
        // `load_balance` frees a service's rows and immediately reallocates
        // while its own containers are still up and holding those ports.
        // Without the exemption the probe reads them as taken and the service
        // silently moves to different ports.
        let conn = test_conn();
        let (_listener, held) = hold_a_port();

        let specs = vec![("primary".to_string(), held)];
        let allocs = allocate_ports(
            &conn,
            "svc-1",
            &specs,
            10000,
            20000,
            &[],
            false,
            Some(HostProbe { exempt: &[held] }),
        )
        .expect("allocate");

        assert_eq!(
            allocs[0].host_port, held as i64,
            "an exempt port must still be re-taken by its owner"
        );
    }

    // ─── migration 71: duplicate port rows ───────────────────────────────

    fn insert_full(
        conn: &Connection,
        id: &str,
        port_name: &str,
        host: i64,
        container: i64,
        public_port: Option<i64>,
        compose_service: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO port_allocations              (id, service_id, port_name, host_port, container_port, protocol, is_public, public_port, compose_service)              VALUES (?1, 'svc-1', ?2, ?3, ?4, 'tcp', ?5, ?6, ?7)",
            rusqlite::params![
                id,
                port_name,
                host,
                container,
                public_port.is_some() as i64,
                public_port,
                compose_service
            ],
        )
        .expect("insert alloc");
    }

    fn names_and_public(conn: &Connection) -> Vec<(String, bool, Option<i64>)> {
        let mut stmt = conn
            .prepare(
                "SELECT port_name, is_public, public_port FROM port_allocations                  WHERE service_id = 'svc-1' ORDER BY rowid",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?)))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect()
    }

    #[test]
    fn dedupe_migration_drops_phantom_port_row_and_keeps_public_flag() {
        let conn = test_conn();
        // The db-postgresql shape: private `primary` plus a public `port-1`
        // parsed from the catalog's second compose line for the same 5432.
        insert_full(&conn, "p1", "primary", 10000, 5432, None, None);
        insert_full(&conn, "p2", "port-1", 5432, 5432, Some(5432), None);
        conn.execute_batch(schema::DEDUPE_PORT_ROWS_SQL).unwrap();
        assert_eq!(
            names_and_public(&conn),
            vec![("primary".to_string(), true, Some(5432))]
        );
    }

    #[test]
    fn dedupe_migration_keeps_distinct_container_ports() {
        let conn = test_conn();
        insert_full(&conn, "p1", "primary", 4471, 4471, Some(4471), None);
        insert_full(&conn, "p2", "port-1", 1883, 1883, None, None);
        conn.execute_batch(schema::DEDUPE_PORT_ROWS_SQL).unwrap();
        assert_eq!(names_and_public(&conn).len(), 2);
    }

    #[test]
    fn dedupe_migration_keeps_replicas_and_compose_services() {
        let conn = test_conn();
        insert_full(&conn, "r1", "replica_1", 7000, 5432, None, None);
        insert_full(&conn, "r2", "replica_2", 7001, 5432, None, None);
        insert_full(&conn, "a", "primary", 3050, 80, None, Some("api"));
        insert_full(&conn, "b", "primary", 3054, 80, None, Some("web"));
        conn.execute_batch(schema::DEDUPE_PORT_ROWS_SQL).unwrap();
        assert_eq!(names_and_public(&conn).len(), 4);
    }

    #[test]
    fn dedupe_migration_keeps_existing_public_primary() {
        let conn = test_conn();
        insert_full(&conn, "p1", "primary", 10000, 5432, Some(7732), None);
        insert_full(&conn, "p2", "port-1", 5432, 5432, Some(5432), None);
        conn.execute_batch(schema::DEDUPE_PORT_ROWS_SQL).unwrap();
        assert_eq!(
            names_and_public(&conn),
            vec![("primary".to_string(), true, Some(7732))]
        );
    }
}
