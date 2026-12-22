#!/usr/bin/env bash
# ============================================================================
# Pier maintenance — installed as /usr/local/sbin/pier-maintenance.
#
# Updates Docker or OS packages when the panel asks. Run as root by
# pier-maintenance@<action>.service; each action has its own request file and
# its own path unit:
#
#   docker       docker-update-request   pier-docker-update.path
#   os-security  os-security-request     pier-os-security.path
#   os-all       os-all-request          pier-os-all.path
#   apt-refresh  apt-refresh-request     pier-apt-refresh.path
#
# Trust boundary, same as pier-update: the panel can only ask for one of these
# fixed actions. The request file's contents are never read, the action comes
# from the unit name, and nothing the pier user can write is executed.
#
# Status and log live in /var/lib/pier-updater/<action>.{json,log}.
# ============================================================================

set -uo pipefail

# Prints name=version for each OS package an `apt-get -s upgrade` (stdin)
# would install. $1: all | security. $2: file with `apt-cache policy` output,
# used to find security releases that a later -updates release superseded.
# Docker packages and third-party repositories are left out. Must match
# crates/pier-core/src/updates/apt.rs.
select_os_packages() {
    awk -v mode="$1" '
        FILENAME != "-" {
            if ($0 ~ /^[^ ].*:$/) { pkg = substr($0, 1, length($0) - 1); newer = 1 }
            else if ($0 ~ /^ \*\*\* /) newer = 0
            else if (newer && $0 ~ /-security/) security[pkg] = 1
            next
        }
        $1 == "Inst" {
            name = $2
            if (name ~ /^(docker|containerd)/ || name == "runc") next
            open = index($0, "(")
            if (!open) next
            rest = substr($0, open + 1)
            if (rest !~ /(^|[ ,])(Ubuntu|Debian|Debian-Security):/) next
            if (mode == "security" && rest !~ /-security/ && !(name in security)) next
            split(rest, part, " ")
            print name "=" part[1]
        }
    ' "$2" -
}

[[ "${PIER_MAINTENANCE_LIB:-0}" == "1" ]] && return 0

ACTION="${1:-}"
case "$ACTION" in
    docker) REQUEST_NAME=docker-update-request ;;
    os-security | os-all | apt-refresh) REQUEST_NAME="${ACTION}-request" ;;
    *)
        echo "usage: pier-maintenance docker|os-security|os-all|apt-refresh" >&2
        exit 2
        ;;
esac

# The overrides are for scripts/tests; the units set none of them.
DATA_DIR="${PIER_DATA_DIR:-/opt/pier/data}"
STATE_DIR="${PIER_STATE_DIR:-/var/lib/pier-updater}"
DISABLED_MARKER="${PIER_DISABLED_MARKER:-/etc/pier/self-update.disabled}"
LOCK_WAIT="${PIER_LOCK_WAIT:-120}"
DOCKER_WAIT="${PIER_DOCKER_WAIT:-120}"
STATUS="${STATE_DIR}/${ACTION}.json"
LOG="${STATE_DIR}/${ACTION}.log"

# First of all: the path unit uses PathExists=, so a request left behind would
# start this again in a loop.
rm -f "${DATA_DIR:?}/${REQUEST_NAME:?}"

mkdir -p "$STATE_DIR"
chmod 755 "$STATE_DIR"
: >"$LOG"
chown root:pier "$LOG" 2>/dev/null || true
chmod 640 "$LOG"
STARTED=$(date -u +%Y-%m-%dT%H:%M:%SZ)
STATE=""
EXTRA=""

# Messages are fixed strings and EXTRA holds only versions and container
# names, neither of which can contain quotes or backslashes.
write_status() {
    STATE="$1"
    printf '{"state":"%s","message":"%s","started_at":"%s","updated_at":"%s"%s}\n' \
        "$1" "$2" "$STARTED" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$EXTRA" >"${STATUS}.tmp"
    chmod 644 "${STATUS}.tmp"
    mv -f "${STATUS}.tmp" "$STATUS"
}
log() { echo "[pier-maintenance] $*" >>"$LOG"; }
finish() {
    log "$1: $2"
    write_status "$1" "$2"
    [[ "$1" == success ]] && exit 0
    exit 1
}
on_exit() {
    # The panel must be up after a Docker update however it ended: it is
    # where the operator reads what went wrong.
    [[ "$ACTION" == docker ]] && systemctl start pier >>"$LOG" 2>&1
    [[ "$STATE" == running ]] && write_status failed "The update was interrupted, see the log"
}
trap on_exit EXIT
trap 'exit 1' TERM INT

if [[ -e "$DISABLED_MARKER" ]]; then
    finish failed "Updates from the panel are turned off on this server"
fi

write_status running "Preparing"
log "${STARTED} — ${ACTION}"

# Shared with pier-update: one update at a time.
exec 9>"${STATE_DIR}/lock"
flock -w "$LOCK_WAIT" 9 || finish failed "Another update is still running"

# NEEDRESTART_MODE=l: list services that use old libraries, restart none.
# Restarting docker.service because of an OS update would stop every container.
export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=l LC_ALL=C
APT_OPTS=(-o DPkg::Lock::Timeout=300 -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold)

refresh_lists() { apt-get "${APT_OPTS[@]}" update >>"$LOG" 2>&1 9>&-; }

