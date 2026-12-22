#!/usr/bin/env bash
# Tests for scripts/pier-maintenance.sh. Runs without root: every system
# command is a stub that logs its arguments. Usage: bash scripts/tests/maintenance_test.sh
set -u

DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SCRIPT="${DIR}/../pier-maintenance.sh"
FX="${DIR}/fixtures"
FAILS=0

check() { # name, expected, actual
    if [[ "$2" == "$3" ]]; then
        echo "ok   $1"
    else
        echo "FAIL $1"
        echo "     expected: $2"
        echo "     actual:   $3"
        FAILS=$((FAILS + 1))
    fi
}
has() { grep -qF -- "$2" "$1" && echo yes || echo no; }

# ── Package selection ────────────────────────────────────────────────────────
select_pkgs() { # mode, simulation, policy
    # shellcheck disable=SC1090
    (PIER_MAINTENANCE_LIB=1 source "$SCRIPT" && select_os_packages "$1" "$3" <"$2")
}
check "all: 17 OS packages on 26.04" 17 "$(select_pkgs all "$FX/inst-2604.txt" /dev/null | wc -l)"
check "all: no Docker packages" 0 "$(select_pkgs all "$FX/inst-2604.txt" /dev/null | grep -cE '^(docker|containerd)')"
check "all: exact version" "base-files=14ubuntu6.3" "$(select_pkgs all "$FX/inst-2604.txt" /dev/null | head -1)"
check "all: third-party repo skipped" 6 "$(select_pkgs all "$FX/inst-2404.txt" /dev/null | wc -l)"
check "security: nothing on 26.04" 0 "$(select_pkgs security "$FX/inst-2604.txt" /dev/null | wc -l)"
# shellcheck disable=SC1090
check "security: superseded fix is picked" "openssl=3.0.13-0ubuntu3.6" "$(printf '%s\n' \
    'Inst openssl [3.0.13-0ubuntu3.4] (3.0.13-0ubuntu3.6 Ubuntu:24.04/noble-updates [amd64])' \
    'Inst git [1:2.43.0-1ubuntu7.2] (1:2.43.0-1ubuntu7.3 Ubuntu:24.04/noble-updates [amd64])' \
    | (PIER_MAINTENANCE_LIB=1 source "$SCRIPT" && select_os_packages security "$FX/policy-security.txt"))"

# ── Whole runs against stubs ─────────────────────────────────────────────────
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

setup() {
    find "${TMP:?}" -mindepth 1 -delete
    mkdir -p "$TMP/bin" "$TMP/data" "$TMP/state" "$TMP/fake"
    : >"$TMP/calls"
    cat >"$TMP/bin/apt-get" <<'STUB'
#!/usr/bin/env bash
echo "apt-get $*" >>"$CALLS"
case " $* " in
    *" update "*) [[ ! -e "$FAKE/apt-update-fails" ]] ;;
    *" -s "*) cat "$FAKE/sim" ;;
    *" install "*)
        [[ ! -e "$FAKE/install-fails" ]] || exit 100
        # The package waits for a Docker that never finishes starting.
        if [[ -e "$FAKE/start-hangs" ]]; then
            for _ in {1..100}; do
                [[ -e "$FAKE/docker-stopped" ]] && break
                sleep 0.2
            done
        fi
        if [[ " $* " == *" -f "* ]]; then
            [[ ! -e "$FAKE/repair-fails" ]] || exit 100
            # A package cut off while unpacking is left as it is, with exit code 0.
            sed -i '/^half-installed /!d' "$FAKE/unfinished"
        fi
        if [[ " $* " == *" --reinstall "* ]]; then
            [[ ! -e "$FAKE/repair-fails" ]] || exit 100
            sed -i '/^half-installed /d' "$FAKE/unfinished"
        fi
        echo '5:29.10.2-1~x' >"$FAKE/docker-version"
        cp "$FAKE/running-after" "$FAKE/running" 2>/dev/null || true ;;
esac
STUB
    cat >"$TMP/bin/apt-cache" <<'STUB'
#!/usr/bin/env bash
cat "$FAKE/policy" 2>/dev/null
STUB
    cat >"$TMP/bin/apt-mark" <<'STUB'
