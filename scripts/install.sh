#!/usr/bin/env bash
set -euo pipefail

# ============================================================================
# Pier PaaS — Install Script
# Installs Pier as a native systemd service on Linux (Ubuntu/Debian/RHEL)
# Usage:
#   sudo bash install.sh --binary /path/to/pier
#   sudo bash install.sh --binary ./target/release/pier
#   sudo env PIER_DISABLE_SELF_UPDATE=1 bash install.sh --binary ...
#     (turn in-panel updates off; =0 turns them back on)
# ============================================================================

PIER_USER="pier"
PIER_GROUP="pier"
PIER_DIR="/opt/pier"
PIER_BIN="${PIER_DIR}/bin/pier"
PIER_DATA="${PIER_DIR}/data"
PIER_ENV="${PIER_DIR}/.env"
PIER_SERVICE="/etc/systemd/system/pier.service"
PIER_PORT=8443

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m'

info()  { echo -e "${GREEN}[INFO]${NC}  $*"; }
warn()  { echo -e "${YELLOW}[WARN]${NC}  $*"; }
error() { echo -e "${RED}[ERROR]${NC} $*"; exit 1; }

# ── Parse arguments ──────────────────────────────────────────────────────────

BINARY_PATH=""
PORT_EXPLICIT=false

while [[ $# -gt 0 ]]; do
    case "$1" in
        --binary)
            BINARY_PATH="$2"
            shift 2
            ;;
        --port)
            PIER_PORT="$2"
            PORT_EXPLICIT=true
            shift 2
            ;;
        --help|-h)
            echo "Usage: sudo bash install.sh --binary /path/to/pier [--port 8443]"
            echo ""
            echo "Options:"
            echo "  --binary PATH   Path to compiled pier binary (required)"
            echo "  --port PORT     HTTP listen port (default: 8443)"
            exit 0
            ;;
        *)
            error "Unknown option: $1. Use --help for usage."
            ;;
    esac
done

[[ -z "$BINARY_PATH" ]] && error "Missing --binary argument. Usage: sudo bash install.sh --binary /path/to/pier"
[[ ! -f "$BINARY_PATH" ]] && error "Binary not found: $BINARY_PATH"

# An upgrade without --port keeps the port the node already listens on. The
# default (8443) used to win here, so re-running the installer on a custom-port
# node waited for startup on the wrong port and opened 8443 in the firewall.
if [[ "$PORT_EXPLICIT" != true && -f "$PIER_ENV" ]]; then
    _env_port=$(sed -n 's/^PIER_PORT=\([0-9][0-9]*\)[[:space:]]*$/\1/p' "$PIER_ENV" | tail -n1)
    if [[ -n "$_env_port" ]]; then
        PIER_PORT="$_env_port"
    fi
fi

# ── Check root ───────────────────────────────────────────────────────────────

[[ $EUID -ne 0 ]] && error "This script must be run as root (sudo)"

# ── Ensure baseline swap (floor) — runtime / buildkit safety net ─────────────
# NOTE: this does NOT fix a build OOM. install.sh installs a PRE-BUILT binary
# and runs AFTER compilation, so it cannot rescue a `cargo build` that already
# got SIGKILL'd — that's build-from-source.sh's job (swap BEFORE the build).
# Here we only guarantee a 4 GiB swap floor so the running host (pier + buildkit
# image builds) has an OOM relief valve. Opt out with PIER_SKIP_SWAP=1.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
if [[ "${PIER_SKIP_SWAP:-0}" != "1" ]]; then
    if [[ -f "${SCRIPT_DIR}/lib-swap.sh" ]]; then
        # shellcheck source=lib-swap.sh
        source "${SCRIPT_DIR}/lib-swap.sh"
        ensure_swap 4096 4096 || warn "swap-страховка пропущена (см. сообщение выше)"
    else
        warn "lib-swap.sh не найден рядом с install.sh — пропускаю настройку swap."
    fi
fi

# ── Check prerequisites ─────────────────────────────────────────────────────

info "Checking prerequisites..."

if ! command -v docker &>/dev/null; then
    error "Docker is not installed. Install Docker first: https://docs.docker.com/engine/install/"
fi

if ! docker info &>/dev/null; then
    error "Docker daemon is not running. Start it: systemctl start docker"
fi

if ! docker compose version &>/dev/null; then
    error "Docker Compose plugin not found. Install: https://docs.docker.com/compose/install/"
fi

if ! command -v git &>/dev/null; then
    error "git is not installed. Install: apt install git / yum install git"
fi

if ! command -v curl &>/dev/null; then
    error "curl is not installed. Install: apt install curl / yum install curl"
fi

info "All prerequisites OK: Docker $(docker --version | grep -oP '\d+\.\d+\.\d+'), Compose $(docker compose version --short), git $(git --version | grep -oP '\d+\.\d+\.\d+')"

