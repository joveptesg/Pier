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
exit 0
STUB
    cat >"$TMP/bin/dpkg-query" <<'STUB'
#!/usr/bin/env bash
pkg="${*: -1}"
[[ "$pkg" == docker-model-plugin ]] && exit 1
case "$*" in
    *Status*) echo installed ;;
    *) cat "$FAKE/docker-version" ;;
esac
STUB
    # Containers: "id name" lines in $FAKE/running; everything known is in
    # $FAKE/known, ids with the restart policy "always" in $FAKE/always.
    cat >"$TMP/bin/docker" <<'STUB'
#!/usr/bin/env bash
echo "docker $*" >>"$CALLS"
case "$1" in
    info) [[ ! -e "$FAKE/docker-down" ]] ;;
    ps)
        if [[ " $* " == *" -a "* ]]; then
            grep -vxFf "$FAKE/running" "$FAKE/known" || true
        else
            cat "$FAKE/running"
        fi ;;
    inspect)
        id="${*: -1}"
        grep -q "^$id " "$FAKE/known" || exit 1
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
check "docker: panel is started" yes "$(has "$TMP/calls" 'systemctl start pier')"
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
check "docker down: panel is still started" yes "$(has "$TMP/calls" 'systemctl start pier')"

setup
: >"$TMP/fake/install-fails"
run docker
check "install failure: failed state" yes "$(is_state docker failed)"
check "install failure: panel is still started" yes "$(has "$TMP/calls" 'systemctl start pier')"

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