#!/usr/bin/env bash
echo "apt-mark $*" >>"$CALLS"
[[ "$1" != showauto ]] || cat "$FAKE/auto" 2>/dev/null
[[ "$1" != showhold ]] || cat "$FAKE/holds" 2>/dev/null
exit 0
STUB
    # Unfinished packages: "status name" lines in $FAKE/unfinished.
    cat >"$TMP/bin/dpkg" <<'STUB'
#!/usr/bin/env bash
echo "dpkg $*" >>"$CALLS"
if [[ -e "$FAKE/dpkg-locked" ]]; then
    rm "$FAKE/dpkg-locked"
    echo 'dpkg: error: dpkg frontend lock was locked by another process with pid 7' >&2
    exit 2
fi
[[ ! -e "$FAKE/configure-fails" ]] || exit 1
[[ ! -e "$FAKE/unfinished" ]] || sed -i '/^half-installed /!d' "$FAKE/unfinished"
STUB
    cat >"$TMP/bin/dpkg-query" <<'STUB'
#!/usr/bin/env bash
pkg="${*: -1}"
[[ "$pkg" == docker-ce && -e "$FAKE/no-docker-ce" ]] && exit 1
[[ "$pkg" == docker-model-plugin ]] && exit 1
case "$*" in
    *binary:Package*) echo 'installed bash'; cat "$FAKE/unfinished" 2>/dev/null ;;
    *Status*) echo installed ;;
    *) cat "$FAKE/docker-version" ;;
esac
STUB
    # Containers: "id name" lines in $FAKE/running; everything known is in
    # $FAKE/known, ids with the restart policy "always" in $FAKE/always.
    cat >"$TMP/bin/docker" <<'STUB'
#!/usr/bin/env bash
echo "docker $*" >>"$CALLS"
[[ ! -e "$FAKE/docker-hangs" ]] || exec sleep 30
case "$1" in
    info) [[ ! -e "$FAKE/docker-down" ]] ;;
    ps)
        [[ ! -e "$FAKE/ps-hangs" ]] || exec sleep 30
        if [[ " $* " == *" -a "* ]]; then
            grep -vxFf "$FAKE/running" "$FAKE/known" || true
        else
            cat "$FAKE/running"
        fi ;;
    inspect)
        id="${*: -1}"
        [[ ! -e "$FAKE/inspect-hangs-$id" ]] || exec sleep 30
        grep -q "^$id " "$FAKE/known" || { echo "error: no such object: $id" >&2; exit 1; }
        if [[ "$*" == *RestartPolicy* ]]; then
            grep -qx "$id" "$FAKE/always" 2>/dev/null && echo always || echo unless-stopped
            exit 0
        fi
        grep -q "^$id " "$FAKE/running" && echo true || echo false ;;
    start)
        [[ ! -e "$FAKE/start-fails" ]] || exit 1
        grep "^$2 " "$FAKE/known" >>"$FAKE/running" ;;
    stop) sed -i "/^$2 /d" "$FAKE/running" ;;
esac
STUB
    cat >"$TMP/bin/systemctl" <<'STUB'
#!/usr/bin/env bash
echo "systemctl $*" >>"$CALLS"
case "$*" in
    "show "*) [[ -e "$FAKE/start-hangs" && ! -e "$FAKE/docker-stopped" ]] && echo activating || echo active ;;
    "stop docker") : >"$FAKE/docker-stopped" ;;
esac
STUB
    chmod +x "$TMP/bin/"*
    echo '5:29.4.1-1~x' >"$TMP/fake/docker-version"
    printf 'aaa web\nbbb db\n' >"$TMP/fake/running"
    printf 'aaa web\nbbb db\nccc stopped-by-admin\n' >"$TMP/fake/known"
    cp "$FX/inst-2404.txt" "$TMP/fake/sim"
}
run() { # action
    env PATH="$TMP/bin:$PATH" CALLS="$TMP/calls" FAKE="$TMP/fake" \
        PIER_DATA_DIR="$TMP/data" PIER_STATE_DIR="$TMP/state" \
        PIER_DISABLED_MARKER="$TMP/disabled" PIER_LOCK_WAIT=1 PIER_DOCKER_WAIT=2 \
        PIER_DOCKER_ANSWER=1 PIER_DOCKER_START_LIMIT=1 PIER_DPKG_WAIT=3 PIER_POLL=1 \
        bash "$SCRIPT" "$1" >"$TMP/out" 2>&1
}
state() { cat "$TMP/state/$1.json" 2>/dev/null; }
is_state() { [[ "$(state "$1")" == *"\"state\":\"$2\""* ]] && echo yes || echo no; }