# ── Railpack auto-build (optional) ───────────────────────────────────────────
# Provisions the railpack CLI + a moby/buildkit daemon container so that the
# "Auto-build (Railpack)" application source in the UI can build images
# directly from source without a Dockerfile. Skip with PIER_SKIP_RAILPACK=1
# on hosts where you don't need the feature (saves ~150MB RAM idle).
#
# Resource cap: the buildkit container is launched with --memory=$BUILDKIT_MEM
# (default 4g) to keep multi-GB Node/Python/Rust builds from OOM-killing
# the host. Override via PIER_BUILDKIT_MEMORY=... before re-running install.sh.
#
# Every run also brings both up to date: railpack to the latest release, the
# buildkit container to BUILDKIT_IMAGE. Nothing here is fatal; whatever cannot
# be updated keeps working in its old version.
#
# The PIER_SKIP_RAILPACK=1 choice is kept in a marker so that updates from the
# panel, which run this script without the variable, respect it. =0 undoes it.
BUILDKIT_IMAGE="moby/buildkit:v0.35.2"
RAILPACK_MARKER=/etc/pier/railpack.disabled
case "${PIER_SKIP_RAILPACK-unset}" in
    unset) ;;
    1)
        install -d -m755 -o root -g root /etc/pier
        echo "Pier: railpack and buildkit are not installed or updated. Delete this file to turn that back on." \
            >"$RAILPACK_MARKER"
        ;;
    *) rm -f "$RAILPACK_MARKER" ;;
esac

install_railpack() { # release tag
    local tag="$1" tmp bin
    # Not in /tmp: the new binary is run below, and /tmp may be noexec.
    tmp=$(mktemp -d /usr/local/lib/railpack.XXXXXX)
    # railpack ships a versioned musl tarball (the old flat
    # railpack-linux-amd64 asset name 404s on current releases).
    if curl -fsSL --connect-timeout 10 --max-time 180 --retry 3 --retry-all-errors -o "${tmp}/railpack.tgz" \
        "https://github.com/railwayapp/railpack/releases/download/${tag}/railpack-${tag}-x86_64-unknown-linux-musl.tar.gz" 2>/dev/null \
        && tar xzf "${tmp}/railpack.tgz" -C "$tmp" 2>/dev/null \
        && bin=$(find "$tmp" -maxdepth 2 -name railpack -type f | head -n1) \
        && [[ -n "$bin" ]] && chmod 755 "$bin" && "$bin" --version >/dev/null 2>&1 \
        && install -m755 "$bin" /usr/local/bin/railpack.new \
        && mv -f /usr/local/bin/railpack.new /usr/local/bin/railpack; then
        info "Installed railpack ${tag}"
    else
        warn "Failed to download railpack ${tag}"
    fi
    rm -rf "${tmp:?}"
}

run_buildkit() { # image, memory, [cache volume]
    docker run -d --name buildkit \
        --privileged \
        --restart=unless-stopped \
        --memory="$2" \
        --memory-swap="$2" \
        ${3:+-v "$3:/var/lib/buildkit"} \
        "$1" >/dev/null 2>&1
}

update_buildkit() {
    local old memory volume
    old=$(docker inspect -f '{{.Config.Image}}' buildkit)
    if [[ "$old" == "$BUILDKIT_IMAGE" ]]; then
        info "buildkit container is up to date"
        return
    fi
    # An image the operator chose is theirs to update.
    if [[ "$old" != moby/buildkit:* ]]; then
        info "buildkit container runs ${old}, leaving it as is"
        return
    fi
    if ! docker pull -q "$BUILDKIT_IMAGE" >/dev/null 2>&1; then
        warn "Could not download ${BUILDKIT_IMAGE}; buildkit stays on ${old}"
        return
    fi
    # Keep the memory limit and the build cache. The cache is an anonymous
    # volume: `docker rm` without -v leaves it, and the new container mounts it
    # by name.
    memory="${PIER_BUILDKIT_MEMORY:-$(docker inspect -f '{{.HostConfig.Memory}}' buildkit)}"
    volume=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/var/lib/buildkit"}}{{.Name}}{{end}}{{end}}' buildkit)
    docker rm -f buildkit >/dev/null 2>&1 || true
    if run_buildkit "$BUILDKIT_IMAGE" "$memory" "$volume"; then
        info "Updated buildkit: ${old} → ${BUILDKIT_IMAGE}"
    else
        docker rm -f buildkit >/dev/null 2>&1 || true
        warn "${BUILDKIT_IMAGE} did not start, going back to ${old}"
        run_buildkit "$old" "$memory" "$volume" \
            || warn "Failed to start buildkit container — Auto-build will be unavailable until manual fix"
    fi
}

if [[ ! -e "$RAILPACK_MARKER" ]]; then
    # `|| RAILPACK_TAG=""`: under `set -euo pipefail` a failed curl (GitHub
    # unreachable / rate-limited) would otherwise abort the whole install.
    # Without railpack Pier still works for Dockerfile / Compose / Docker Image
    # deploys, only the "Auto-build" catalog item is unusable.
    RAILPACK_TAG=$(curl -fsSL --connect-timeout 10 --max-time 30 --retry 3 --retry-all-errors \
            https://api.github.com/repos/railwayapp/railpack/releases/latest 2>/dev/null \
        | grep -oP '"tag_name":\s*"\K[^"]+' | head -n1) || RAILPACK_TAG=""
    RAILPACK_CURRENT=$(railpack --version 2>/dev/null | grep -oP '\d+\.\d+\.\d+' | head -n1) || RAILPACK_CURRENT=""
    if [[ -z "$RAILPACK_TAG" ]]; then
        warn "Could not query GitHub for the latest railpack release"
    elif [[ "${RAILPACK_TAG#v}" == "$RAILPACK_CURRENT" ]]; then
        info "railpack is up to date: ${RAILPACK_CURRENT}"
    else
        install_railpack "$RAILPACK_TAG"
    fi

    if ! command -v railpack &>/dev/null; then
        warn "railpack is not installed — Auto-build will be unavailable"
    elif docker inspect buildkit >/dev/null 2>&1; then
        update_buildkit
    else
        info "Starting ${BUILDKIT_IMAGE} container (memory cap: ${PIER_BUILDKIT_MEMORY:-4g})..."
        run_buildkit "$BUILDKIT_IMAGE" "${PIER_BUILDKIT_MEMORY:-4g}" \
            || warn "Failed to start buildkit container — Auto-build will be unavailable until manual fix"
    fi
