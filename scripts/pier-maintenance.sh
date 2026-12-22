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
DOCKER_ANSWER="${PIER_DOCKER_ANSWER:-20}"
DOCKER_START_LIMIT="${PIER_DOCKER_START_LIMIT:-600}"
DPKG_WAIT="${PIER_DPKG_WAIT:-300}"
POLL="${PIER_POLL:-5}"
STATUS="${STATE_DIR}/${ACTION}.json"
LOG="${STATE_DIR}/${ACTION}.log"
# Containers that ran before a Docker update, "id name" per line. Left behind
# by a run that was cut off or lost Docker: the next one starts them.
RAN="${STATE_DIR}/docker-ran"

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

# Messages and EXTRA hold only fixed strings, versions, package and container
# names, none of which can contain quotes or backslashes.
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
    # where the operator reads what went wrong. Not waited for: pier is
    # ordered after Docker, which may never finish starting.
    [[ "$ACTION" == docker ]] && systemctl start --no-block pier >>"$LOG" 2>&1
    if [[ "$STATE" == running ]]; then
        EXTRA+=',"interrupted":true'
        write_status failed "The update was interrupted, see the log"
    fi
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

# Packages whose installation was cut off, for example by a reboot. Must match
# crates/pier-core/src/updates/apt.rs.
unfinished_packages() { # [status]
    dpkg-query -W -f='${db:Status-Status} ${binary:Package}\n' 2>>"$LOG" \
        | awk -v only="${1:-}" '$1 ~ /^(unpacked|half-|triggers-)/ && (!only || $1 == only) { print $2 }'
}
dpkg_locked() {
    local inode
    inode=$(stat -c %i /var/lib/dpkg/lock-frontend 2>/dev/null) && grep -q ":${inode} " /proc/locks
}
docker_unfinished() { grep -qE '^(docker|containerd|runc(:|$))' < <(unfinished_packages); }