setup
echo '29.4.1; rm -rf /' >"$TMP/data/docker-update-request"
: >"$TMP/fake/apt-update-fails"
echo 'aaa web' >"$TMP/fake/running-after"
run docker
check "docker: success although apt-get update failed" yes "$(is_state docker success)"
check "docker: request file removed" no "$([[ -e "$TMP/data/docker-update-request" ]] && echo yes || echo no)"
check "docker: container that did not return is started" yes "$(has "$TMP/calls" 'docker start bbb')"
check "docker: running container is left alone" no "$(has "$TMP/calls" 'docker start aaa')"
check "docker: container stopped earlier stays stopped" no "$(has "$TMP/calls" 'docker start ccc')"
check "docker: versions reported" yes "$([[ "$(state docker)" == *'"from":"29.4.1","to":"29.10.2"'* ]] && echo yes || echo no)"
check "docker: nothing left stopped" yes "$([[ "$(state docker)" == *'"not_started":[]'* ]] && echo yes || echo no)"
check "docker: only installed packages" no "$(grep install "$TMP/calls" | grep -q docker-model-plugin && echo yes || echo no)"
check "docker: panel is started" yes "$(has "$TMP/calls" 'systemctl start --no-block pier')"
check "docker: state is valid JSON" yes "$(python3 -m json.tool "$TMP/state/docker.json" >/dev/null 2>&1 && echo yes || echo no)"

setup
echo 'aaa web' >"$TMP/fake/running-after"
: >"$TMP/fake/start-fails"
run docker
check "docker: container that cannot start is named" yes "$([[ "$(state docker)" == *'"not_started":["db"]'* ]] && echo yes || echo no)"

setup
: >"$TMP/fake/running-after"
printf 'aaa web\n' >"$TMP/fake/known"
run docker
check "docker: a removed container is not reported" yes "$([[ "$(state docker)" == *'"not_started":[]'* ]] && echo yes || echo no)"

# Docker itself starts a stopped container with the policy "always" when the
# daemon restarts.
setup
echo ccc >"$TMP/fake/always"
cp "$TMP/fake/known" "$TMP/fake/running-after"
run docker
check "docker: stopped container with restart=always is stopped again" yes "$(has "$TMP/calls" 'docker stop ccc')"
check "docker: containers that ran are not stopped" no "$(grep -E '^docker stop' "$TMP/calls" | grep -qE 'aaa|bbb' && echo yes || echo no)"
check "docker: success after stopping it again" yes "$(is_state docker success)"

setup
: >"$TMP/fake/docker-down"
run docker
check "docker down: failed state" yes "$(is_state docker failed)"
check "docker down: containers that ran are named" yes "$([[ "$(state docker)" == *'"not_started":["web","db"]'* ]] && echo yes || echo no)"
check "docker down: they are in the log too" yes "$(has "$TMP/state/docker.log" 'running before: web db')"
check "docker down: panel is still started" yes "$(has "$TMP/calls" 'systemctl start --no-block pier')"

setup
: >"$TMP/fake/install-fails"
run docker
check "install failure: failed state" yes "$(is_state docker failed)"
check "install failure: panel is still started" yes "$(has "$TMP/calls" 'systemctl start --no-block pier')"

# ── Docker that hangs ────────────────────────────────────────────────────────
setup
: >"$TMP/fake/docker-hangs"
began=$SECONDS
run docker
check "docker hangs: failed state" yes "$(is_state docker failed)"
check "docker hangs: given up in time" yes "$( ((SECONDS - began < 15)) && echo yes || echo no)"

setup
: >"$TMP/fake/start-hangs"
: >"$TMP/fake/docker-down"
began=$SECONDS
run docker
check "docker start hangs: apt is freed by stopping Docker" yes "$(has "$TMP/calls" 'systemctl stop docker')"
check "docker start hangs: given up in time" yes "$( ((SECONDS - began < 15)) && echo yes || echo no)"
check "docker start hangs: containers that ran are named" yes "$([[ "$(state docker)" == *'"not_started":["web","db"]'* ]] && echo yes || echo no)"

setup
run docker
check "docker starts normally: it is not stopped" no "$(has "$TMP/calls" 'systemctl stop docker')"