fi

# ── Check if upgrading ───────────────────────────────────────────────────────

UPGRADE=false
if systemctl is-active --quiet pier 2>/dev/null; then
    UPGRADE=true
    info "Existing Pier installation detected — upgrading..."
    systemctl stop pier
fi

# ── Create group + user ──────────────────────────────────────────────────────

# The `pier` GROUP is created unconditionally, outside the user guard below.
# pier-net-helper.service says Group=pier — systemd refuses to start a unit
# whose group does not exist (status=216/GROUP) — and the group is what makes
# /run/pier/net.sock reachable by pier-core. Relying on useradd's implicit
# group creation was not enough: the whole block is skipped on upgrades where
# the user already exists, and distros with USERGROUPS_ENAB=no never create it.
if ! getent group "$PIER_GROUP" >/dev/null 2>&1; then
    info "Creating group: $PIER_GROUP"
    groupadd --system "$PIER_GROUP"
fi

if ! id "$PIER_USER" &>/dev/null; then
    info "Creating user: $PIER_USER"
    useradd --system --no-create-home --shell /usr/sbin/nologin \
        --gid "$PIER_GROUP" "$PIER_USER"
fi

# An upgraded install may predate the group — make sure the user is in it,
# otherwise pier-core still can't open the 0660 root:pier socket.
if ! id -nG "$PIER_USER" | tr ' ' '\n' | grep -qx "$PIER_GROUP"; then
    info "Adding $PIER_USER to $PIER_GROUP group"
    usermod -aG "$PIER_GROUP" "$PIER_USER"
fi

# Add pier user to docker group
if ! groups "$PIER_USER" | grep -q docker; then
    info "Adding $PIER_USER to docker group"
    usermod -aG docker "$PIER_USER"
fi

# ── Create directories ───────────────────────────────────────────────────────

info "Creating directories..."
mkdir -p "${PIER_DIR}/bin"
mkdir -p "${PIER_DATA}/stacks"
mkdir -p "${PIER_DATA}/traefik/dynamic"
mkdir -p "${PIER_DATA}/tmp"
mkdir -p "${PIER_DIR}/.docker"

# Bind-mount target for /root/.docker — ProtectHome=true makes /root inaccessible
# even with BindReadOnlyPaths, so we mount the host's docker config under
# /opt/pier/host-docker (outside ProtectHome's scope, read-only).
# DOCKER_CONFIG points to /opt/pier/.docker (writable); we symlink config.json
# from there into the read-only bind so docker CLI subcommands (buildx,
# contexts, plugins) can write state without fighting the read-only auth source.
mkdir -p "${PIER_DIR}/host-docker"
ln -sfn "${PIER_DIR}/host-docker/config.json" "${PIER_DIR}/.docker/config.json"

# Ensure /root/.docker exists pre-start so the optional bind always has a source;
# any future `docker login` updates the same file the bind exposes to pier.
mkdir -p /root/.docker
chmod 700 /root/.docker

# Grant pier user read access to /root/.docker via ACL. docker login writes
# config.json with mode 600 (owner-only), so the docker group membership of
# pier doesn't help; we need an explicit user ACL. Default ACL ensures new
# config.json files (after PAT rotation) inherit the permission.
if ! command -v setfacl &>/dev/null; then
    info "Installing 'acl' package (needed for persistent pier read access to /root/.docker)"
    if command -v apt-get &>/dev/null; then
        DEBIAN_FRONTEND=noninteractive apt-get install -y acl >/dev/null 2>&1 \
            || warn "apt-get install acl failed"
    elif command -v dnf &>/dev/null; then
        dnf install -y acl >/dev/null 2>&1 || warn "dnf install acl failed"
    elif command -v yum &>/dev/null; then
        yum install -y acl >/dev/null 2>&1 || warn "yum install acl failed"
    elif command -v apk &>/dev/null; then
        apk add --no-cache acl >/dev/null 2>&1 || warn "apk add acl failed"
    fi
fi

if command -v setfacl &>/dev/null; then
    setfacl -m u:"$PIER_USER":rx /root/.docker || warn "setfacl on /root/.docker failed — pier may not see host docker creds"
    setfacl -d -m u:"$PIER_USER":r /root/.docker || true
    [[ -f /root/.docker/config.json ]] && setfacl -m u:"$PIER_USER":r /root/.docker/config.json || true