update_os() { # all | security
    local sim policy="" before pkgs=() names=() auto=() pkg rc
    write_status running "Refreshing package lists"
    # A broken third-party source must not block updates from the others.
    refresh_lists || log "apt-get update reported errors; continuing with the lists available"

    sim=$(apt-get -s --with-new-pkgs upgrade 2>>"$LOG") \
        || finish failed "apt could not plan the upgrade, see the log"
    mapfile -t names < <(awk '$1 == "Inst" { print $2 }' <<<"$sim")
    ((${#names[@]})) && policy=$(apt-cache policy "${names[@]}" 2>>"$LOG")
    mapfile -t pkgs < <(select_os_packages "$1" <(printf '%s\n' "$policy") <<<"$sim")
    ((${#pkgs[@]})) || finish success "Nothing to install"

    # Keep "installed automatically" as it was; packages the upgrade adds
    # (kernels) are automatic too, so autoremove can clean them up later.
    before=$(apt-mark showauto 2>>"$LOG")
    for pkg in "${pkgs[@]}"; do
        pkg="${pkg%%=*}"
        if grep -qxF -- "$pkg" <<<"$before" || grep -qF -- "Inst ${pkg} (" <<<"$sim"; then
            auto+=("$pkg")
        fi
    done

    write_status running "Installing packages"
    log "installing: ${pkgs[*]}"
    apt-get "${APT_OPTS[@]}" install -y --no-remove "${pkgs[@]}" >>"$LOG" 2>&1 9>&-
    rc=$?
    ((${#auto[@]})) && apt-mark auto "${auto[@]}" >>"$LOG" 2>&1
    ((rc == 0)) || finish failed "apt could not install the packages, see the log"
    finish success "Packages installed"
}

docker_version() {
    local v
    v=$(dpkg-query -W -f='${Version}' docker-ce 2>/dev/null)
    v="${v#*:}"
    echo "${v%%-*}"
}

wait_for_docker() {
    local deadline=$((SECONDS + DOCKER_WAIT))
    until docker info >/dev/null 2>&1; do
        ((SECONDS < deadline)) || return 1
        sleep 1
    done
}

is_running() { [[ "$(docker inspect -f '{{.State.Running}}' "$1" 2>/dev/null)" == true ]]; }

# Lines "id name" of stopped containers with the restart policy "always".
# Docker starts those by itself whenever the daemon restarts.
stopped_always() {
    local id name
    while read -r id name; do
        [[ "$(docker inspect -f '{{.HostConfig.RestartPolicy.Name}}' "$id" 2>/dev/null)" == always ]] \
            && echo "$id $name"
    done < <(docker ps -a --no-trunc --filter status=exited --format '{{.ID}} {{.Names}}' 2>>"$LOG")
}

update_docker() {
    local from pkg pkgs=() running stopped names id name failed="" rc
    write_status running "Refreshing package lists"
    refresh_lists || log "apt-get update reported errors; continuing with the lists available"

    from=$(docker_version)
    [[ -n "$from" ]] || finish failed "Docker was not installed from the Docker package repository"
    for pkg in docker-ce docker-ce-cli containerd.io docker-compose-plugin docker-buildx-plugin \
        docker-ce-rootless-extras docker-model-plugin; do
        [[ "$(dpkg-query -W -f='${db:Status-Status}' "$pkg" 2>/dev/null)" == installed ]] && pkgs+=("$pkg")
    done
    running=$(docker ps --no-trunc --format '{{.ID}} {{.Names}}' 2>>"$LOG")
    stopped=$(stopped_always)
    names=$(awk '{ print $2 }' <<<"$running" | xargs)
    # Logged up front: if Docker does not come back, nothing else knows them.
    log "running before: ${names}"

    write_status running "Installing Docker, containers are restarting"
    log "docker ${from}, installing: ${pkgs[*]}"
    apt-get "${APT_OPTS[@]}" install -y --only-upgrade --no-remove "${pkgs[@]}" >>"$LOG" 2>&1 9>&-
    rc=$?
    EXTRA=",\"from\":\"${from}\",\"to\":\"$(docker_version)\",\"not_started\":[]"

    write_status running "Waiting for Docker"
    systemctl start docker >>"$LOG" 2>&1
    if ! wait_for_docker; then
        [[ -n "$names" ]] && failed="\"${names// /\",\"}\""
        EXTRA=",\"from\":\"${from}\",\"to\":\"$(docker_version)\",\"not_started\":[${failed}]"
        finish failed "Docker did not start after the update"
    fi

    # Ones stopped earlier stay stopped.
    while read -r id name; do
        [[ -n "$id" ]] && is_running "$id" || continue
        log "stopping ${name} again, it was stopped before the update"
        docker stop "$id" >>"$LOG" 2>&1 </dev/null
    done <<<"$stopped"

    # Docker brings back containers with a restart policy itself; start the
    # rest of those that ran before.
    while read -r id name; do
        [[ -n "$id" ]] || continue
        # Gone together with the daemon (docker run --rm).
        docker inspect -f '{{.Id}}' "$id" >/dev/null 2>&1 || continue
        is_running "$id" && continue
        log "starting ${name}"
        docker start "$id" >>"$LOG" 2>&1 </dev/null
        is_running "$id" || failed+="${failed:+,}\"${name}\""
    done <<<"$running"
    EXTRA=",\"from\":\"${from}\",\"to\":\"$(docker_version)\",\"not_started\":[${failed}]"

    ((rc == 0)) || finish failed "apt could not install Docker, see the log"
    finish success "Docker updated"
}

case "$ACTION" in
    docker) update_docker ;;
    os-security) update_os security ;;
    os-all) update_os all ;;
    apt-refresh)
        write_status running "Refreshing package lists"
        refresh_lists || finish failed "apt-get update reported errors, see the log"
        finish success "Package lists refreshed"
        ;;
esac