# A run cut off by a reboot leaves the list of containers behind.
setup
echo bbb >"$TMP/fake/always"
: >"$TMP/fake/docker-down"
run docker
rm "$TMP/fake/docker-down"
echo 'aaa web' >"$TMP/fake/running"
run docker
check "second run: starts what ran before the first" yes "$(has "$TMP/calls" 'docker start bbb')"
check "second run: does not stop it" no "$(has "$TMP/calls" 'docker stop bbb')"
check "second run: success" yes "$(is_state docker success)"
check "second run: the list is used up" no "$([[ -e "$TMP/state/docker-ran" ]] && echo yes || echo no)"

setup
echo 'bbb db' >"$TMP/state/docker-ran"
touch -d '2 days ago' "$TMP/state/docker-ran"
echo 'aaa web' >"$TMP/fake/running"
run docker
check "old list: containers are left as they are" no "$(has "$TMP/calls" 'docker start bbb')"

setup
: >"$TMP/fake/ps-hangs"
run docker
check "containers not known: not reported as a success" yes "$(is_state docker failed)"
check "containers not known: said so" yes "$(has "$TMP/state/docker.json" 'did not answer before')"

setup
echo 'aaa web' >"$TMP/fake/running-after"
: >"$TMP/fake/inspect-hangs-bbb"
run docker
check "container that does not answer is named" yes "$([[ "$(state docker)" == *'"not_started":["db"]'* ]] && echo yes || echo no)"

# Stopped by a reboot while apt is at work.
setup
: >"$TMP/fake/start-hangs"
run docker &
for _ in {1..50}; do
    grep -q ' install ' "$TMP/calls" && break
    sleep 0.1
done
pkill -TERM -f "$SCRIPT docker"
: >"$TMP/fake/docker-stopped"
wait
check "stopped by a reboot: marked as interrupted" yes "$([[ "$(state docker)" == *'"interrupted":true'* ]] && echo yes || echo no)"
check "stopped by a reboot: state is valid JSON" yes "$(python3 -m json.tool "$TMP/state/docker.json" >/dev/null 2>&1 && echo yes || echo no)"

# ── Held Docker packages ─────────────────────────────────────────────────────
setup
printf 'containerd.io\ngit\n' >"$TMP/fake/holds"
run docker
check "held containerd.io: the rest is updated" yes "$(is_state docker success)"
check "held containerd.io: left out" no "$(grep ' install ' "$TMP/calls" | grep -qF containerd.io && echo yes || echo no)"
check "held containerd.io: docker-ce is updated" yes "$(grep ' install ' "$TMP/calls" | grep -qw docker-ce && echo yes || echo no)"

setup
echo containerd.io >"$TMP/fake/holds"
: >"$TMP/fake/install-fails"
run docker
check "held containerd.io blocks: it is named" yes "$([[ "$(state docker)" == *'held'*'containerd.io'* ]] && echo yes || echo no)"

setup
echo docker-ce >"$TMP/fake/holds"
run docker
check "held docker-ce: refused" yes "$(is_state docker failed)"
check "held docker-ce: nothing installed" no "$(has "$TMP/calls" ' install ')"

# ── Installation cut off by a reboot ─────────────────────────────────────────
setup
echo 'half-configured curl' >"$TMP/fake/unfinished"
: >"$TMP/fake/dpkg-locked"
run os-all
check "cut off: finished once dpkg is free" 2 "$(grep -c -- '--configure -a' "$TMP/calls")"
check "cut off: finished before the upgrade is planned" yes "$(grep -E -- '--configure|-s ' "$TMP/calls" | head -1 | grep -qF -- '--configure' && echo yes || echo no)"
check "cut off: updates are installed" yes "$(is_state os-all success)"

setup
echo 'unpacked curl' >"$TMP/fake/unfinished"
: >"$TMP/fake/sim"
run os-all
check "cut off: finishing it counts as a change" no "$([[ "$(state os-all)" == *'"changed":false'* ]] && echo yes || echo no)"

setup
echo 'unpacked curl' >"$TMP/fake/unfinished"
: >"$TMP/fake/configure-fails"
run os-all
check "cut off: apt repairs what dpkg cannot" yes "$(grep -F ' -f ' "$TMP/calls" | grep -qF -- '--no-remove' && echo yes || echo no)"

setup
echo 'half-installed docker-ce' >"$TMP/fake/unfinished"
run docker
check "cut off while unpacking: installed again" yes "$(grep -F -- '--reinstall' "$TMP/calls" | grep -qw docker-ce && echo yes || echo no)"
check "cut off while unpacking: success" yes "$(is_state docker success)"