else
    [[ -f /root/.docker/config.json ]] && chmod 644 /root/.docker/config.json || true
    warn "setfacl not found — пакет 'acl' не установлен и не удалось поставить автоматически."
    warn "Сейчас сработал fallback chmod 644 — это работает разово, но СЛЕДУЮЩИЙ"
    warn "'docker login' сбросит права обратно на 600 и Pier перестанет видеть config.json."
    warn ""
    warn "Для надёжности (особенно при ротации PAT каждые 90 дней) — установи acl"
    warn "и перезапусти install:"
    warn "    apt install -y acl     # или dnf/yum/apk install acl"
    warn "    sudo bash $(realpath "$0") --binary $BINARY_PATH"
    warn ""
    warn "После этого default ACL на /root/.docker будет наследоваться любыми"
    warn "будущими config.json автоматически."
fi

# ── Install WireGuard tools (for the optional mesh) ──────────────────────────
# pier-net-helper runs sandboxed (ProtectSystem=strict) and CANNOT apt-get, so
# the WireGuard CLI must be present on the host before any mesh op runs. Install
# it here (best-effort — mesh is opt-in; non-fatal if the package is missing).
if ! command -v wg &>/dev/null; then
    info "Installing WireGuard tools..."
    if command -v apt-get &>/dev/null; then
        DEBIAN_FRONTEND=noninteractive apt-get install -y wireguard wireguard-tools >/dev/null 2>&1 \
            || warn "apt-get install wireguard failed — mesh unavailable until installed"
    elif command -v dnf &>/dev/null; then
        dnf install -y wireguard-tools >/dev/null 2>&1 || warn "dnf install wireguard-tools failed"
    elif command -v yum &>/dev/null; then
        yum install -y wireguard-tools >/dev/null 2>&1 || warn "yum install wireguard-tools failed"
    fi
fi
# The helper writes wg0.conf + wg0.privkey here; systemd ReadWritePaths only
# makes the path writable if it EXISTS when the unit starts.
mkdir -p /etc/wireguard && chmod 700 /etc/wireguard

# ── Provision the local pier-net-helper (privileged mesh helper) ─────────────
# The core drives its OWN mesh node through this helper over a unix socket
# (/run/pier/net.sock). Dormant until the operator enables the mesh in the UI.
# Prefer a binary shipped next to the core binary; otherwise pull from release.
HELPER_BIN=/usr/local/bin/pier-net-helper
HELPER_SRC="$(dirname "$BINARY_PATH")/pier-net-helper"
if [[ -f "$HELPER_SRC" ]]; then
    install -m755 "$HELPER_SRC" "$HELPER_BIN"
    info "Installed pier-net-helper from $HELPER_SRC"
elif curl -fsSL -o "$HELPER_BIN" \
        "https://github.com/joveptesg/pier/releases/download/latest/pier-net-helper-linux-amd64" 2>/dev/null; then
    chmod 0755 "$HELPER_BIN"
    info "Installed pier-net-helper from release"
else
    warn "pier-net-helper unavailable — WireGuard mesh features will be disabled"
fi
if [[ -x "$HELPER_BIN" ]]; then
    # The unit is versioned at scripts/pier-net-helper.service and is the ONE
    # copy — pier-core embeds the same file via include_str! for its generated
    # installers. Copy it when it shipped next to us; the heredoc below is only
    # for the `curl | bash` path, where bootstrap.sh may not have fetched it.
    # Keep the two byte-identical: a pier-core unit test asserts it.
    if [[ -f "${SCRIPT_DIR}/pier-net-helper.service" ]]; then
        info "Installing helper unit from ${SCRIPT_DIR}/pier-net-helper.service"
        cp "${SCRIPT_DIR}/pier-net-helper.service" /etc/systemd/system/pier-net-helper.service
    else
    cat > /etc/systemd/system/pier-net-helper.service <<'PIER_HELPER_UNIT_EOF'
[Unit]
Description=Pier Network Helper (privileged WireGuard mesh operations)
Documentation=https://github.com/joveptesg/pier
After=network-pre.target
Before=pier-agent.service pier.service

[Service]
Type=simple
ExecStart=/usr/local/bin/pier-net-helper
Restart=on-failure
RestartSec=2