# Finish what was cut off: until then apt may refuse to install anything else.
finish_interrupted() {
    local out rc again deadline=$((SECONDS + DPKG_WAIT))
    while :; do
        out=$(dpkg --force-confdef --force-confold --configure -a 2>&1 9>&- | tee -a "$LOG")
        rc=$?
        ((rc == 0)) && break
        # dpkg, unlike apt, does not wait for its lock.
        [[ "$out" == *"locked by another process"* ]] && ((SECONDS < deadline)) || break
        sleep "$POLL"
    done
    [[ -z "$(unfinished_packages)" ]] && return
    # Dependencies that were not unpacked yet, or a package to unpack again.
    apt-get "${APT_OPTS[@]}" -f install -y --no-remove >>"$LOG" 2>&1 9>&-
    # Cut off while unpacking: only installing it again helps, and -f above
    # succeeds without doing that.
    mapfile -t again < <(unfinished_packages half-installed)
    ((${#again[@]})) \
        && apt-get "${APT_OPTS[@]}" install --reinstall -y --no-remove "${again[@]}" >>"$LOG" 2>&1 9>&-
    [[ -z "$(unfinished_packages)" ]]
}

update_os() { # all | security
    local sim policy="" before pkgs=() names=() auto=() pkg rc unfinished deadline=$((SECONDS + DPKG_WAIT))
    # Finishing it restarts every container, which the operator did not ask for.
    while docker_unfinished; do
        # Not cut off, somebody is installing it right now.
        dpkg_locked && ((SECONDS < deadline)) && sleep "$POLL" && continue
        [[ -n "$(docker_version)" ]] \
            && finish failed "An earlier Docker update was cut off. Finish it first with the Update button of Docker"
        finish failed "An earlier Docker update was cut off. Finish it on the server, all containers will restart: sudo dpkg --configure -a"
    done
    write_status running "Refreshing package lists"
    # A broken third-party source must not block updates from the others.
    refresh_lists || log "apt-get update reported errors; continuing with the lists available"

    unfinished=$(unfinished_packages)
    # One package that keeps failing must not hold back the others.
    finish_interrupted || log "an earlier installation could not be finished; continuing with the rest"

    sim=$(apt-get -s --with-new-pkgs upgrade 2>>"$LOG") \
        || finish failed "apt could not plan the upgrade, see the log"
    mapfile -t names < <(awk '$1 == "Inst" { print $2 }' <<<"$sim")
    ((${#names[@]})) && policy=$(apt-cache policy "${names[@]}" 2>>"$LOG")
    mapfile -t pkgs < <(select_os_packages "$1" <(printf '%s\n' "$policy") <<<"$sim")
    if ((!${#pkgs[@]})); then
        [[ -n "$(unfinished_packages)" ]] \
            && finish failed "An earlier installation could not be finished, see the log"
        [[ -n "$unfinished" ]] && finish success "Packages installed"
        EXTRA=',"changed":false'
        finish success "Nothing to install"
    fi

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
    [[ -z "$(unfinished_packages)" ]] \
        || finish failed "The packages are installed, but an earlier installation could not be finished, see the log"
    finish success "Packages installed"
}

docker_version() {
    local v
    v=$(dpkg-query -W -f='${Version}' docker-ce 2>/dev/null)
    v="${v#*:}"
    echo "${v%%-*}"
}

# A daemon that hangs keeps its clients waiting forever.
docker() { timeout -k 5 "$DOCKER_ANSWER" docker "$@"; }

# apt waits until Docker has started, and docker.service sets no time limit
# for that. Stop a start that hangs, so that apt can finish.
watch_docker_start() {
    local since=$SECONDS
    while sleep "$POLL"; do
        [[ "$(systemctl show -p ActiveState --value docker)" == activating ]] || since=$SECONDS
        ((SECONDS - since >= DOCKER_START_LIMIT)) || continue
        log "Docker has not started in ${DOCKER_START_LIMIT} s, stopping it"
        systemctl stop docker >>"$LOG" 2>&1
        since=$SECONDS
    done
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

# Ends the run when Docker is gone, naming every container that ran before.
# Uses the variables of update_docker.
docker_lost() {
    failed=""
    [[ -n "$ran" ]] && failed="\"${ran// /\",\"}\""
    EXTRA=",\"from\":\"${from}\",\"to\":\"$(docker_version)\",\"not_started\":[${failed}]"
    finish failed "Docker does not respond after the update"
}

update_docker() {
    local from pkg pkgs=() holds held=() running stopped="" ran unknown=0 id name out failed="" rc=0 watcher
    write_status running "Refreshing package lists"
    refresh_lists || log "apt-get update reported errors; continuing with the lists available"

    from=$(docker_version)
    [[ -n "$from" ]] || finish failed "Docker was not installed from the Docker package repository"
    holds=$(apt-mark showhold 2>>"$LOG")
    # The list of a run long ago says nothing about what should run now.
    [[ -n "$(find "$RAN" -mmin +1440 2>/dev/null)" ]] && rm -f "$RAN"
    if grep -qx docker-ce <<<"$holds" && [[ ! -e "$RAN" ]] && ! docker_unfinished; then
        finish failed "The docker-ce package is held on this server (apt-mark hold)"
    fi
    running=$(docker ps --no-trunc --format '{{.ID}} {{.Names}}' 2>>"$LOG")
    # 124 and 137: timed out. A Docker that is not running has no containers up.
    case $? in
        0) stopped=$(stopped_always) ;;
        124 | 137) [[ -e "$RAN" ]] || unknown=1 ;;
    esac
    [[ -e "$RAN" ]] && running=$(sort -u "$RAN" - <<<"$running" | grep .)
    [[ -n "$running" ]] && printf '%s\n' "$running" >"$RAN"
    ran=$(awk '{ print $2 }' <<<"$running" | xargs)
    # Logged up front: if Docker does not come back, nothing else knows them.
    log "running before: ${ran}"

    write_status running "Installing Docker, containers are restarting"
    watch_docker_start 9>&- &
    watcher=$!
    finish_interrupted || rc=1
    for pkg in docker-ce docker-ce-cli containerd.io docker-compose-plugin docker-buildx-plugin \
        docker-ce-rootless-extras docker-model-plugin; do
        [[ "$(dpkg-query -W -f='${db:Status-Status}' "$pkg" 2>/dev/null)" == installed ]] || continue
        if grep -qxF "$pkg" <<<"$holds"; then held+=("$pkg"); else pkgs+=("$pkg"); fi
    done
    # A held docker-ce was only to be finished, not upgraded.
    if ! grep -qx docker-ce <<<"$holds"; then
        log "docker ${from}, installing: ${pkgs[*]}; held: ${held[*]:-none}"
        apt-get "${APT_OPTS[@]}" install -y --only-upgrade --no-remove "${pkgs[@]}" >>"$LOG" 2>&1 9>&-
        rc=$?
    fi
    docker_unfinished && rc=1
    kill "$watcher" 2>/dev/null
    wait "$watcher" 2>/dev/null
    EXTRA=",\"from\":\"${from}\",\"to\":\"$(docker_version)\",\"not_started\":[]"

    write_status running "Waiting for Docker"
    systemctl start --no-block docker >>"$LOG" 2>&1
    wait_for_docker || docker_lost

    # Ones stopped earlier stay stopped.
    while read -r id name; do
        [[ -n "$id" ]] || continue
        # Ran before an earlier run that was cut off.
        grep -qxF -- "$id $name" <<<"$running" && continue
        wait_for_docker </dev/null || docker_lost
        is_running "$id" || continue
        log "stopping ${name} again, it was stopped before the update"
        DOCKER_ANSWER=60 docker stop "$id" >>"$LOG" 2>&1 </dev/null
    done <<<"$stopped"

    # Docker brings back containers with a restart policy itself; start the
    # rest of those that ran before.
    while read -r id name; do
        [[ -n "$id" ]] || continue
        wait_for_docker </dev/null || docker_lost
        # Gone together with the daemon (docker run --rm).
        out=$(docker inspect -f '{{.Id}}' "$id" 2>&1 </dev/null) || [[ "${out,,}" != *"no such"* ]] || continue
        is_running "$id" && continue
        log "starting ${name}"
        DOCKER_ANSWER=60 docker start "$id" >>"$LOG" 2>&1 </dev/null
        is_running "$id" || failed+="${failed:+,}\"${name}\""
    done <<<"$running"
    rm -f "$RAN"
    EXTRA=",\"from\":\"${from}\",\"to\":\"$(docker_version)\",\"not_started\":[${failed}]"

    if ((rc)); then
        ((${#held[@]})) && finish failed \
            "apt could not install Docker, packages held with apt-mark hold may be the reason: ${held[*]}"
        finish failed "apt could not install Docker, see the log"
    fi
    ((unknown)) && finish failed \
        "Docker was updated, but it did not answer before the update. Check that all your containers are running"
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