setup
echo 'half-installed docker-ce' >"$TMP/fake/unfinished"
: >"$TMP/fake/repair-fails"
run docker
check "cut off while unpacking: a failed repair is not a success" yes "$(is_state docker failed)"

# One package that always fails must not keep the others from updating.
setup
echo 'half-configured broken' >"$TMP/fake/unfinished"
: >"$TMP/fake/configure-fails"
: >"$TMP/fake/repair-fails"
run os-all
check "broken package: the others are updated" yes "$(grep ' install ' "$TMP/calls" | grep -qF 'openssl=' && echo yes || echo no)"
check "broken package: reported" yes "$(is_state os-all failed)"

setup
echo 'half-configured docker.io' >"$TMP/fake/unfinished"
: >"$TMP/fake/no-docker-ce"
run os-all
check "docker.io cut off: the command is given" yes "$(has "$TMP/state/os-all.json" 'dpkg --configure -a')"

setup
echo 'half-configured docker-ce' >"$TMP/fake/unfinished"
run os-all
check "Docker cut off: system updates refuse" yes "$(is_state os-all failed)"
check "Docker cut off: they do not finish it" no "$(has "$TMP/calls" '--configure')"
run docker
check "Docker cut off: the Docker update finishes it" yes "$(has "$TMP/calls" '--configure -a')"
check "Docker cut off: success" yes "$(is_state docker success)"

setup
echo 'unpacked docker-ce' >"$TMP/fake/unfinished"
echo docker-ce >"$TMP/fake/holds"
run docker
check "Docker cut off and held: finished" yes "$(is_state docker success)"
check "Docker cut off and held: not upgraded" no "$(has "$TMP/calls" ' install ')"

setup
echo passwd >"$TMP/fake/auto"
run os-all
check "os-all: success" yes "$(is_state os-all success)"
check "os-all: installs the simulated version" yes "$(grep ' install ' "$TMP/calls" | grep -qF 'openssl=3.0.13-0ubuntu3.18' && echo yes || echo no)"
check "os-all: never installs third-party packages" no "$(grep ' install ' "$TMP/calls" | grep -qF 'foo=' && echo yes || echo no)"
check "os-all: never removes packages" yes "$(grep ' install ' "$TMP/calls" | grep -qF -- '--no-remove' && echo yes || echo no)"
check "os-all: auto mark restored" yes "$(grep -E '^apt-mark auto ' "$TMP/calls" | grep -qw passwd && echo yes || echo no)"
check "os-all: manual package stays manual" no "$(grep -E '^apt-mark auto ' "$TMP/calls" | grep -qw openssl && echo yes || echo no)"
check "os-all: containers untouched" no "$(has "$TMP/calls" 'docker ')"

setup
grep '^Inst d' "$FX/inst-2604.txt" >"$TMP/fake/sim"
run os-security
check "os-security: nothing to install is success" yes "$(is_state os-security success)"
check "os-security: nothing changed is reported" yes "$([[ "$(state os-security)" == *'"changed":false'* ]] && echo yes || echo no)"
check "os-security: state is valid JSON" yes "$(python3 -m json.tool "$TMP/state/os-security.json" >/dev/null 2>&1 && echo yes || echo no)"
check "os-security: no install call" no "$(has "$TMP/calls" ' install ')"

setup
: >"$TMP/disabled"
: >"$TMP/data/os-all-request"
run os-all
check "marker: refused" yes "$(is_state os-all failed)"
check "marker: apt not called" no "$(has "$TMP/calls" apt-get)"
check "marker: request consumed" no "$([[ -e "$TMP/data/os-all-request" ]] && echo yes || echo no)"

setup
(
    flock 9
    run os-all
) 9>"$TMP/state/lock"
check "busy: second update fails" yes "$(is_state os-all failed)"
check "busy: apt not called" no "$(has "$TMP/calls" apt-get)"

setup
: >"$TMP/fake/apt-update-fails"
run apt-refresh
check "apt-refresh: reports a failed update" yes "$(is_state apt-refresh failed)"

setup
run 'docker; reboot'
check "unknown action: exit code 2" 2 $?
check "unknown action: nothing called" "" "$(cat "$TMP/calls")"

echo
if ((FAILS)); then
    echo "${FAILS} failed"
    exit 1
fi
echo "all passed"