# The helper is privileged on purpose — it has to run `wg-quick up`, write
# /etc/wireguard/wg0.conf, and `apt install wireguard`. The systemd unit
# tightens the blast radius:
#
#   * `RuntimeDirectory=pier` + `RuntimeDirectoryMode=0750` creates
#     /run/pier owned by root:pier so pier-agent (user `pier`) can
#     write/read the helper's unix socket but `nobody` cannot.
#   * `ReadWritePaths` whitelists exactly the filesystem locations the
#     helper is supposed to touch. `ProtectSystem=strict` makes the rest
#     of `/` read-only from this process's view.
#   * Capabilities are pared to what the helper actually needs: writing
#     network config, loading the wireguard kernel module on first use,
#     and swapping the core binary during a self-update.
#
# What this unit explicitly does NOT grant: no /home, no /tmp host share,
# no ability to ptrace, no new privileges via setuid. The helper cannot
# escalate from these even if the binary itself is later compromised.
#
# THIS FILE IS THE SINGLE SOURCE OF TRUTH for the helper unit. It is
# embedded verbatim into pier-core via `include_str!` (see
# crates/pier-core/src/network/helper_unit.rs) and shipped by
# scripts/install.sh. Do not fork it — three divergent copies are exactly
# what caused issue #9.
User=root
# Group=pier is load-bearing, not cosmetic: a unix socket inherits the
# creating process's egid, so this line alone decides whether
# /run/pier/net.sock comes out root:pier (pier-core can connect) or
# root:root (pier-core gets EACCES and every mesh op silently degrades).
# The group is created by the installer before this unit is enabled.
Group=pier
RuntimeDirectory=pier
RuntimeDirectoryMode=0750
ProtectSystem=strict
# /opt/pier/bin: the helper applies core self-updates here (Op::SelfUpdate) —
# the pier service can't write its own bin dir under ProtectSystem=strict.
# The `-` prefixes mark paths that may legitimately be absent (agent-only
# nodes have no /opt/pier/bin; /etc/wireguard appears on first mesh apply).
ReadWritePaths=-/etc/wireguard /run/pier -/opt/pier/bin
ProtectHome=true
PrivateTmp=true
NoNewPrivileges=true
ProtectKernelLogs=true
ProtectKernelTunables=true
ProtectControlGroups=true
RestrictNamespaces=true
LockPersonality=true
MemoryDenyWriteExecute=true
SystemCallArchitectures=native
# CAP_DAC_OVERRIDE: write the pier-owned /opt/pier/bin during a core self-update
# (Op::SelfUpdate) — even root is bound by DAC for a dir it doesn't own.
# CAP_CHOWN: let the helper repair the socket's group itself when it starts
# under a stale unit that still says Group=root. Without it that chown()
# returns EPERM even as root, because the bounding set caps effective privs.
AmbientCapabilities=CAP_NET_ADMIN CAP_SYS_MODULE CAP_DAC_OVERRIDE CAP_CHOWN
CapabilityBoundingSet=CAP_NET_ADMIN CAP_SYS_MODULE CAP_DAC_OVERRIDE CAP_CHOWN

[Install]
WantedBy=multi-user.target
PIER_HELPER_UNIT_EOF
    fi
    chmod 644 /etc/systemd/system/pier-net-helper.service
    systemctl daemon-reload
    systemctl enable pier-net-helper.service >/dev/null 2>&1 || true
    # `restart` (not `enable --now`) so a re-install/upgrade actually swaps in the
    # newly-installed helper binary + unit — the helper is never self-updated, so
    # this is the only path that refreshes it (e.g. to pick up Op::SelfUpdate).
    systemctl restart pier-net-helper.service \
        || warn "pier-net-helper failed to start; mesh features unavailable"
fi

# ── Self-updater (in-panel updates) ─────────────────────────────────────────
# pier-updater.path watches for a request file the panel drops; it starts
# pier-updater.service, which runs /usr/local/sbin/pier-update as root — the
# same bootstrap.sh → install.sh path as a manual `curl | bash`. That is what
# lets "Update" in the panel refresh the helper and the units too, which the
# sandboxed pier service can't. Re-installed on every run, so it updates itself.
#
# PIER_DISABLE_SELF_UPDATE=1 turns in-panel updates off for a node managed by
# hand (source build, fork): the root-owned marker below makes pier,
# pier-net-helper and pier-update refuse them. =0 turns them back on; unset
# leaves the current choice alone, so a later upgrade keeps it. The marker
# lives outside /opt/pier, which the pier user owns and could otherwise edit.
SELF_UPDATE_MARKER=/etc/pier/self-update.disabled
_self_update_off="${PIER_DISABLE_SELF_UPDATE-unset}"
case "${_self_update_off,,}" in
    unset) ;;
    1 | true | yes | on)
        install -d -m755 -o root -g root /etc/pier
        echo "Pier: updates from the panel are turned off. Delete this file to turn them back on." \
            >"$SELF_UPDATE_MARKER"
        chmod 644 "$SELF_UPDATE_MARKER"
        info "Updates from the panel turned off (${SELF_UPDATE_MARKER}); upgrade by re-running the installer"
        ;;
    0 | false | no | off | "")
        rm -f "$SELF_UPDATE_MARKER"
        info "Updates from the panel turned on"
        ;;
    *) error "PIER_DISABLE_SELF_UPDATE must be 1 or 0, got: ${PIER_DISABLE_SELF_UPDATE}" ;;
esac

UPDATER_BIN=/usr/local/sbin/pier-update
if [[ -f "${SCRIPT_DIR}/pier-update.sh"&& -f "${SCRIPT_DIR}/pier-updater.service" \
        && -f "${SCRIPT_DIR}/pier-updater.path" ]]; then
    # Temp file + rename, never an in-place overwrite: this very script may be
    # running under pier-update right now, and bash reads its script lazily.
    install -m755 -o root -g root "${SCRIPT_DIR}/pier-update.sh" "${UPDATER_BIN}.new"
    mv -f "${UPDATER_BIN}.new" "$UPDATER_BIN"
    install -m644 "${SCRIPT_DIR}/pier-updater.service" /etc/systemd/system/pier-updater.service
    install -m644 "${SCRIPT_DIR}/pier-updater.path" /etc/systemd/system/pier-updater.path
    install -d -m755 -o root -g root /var/lib/pier-updater
    systemctl daemon-reload
    systemctl enable pier-updater.path >/dev/null 2>&1 || true
    systemctl start pier-updater.path \
        || warn "pier-updater.path failed to start; in-panel updates fall back to core-only"
    info "Installed the self-updater (in-panel updates refresh helper + units too)"
else
    warn "Self-updater files not found next to install.sh — in-panel updates will replace the core binary only"
fi

# Docker and OS package updates from the panel, one path unit per action (see
# pier-maintenance.sh). apt-only, like the script itself.
MAINTENANCE_PATHS=(pier-docker-update pier-os-security pier-os-all pier-apt-refresh)
if command -v apt-get &>/dev/null && [[ -f "${SCRIPT_DIR}/pier-maintenance.sh" \
        && -f "${SCRIPT_DIR}/pier-maintenance@.service" ]]; then
    install -m755 -o root -g root "${SCRIPT_DIR}/pier-maintenance.sh" /usr/local/sbin/pier-maintenance.new
    mv -f /usr/local/sbin/pier-maintenance.new /usr/local/sbin/pier-maintenance
    install -m644 "${SCRIPT_DIR}/pier-maintenance@.service" "/etc/systemd/system/pier-maintenance@.service"
    install -d -m755 -o root -g root /var/lib/pier-updater
    for _p in "${MAINTENANCE_PATHS[@]}"; do
        if [[ -f "${SCRIPT_DIR}/${_p}.path" ]]; then
            install -m644 "${SCRIPT_DIR}/${_p}.path" "/etc/systemd/system/${_p}.path"
        fi
    done
    systemctl daemon-reload
    for _p in "${MAINTENANCE_PATHS[@]}"; do
        systemctl enable --now "${_p}.path" >/dev/null 2>&1 \
            || warn "${_p}.path failed to start; that update is unavailable in the panel"
    done
    info "Installed Docker and OS updates from the panel"
else
    warn "Maintenance files not found next to install.sh — Docker and OS updates from the panel are unavailable"
fi

# ── Install binary ───────────────────────────────────────────────────────────

info "Installing binary to ${PIER_BIN}"
cp "$BINARY_PATH" "$PIER_BIN"
chmod 755 "$PIER_BIN"

# Stage agent binaries next to the core so it can SERVE them to enrolling agents
# (GET /api/v1/servers/download/{name}). Required because the repo is private —
# agents cannot fetch pier-agent/pier-net-helper from GitHub releases. The
# enrollment install_script downloads them from the core instead.
BIN_DIR="$(dirname "$PIER_BIN")"
for _b in pier-agent pier-net-helper; do
    if [[ -f "$(dirname "$BINARY_PATH")/$_b" ]]; then
        install -m755 "$(dirname "$BINARY_PATH")/$_b" "$BIN_DIR/$_b"
        info "Staged $_b for agent enrollment"
    else
        warn "$_b not found next to core binary — agent enrollment of $_b will fail"
    fi
done

# ── Create .env (only if not exists — preserve existing config on upgrade) ───

if [[ ! -f "$PIER_ENV" ]]; then
    info "Creating ${PIER_ENV}"
    cat > "$PIER_ENV" <<EOF
PIER_HOST=0.0.0.0
PIER_PORT=${PIER_PORT}
PIER_DATA_DIR=${PIER_DATA}
PIER_LOG_LEVEL=info
PIER_PORT_RANGE_START=10000
PIER_PORT_RANGE_END=65000
EOF
else
    info "Preserving existing ${PIER_ENV}"
fi

# ── Ensure stable PIER_SECRET is set in .env ────────────────────────────────
# Systemd `ReadWritePaths=...` blocks the runtime from writing to /opt/pier/.env,
# so the secret MUST be generated here, pre-start, while we're still root.

if ! grep -q '^PIER_SECRET=' "$PIER_ENV" 2>/dev/null; then
    info "Generating stable PIER_SECRET"
    SECRET=$(head -c 32 /dev/urandom | base64)
    echo "PIER_SECRET=${SECRET}" >> "$PIER_ENV"
fi
chmod 600 "$PIER_ENV"

# ── Harvest historical PIER_SECRET values from journald for auto-recovery ──
# Earlier Pier versions generated a fresh random key on every call because
# the systemd unit denied writes to /opt/pier/.env. Each of those keys was
# logged as a WARN line in journald. We dump them into a recovery file so
# the binary can try each one against encrypted env_json rows on startup.

RECOVERY_FILE="${PIER_DATA}/.pier-recovery-keys"
if command -v journalctl &>/dev/null; then
    journalctl -u pier --no-pager 2>/dev/null \
        | grep -oE 'PIER_SECRET=[A-Za-z0-9+/=]+' \
        | sed 's/^PIER_SECRET=//' \
        | sort -u > "$RECOVERY_FILE" || true
    if [[ -s "$RECOVERY_FILE" ]]; then
        KEYCOUNT=$(wc -l < "$RECOVERY_FILE")
        info "Collected ${KEYCOUNT} historical keys for env_json recovery"
    else
        rm -f "$RECOVERY_FILE"
    fi
fi

# ── Generate /setup bootstrap token (only when no users yet) ────────────────
# Until the first admin exists, `/setup` is reachable by anyone who can hit
# the panel port. The token closes that public window: pier-core checks the
# query string against this file and 404's anything else. pier-core deletes
# the file in two cases: (a) successful first-admin creation via consume(),
# and (b) at startup when the users table is non-empty (stale leftover from
# a legacy install). After pier has booted, the file's presence is therefore
# the canonical "admin not yet created" signal — checked further down.

SETUP_TOKEN_FILE="${PIER_DATA}/.setup_token"

# Truly fresh install ⇔ no DB on disk yet. Only then do we mint a new token
# before starting pier; otherwise we leave any leftover token alone and let
# pier-core's startup cleanup decide whether to keep or remove it.
if [[ ! -f "${PIER_DATA}/pier.db" && ! -f "$SETUP_TOKEN_FILE" ]]; then
    info "Generating /setup bootstrap token"
    head -c 32 /dev/urandom | base64 | tr '+/' '-_' | tr -d '=' > "$SETUP_TOKEN_FILE"
    chmod 400 "$SETUP_TOKEN_FILE"
fi

# ── Set ownership ────────────────────────────────────────────────────────────

chown -R "$PIER_USER":"$PIER_USER" "$PIER_DIR"

# Re-tighten setup token after recursive chown (chown -R restores 644 default).
if [[ -f "$SETUP_TOKEN_FILE" ]]; then
    chmod 400 "$SETUP_TOKEN_FILE"
fi

# ── Install systemd unit ─────────────────────────────────────────────────────

if [[ -f "${SCRIPT_DIR}/pier.service" ]]; then
    info "Installing systemd unit from ${SCRIPT_DIR}/pier.service"
    cp "${SCRIPT_DIR}/pier.service" "$PIER_SERVICE"
else
    info "Generating systemd unit"
    cat > "$PIER_SERVICE" <<EOF
[Unit]
Description=Pier PaaS
After=network.target docker.service pier-net-helper.service
Wants=docker.service
# Pull the privileged helper up with pier. Self-update and mesh ops go
# through it, and a helper unit written by an older installer has no
# [Install] section (systemctl reports it `static`), so without this nothing
# restarts it after a reboot. Wants= is soft: a node without the helper boots
# fine.
Wants=pier-net-helper.service

[Service]
Type=simple
User=${PIER_USER}
Group=docker
# The pier group lets pier-core reach the pier-net-helper socket
# (/run/pier/net.sock, 0660 root:pier) for local WireGuard mesh ops.
SupplementaryGroups=systemd-journal adm pier
WorkingDirectory=${PIER_DIR}
EnvironmentFile=${PIER_ENV}
ExecStart=${PIER_BIN}
Restart=on-failure
RestartSec=5

# Give the shutdown checkpoint room to finish. pier folds the SQLite
# write-ahead log back into pier.db on SIGTERM; on a busy database that is a
# few seconds of fsync, and being SIGKILLed mid-checkpoint would put us back
# to relying on WAL replay.
TimeoutStopSec=30

# Security hardening
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=${PIER_DATA} ${PIER_DIR}/.docker /tmp
ProtectHome=true
BindReadOnlyPaths=-/root/.docker:${PIER_DIR}/host-docker
Environment=HOME=${PIER_DIR}
Environment=DOCKER_CONFIG=${PIER_DIR}/.docker
Environment=GIT_CONFIG_NOSYSTEM=1
Environment=BUILDKIT_HOST=docker-container://buildkit

# Logging
StandardOutput=journal
StandardError=journal
SyslogIdentifier=pier

[Install]
WantedBy=multi-user.target
EOF
fi

# ── Enable and start ─────────────────────────────────────────────────────────

systemctl daemon-reload
systemctl enable pier

if [[ "$UPGRADE" == true ]]; then
    systemctl start pier
    info "Pier upgraded and restarted"
else
    systemctl start pier
    info "Pier installed and started"
fi

# ── Wait for startup ─────────────────────────────────────────────────────────
# Poll the HTTPS port instead of relying on `systemctl is-active`, which
# returns true the moment the process is spawned — before pier finishes
# migrations, stale-token cleanup, and binding the listener. We need the
# listener up so the `.setup_token` file state below is authoritative.

PIER_READY=false
for _ in $(seq 1 30); do
    if curl -sk --max-time 1 -o /dev/null "https://127.0.0.1:${PIER_PORT}/"; then
        PIER_READY=true
        break
    fi
    sleep 1
done

if [[ "$PIER_READY" != true ]]; then
    if ! systemctl is-active --quiet pier; then
        echo ""
        error "Pier failed to start. Check logs: journalctl -u pier --no-pager -n 50"
    fi
    warn "Pier process is running but did not respond on :${PIER_PORT} within 30s — continuing anyway"
fi

# ── Firewall (ufw) ───────────────────────────────────────────────────────────
# Lock the host down to the ports Pier needs. Opt out with PIER_SKIP_FIREWALL=1
# (e.g. if you manage nftables yourself). The live SSH port is detected and
# allowed FIRST so enabling ufw can't lock you out.
if [[ "${PIER_SKIP_FIREWALL:-0}" != "1" ]]; then
    if command -v ufw &>/dev/null; then
        # NOTE: awk must NOT `exit` early here — closing the pipe makes `sshd`
        # receive SIGPIPE, and under `set -o pipefail`+`set -e` that aborts the
        # whole installer right before the firewall is configured (host left
        # with ufw inactive). Read all input, print the last `port` line.
        SSH_PORT=$(sshd -T 2>/dev/null | awk '/^port /{p=$2} END{print p}')
        SSH_PORT=${SSH_PORT:-22}
        info "Configuring firewall (ufw): SSH ${SSH_PORT}, ${PIER_PORT}/80/443 tcp, 51820/udp"
        ufw allow "${SSH_PORT}"/tcp  >/dev/null 2>&1 || true
        ufw allow 22/tcp             >/dev/null 2>&1 || true
        ufw allow "${PIER_PORT}"/tcp >/dev/null 2>&1 || true
        ufw allow 80/tcp             >/dev/null 2>&1 || true
        ufw allow 443/tcp            >/dev/null 2>&1 || true
        ufw allow 51820/udp          >/dev/null 2>&1 || true
        # Trust the WireGuard mesh subnet: intra-mesh traffic (cross-server DB
        # replication, remote service access) arrives on wg0 from 10.42.0.0/24
        # and is authenticated by WireGuard. Default subnet; adjust if changed.
        ufw allow from 10.42.0.0/24  >/dev/null 2>&1 || true
        # Cross-server DB clusters (mongo/redis/cassandra) are "every-node-to-
        # every": a node must reach ALL members — including itself — at
        # mesh-IP:published-port. A container hitting its OWN host's mesh IP
        # leaves with a docker-bridge source (172.x), so allow that source to
        # the cluster published-port band (10000-20000) only — NOT the panel
        # (8443) or ssh.
        ufw allow from 172.16.0.0/12 to any port 10000:20000 proto tcp >/dev/null 2>&1 || true
        if ufw --force enable >/dev/null 2>&1; then
            info "Firewall enabled"
        else
            warn "ufw enable failed — review the host firewall manually"
        fi
    else
        warn "ufw not installed — the host firewall is UNMANAGED."
        warn "Recommended: allow only SSH, ${PIER_PORT}/tcp (panel), 80,443/tcp (proxy), 51820/udp (mesh)."
    fi
fi

# Detect public IP for display
PUBLIC_IP=$(curl -s --max-time 5 https://api.ipify.org 2>/dev/null || hostname -I | awk '{print $1}')

# By now pier-core has either kept the token file (no admin yet) or removed
# it (admin already exists — fresh-token-after-consume, legacy-cleanup, or
# operator wiped users). The file is the source of truth.
SETUP_TOKEN=""
if [[ -f "$SETUP_TOKEN_FILE" ]]; then
    SETUP_TOKEN=$(cat "$SETUP_TOKEN_FILE")
fi

echo ""
echo -e "${GREEN}════════════════════════════════════════════════════════════${NC}"
echo -e "${GREEN}  Pier PaaS installed successfully!${NC}"
echo -e "${GREEN}════════════════════════════════════════════════════════════${NC}"
echo ""
echo -e "  Dashboard:  ${YELLOW}https://${PUBLIC_IP}:${PIER_PORT}${NC}"
if [[ -n "$SETUP_TOKEN" ]]; then
    echo -e "  Setup:      ${YELLOW}https://${PUBLIC_IP}:${PIER_PORT}/setup?token=${SETUP_TOKEN}${NC}"
    echo -e "              ${GREEN}^ token is valid until the first admin is created${NC}"
fi
echo ""
echo -e "  Logs:       journalctl -u pier -f"
echo -e "  Status:     systemctl status pier"
echo -e "  Config:     ${PIER_ENV}"
echo -e "  Data:       ${PIER_DATA}"
echo ""
if [[ -n "$SETUP_TOKEN" ]]; then
    echo -e "  ${GREEN}Visit /setup to create your admin account.${NC}"
    echo -e "  ${YELLOW}Note:${NC} the panel uses a self-signed TLS cert on first run."
    echo -e "        Your browser will show a security warning — accept it to proceed."
fi
echo ""
echo -e "${YELLOW}════════════════════════════════════════════════════════════${NC}"
echo -e "${YELLOW}  Troubleshooting${NC}"
echo -e "${YELLOW}════════════════════════════════════════════════════════════${NC}"
echo ""
echo -e "  If /setup shows an error or pier doesn't respond:"
echo -e "    sudo journalctl -u pier -n 100 --no-pager"
echo ""
echo -e "  If Traefik (reverse proxy) failed to auto-start due to"
echo -e "  Docker Hub rate-limit (common on shared-IP VPS — log contains"
echo -e "  \"unauthenticated pull rate limit\"), pier will retry and fall"
echo -e "  back to public mirrors automatically. To force it right now:"
echo ""
echo -e "    docker pull mirror.gcr.io/library/traefik:v3.8.3"
echo -e "    docker tag mirror.gcr.io/library/traefik:v3.8.3 traefik:v3.8.3"
echo -e "    sudo systemctl restart pier"
echo ""
echo -e "  Pier detects the cached image locally and skips Docker Hub."
echo ""
