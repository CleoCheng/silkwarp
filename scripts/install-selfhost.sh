#!/usr/bin/env bash
set -euo pipefail

# SilkWarp Self-Host One-Click Installer (Linux)
# Supports:
#   - single mode: Control Plane + Nginx TLS + EasyTier Hub (+ optional RustDesk) on one host
#   - split  mode: Tier-1 Control Plane + Signaling (+ generated relay.env for Tier-2 Relay)
#   - TLS modes  : letsencrypt (ACME HTTP-01), self-signed, existing, http-only

EASYTIER_VERSION="${EASYTIER_VERSION:-v2.6.4}"
RUSTDESK_SERVER_VERSION="${RUSTDESK_SERVER_VERSION:-1.1.16}"
DEFAULT_REPO_URL="https://github.com/CleoCheng/silkwarp.git"
DEFAULT_BRANCH="main"

MODE=""
DOMAIN=""
PUBLIC_IP=""
RELAY_HOST=""
TLS_MODE=""
EMAIL=""
SSL_CERT=""
SSL_KEY=""
CERT_DIR=""
CP_PATH="/silkwarp"
HTTP_PORT="80"
HTTPS_PORT="443"
CP_PORT="18800"
EASYTIER_PORT="11010"
EASYTIER_RELAY_PORT=""
WITH_RUSTDESK=""
RUSTDESK_HBBS_PORT="21116"
RUSTDESK_HBBR_PORT="21117"
RUSTDESK_API_PORT="21114"
WOL_PORT="9580"
MESH_CIDR="10.144.0.0/24"
RELAY_MESH_IP="10.144.0.1"
NETWORK_NAME="silkwarp-team"
COORD_NETWORK_NAME="silkwarp-coord-only"
ADMIN_USER="admin"
ADMIN_PASSWORD=""
INSTALL_BASE="/opt/silkwarp"
ACME_WEBROOT="/var/www/silkwarp-acme"
GITHUB_PROXY="${GITHUB_PROXY_URL:-}"
REPO_URL="$DEFAULT_REPO_URL"
BRANCH="$DEFAULT_BRANCH"
ROTATE_SECRETS=0
SHOW_SECRETS=0
DRY_RUN=0
OUTPUT_DIR=""
ASSUME_YES=0

usage() {
  cat <<'EOF'
SilkWarp Self-Host One-Click Installer

Usage:
  install-selfhost.sh [options]

Topology & Host:
  --mode single|split        Deployment mode (default: single)
  --domain <fqdn>            Public domain name (required for --tls letsencrypt)
  --public-ip <ip>           Public IPv4/IPv6 (useful when deploying without a domain)
  --relay-host <host>        Tier-2 relay host/IP (required in split mode)

TLS Certificate:
  --tls letsencrypt|self-signed|existing|http-only
                             TLS mode (default: letsencrypt with --domain, else self-signed)
  --email <email>            Email for Let's Encrypt registration notices
  --ssl-cert <path>          Existing fullchain PEM path (for --tls existing)
  --ssl-key <path>           Existing private key PEM path (for --tls existing)
  --cert-dir <dir>           Custom cert output directory

Options & Ports:
  --path <prefix>            Control Plane URL prefix (default: /silkwarp)
  --http-port <port>         Nginx HTTP port (default: 80)
  --https-port <port>        Nginx HTTPS port (default: 443)
  --cp-port <port>           Local Control Plane bind port (default: 18800)
  --easytier-port <port>     EasyTier port (default: 11010)
  --easytier-relay-port <p>  EasyTier relay port (default: 11010 single / 11011 split)
  --with-rustdesk            Also install RustDesk hbbs (+ hbbr in single mode)
  --no-rustdesk              Skip RustDesk installation
  --mesh-cidr <cidr>         Mesh IPv4 subnet (default: 10.144.0.0/24)
  --relay-mesh-ip <ip>       Hub/Relay mesh IP (default: 10.144.0.1)
  --network-name <name>      Team mesh network name (default: silkwarp-team)
  --admin-user <name>        Initial admin username (default: admin)
  --admin-password <pass>    Initial admin password (auto-generated if omitted)
  --install-base <dir>       Target install base (default: /opt/silkwarp)
  --github-proxy <url>       Mirror prefix for GitHub archive downloads
  --rotate-secrets           Regenerate network/admin/session secrets
  --show-secrets             Print admin password after install even on re-runs
  --dry-run                  Render configs into --output-dir without modifying host
  --output-dir <dir>         Output directory for --dry-run (default: ./silkwarp-selfhost-preview)
  -y, --yes                  Non-interactive mode (no prompts)
  -h, --help                 Show this help message

Examples:
  # 1. Single server with domain + automatic free Let's Encrypt HTTPS
  sudo bash scripts/install-selfhost.sh --mode single --domain sw.example.com --email ops@example.com --yes

  # 2. Single server by public IP only (self-signed HTTPS SAN cert)
  sudo bash scripts/install-selfhost.sh --mode single --public-ip 203.0.113.10 --tls self-signed --yes

  # 3. Preview generated files safely without touching system state
  bash scripts/install-selfhost.sh --dry-run --mode single --domain sw.example.com --yes
EOF
}

die() {
  echo "ERROR: $*" >&2
  exit 1
}

need_arg() {
  local flag="$1"
  local count="$2"
  if [[ "$count" -lt 2 ]]; then
    die "Missing value for option $flag"
  fi
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --mode) need_arg "$1" "$#"; MODE="$2"; shift 2 ;;
    --domain) need_arg "$1" "$#"; DOMAIN="$2"; shift 2 ;;
    --public-ip) need_arg "$1" "$#"; PUBLIC_IP="$2"; shift 2 ;;
    --relay-host) need_arg "$1" "$#"; RELAY_HOST="$2"; shift 2 ;;
    --tls) need_arg "$1" "$#"; TLS_MODE="$2"; shift 2 ;;
    --email) need_arg "$1" "$#"; EMAIL="$2"; shift 2 ;;
    --ssl-cert) need_arg "$1" "$#"; SSL_CERT="$2"; shift 2 ;;
    --ssl-key) need_arg "$1" "$#"; SSL_KEY="$2"; shift 2 ;;
    --cert-dir) need_arg "$1" "$#"; CERT_DIR="$2"; shift 2 ;;
    --path) need_arg "$1" "$#"; CP_PATH="$2"; shift 2 ;;
    --http-port) need_arg "$1" "$#"; HTTP_PORT="$2"; shift 2 ;;
    --https-port) need_arg "$1" "$#"; HTTPS_PORT="$2"; shift 2 ;;
    --cp-port) need_arg "$1" "$#"; CP_PORT="$2"; shift 2 ;;
    --easytier-port) need_arg "$1" "$#"; EASYTIER_PORT="$2"; shift 2 ;;
    --easytier-relay-port) need_arg "$1" "$#"; EASYTIER_RELAY_PORT="$2"; shift 2 ;;
    --with-rustdesk) WITH_RUSTDESK="1"; shift ;;
    --no-rustdesk) WITH_RUSTDESK="0"; shift ;;
    --rustdesk-hbbs-port) need_arg "$1" "$#"; RUSTDESK_HBBS_PORT="$2"; shift 2 ;;
    --rustdesk-hbbr-port) need_arg "$1" "$#"; RUSTDESK_HBBR_PORT="$2"; shift 2 ;;
    --rustdesk-api-port) need_arg "$1" "$#"; RUSTDESK_API_PORT="$2"; shift 2 ;;
    --wol-port) need_arg "$1" "$#"; WOL_PORT="$2"; shift 2 ;;
    --mesh-cidr) need_arg "$1" "$#"; MESH_CIDR="$2"; shift 2 ;;
    --relay-mesh-ip) need_arg "$1" "$#"; RELAY_MESH_IP="$2"; shift 2 ;;
    --network-name) need_arg "$1" "$#"; NETWORK_NAME="$2"; shift 2 ;;
    --coord-network-name) need_arg "$1" "$#"; COORD_NETWORK_NAME="$2"; shift 2 ;;
    --admin-user) need_arg "$1" "$#"; ADMIN_USER="$2"; shift 2 ;;
    --admin-password) need_arg "$1" "$#"; ADMIN_PASSWORD="$2"; shift 2 ;;
    --install-base) need_arg "$1" "$#"; INSTALL_BASE="$2"; shift 2 ;;
    --acme-webroot) need_arg "$1" "$#"; ACME_WEBROOT="$2"; shift 2 ;;
    --github-proxy) need_arg "$1" "$#"; GITHUB_PROXY="$2"; shift 2 ;;
    --repo-url) need_arg "$1" "$#"; REPO_URL="$2"; shift 2 ;;
    --branch) need_arg "$1" "$#"; BRANCH="$2"; shift 2 ;;
    --rotate-secrets) ROTATE_SECRETS=1; shift ;;
    --show-secrets) SHOW_SECRETS=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    --output-dir) need_arg "$1" "$#"; OUTPUT_DIR="$2"; shift 2 ;;
    -y|--yes) ASSUME_YES=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "Unknown option: $1 (run with --help for usage)" ;;
  esac
done

run_interactive_wizard() {
  echo "=== SilkWarp 自建端一键配置向导 ==="
  echo ""
  local mode_choice
  read -r -p "部署模式 [1=单服务器简化模式(默认), 2=双服务器分离模式]: " mode_choice
  if [[ "$mode_choice" == "2" ]]; then
    MODE="split"
  else
    MODE="single"
  fi

  read -r -p "公网域名 (如 sw.example.com；纯 IP 部署可直接回车): " DOMAIN
  if [[ -z "$DOMAIN" ]]; then
    local detected_ip=""
    detected_ip="$(ip -4 route get 1.1.1.1 2>/dev/null | awk '/src/ {for(i=1;i<=NF;i++) if($i=="src"){print $(i+1); exit}}' || true)"
    read -r -p "公网 IP 地址${detected_ip:+ [检测: $detected_ip]}: " PUBLIC_IP
    if [[ -z "$PUBLIC_IP" && -n "$detected_ip" ]]; then
      PUBLIC_IP="$detected_ip"
    fi
  fi

  if [[ "$MODE" == "split" ]]; then
    read -r -p "Tier-2 中继服务器域名或公网 IP (--relay-host, 必填): " RELAY_HOST
  fi

  if [[ -n "$DOMAIN" ]]; then
    local tls_choice
    read -r -p "HTTPS 证书方式 [1=Let's Encrypt 自动申请(默认), 2=自签名证书, 3=已有证书, 4=仅HTTP]: " tls_choice
    case "$tls_choice" in
      2) TLS_MODE="self-signed" ;;
      3) TLS_MODE="existing" ;;
      4) TLS_MODE="http-only" ;;
      *) TLS_MODE="letsencrypt" ;;
    esac
  else
    local tls_choice
    read -r -p "HTTPS 证书方式 [1=自签名证书(默认), 2=已有证书, 3=仅HTTP]: " tls_choice
    case "$tls_choice" in
      2) TLS_MODE="existing" ;;
      3) TLS_MODE="http-only" ;;
      *) TLS_MODE="self-signed" ;;
    esac
  fi

  if [[ "$TLS_MODE" == "letsencrypt" ]]; then
    read -r -p "Let's Encrypt 通知邮箱 (可选, 直接回车跳过): " EMAIL
  elif [[ "$TLS_MODE" == "existing" ]]; then
    read -r -p "已有 SSL 证书 fullchain.pem 绝对路径: " SSL_CERT
    read -r -p "已有 SSL 私钥 privkey.pem 绝对路径: " SSL_KEY
  fi

  if [[ "$MODE" == "single" ]]; then
    local rd_choice
    read -r -p "是否同机安装 RustDesk ID/Relay 兜底通道 [y/N]: " rd_choice
    if [[ "$rd_choice" =~ ^[Yy]$ ]]; then
      WITH_RUSTDESK="1"
    else
      WITH_RUSTDESK="0"
    fi
  else
    local rd_choice
    read -r -p "是否部署 RustDesk hbbs 信令服务 [Y/n]: " rd_choice
    if [[ "$rd_choice" =~ ^[Nn]$ ]]; then
      WITH_RUSTDESK="0"
    else
      WITH_RUSTDESK="1"
    fi
  fi
}

if [[ "$ASSUME_YES" -eq 0 && "$DRY_RUN" -eq 0 && -t 0 && -z "$DOMAIN" && -z "$PUBLIC_IP" ]]; then
  run_interactive_wizard
fi

MODE="${MODE:-single}"
if [[ -z "$TLS_MODE" ]]; then
  if [[ -n "$DOMAIN" ]]; then
    TLS_MODE="letsencrypt"
  else
    TLS_MODE="self-signed"
  fi
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT=""
if [[ -f "${SCRIPT_DIR}/selfhost_config.py" && -f "${SCRIPT_DIR}/../server/control-plane/app.py" ]]; then
  REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
fi

PYTHON_BIN=""
resolve_python3() {
  local cand
  for cand in "${PYTHON_BIN_OVERRIDE:-}" python3 python; do
    [[ -n "$cand" ]] || continue
    if command -v "$cand" >/dev/null 2>&1 && "$cand" -c 'import sys; raise SystemExit(0 if sys.version_info[0] >= 3 else 1)' >/dev/null 2>&1; then
      PYTHON_BIN="$cand"
      return 0
    fi
  done
  return 1
}

resolve_python3 || true

to_python_path() {
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -m "$1"
  else
    printf '%s\n' "$1"
  fi
}

ensure_repo_source() {
  if [[ -n "$REPO_ROOT" ]]; then
    return 0
  fi
  local clone_target="${INSTALL_BASE}/src"
  if [[ "$DRY_RUN" -eq 1 ]]; then
    clone_target="$(mktemp -d)"
  else
    mkdir -p "$INSTALL_BASE"
  fi
  command -v git >/dev/null 2>&1 || die "git is required to fetch SilkWarp sources when running standalone"
  local effective_repo="$REPO_URL"
  if [[ -n "$GITHUB_PROXY" ]]; then
    effective_repo="${GITHUB_PROXY%/}/${REPO_URL}"
  fi
  echo "==> Cloning SilkWarp (${BRANCH}) into ${clone_target}"
  rm -rf "$clone_target"
  git clone --depth 1 --branch "$BRANCH" "$effective_repo" "$clone_target"
  REPO_ROOT="$clone_target"
}

build_planner_args() {
  PLANNER_ARGS=(
    --mode "$MODE"
    --path "$CP_PATH"
    --http-port "$HTTP_PORT"
    --https-port "$HTTPS_PORT"
    --cp-port "$CP_PORT"
    --easytier-port "$EASYTIER_PORT"
    --rustdesk-hbbs-port "$RUSTDESK_HBBS_PORT"
    --rustdesk-hbbr-port "$RUSTDESK_HBBR_PORT"
    --rustdesk-api-port "$RUSTDESK_API_PORT"
    --wol-port "$WOL_PORT"
    --mesh-cidr "$MESH_CIDR"
    --relay-mesh-ip "$RELAY_MESH_IP"
    --network-name "$NETWORK_NAME"
    --coord-network-name "$COORD_NETWORK_NAME"
    --admin-user "$ADMIN_USER"
    --install-base "$INSTALL_BASE"
    --acme-webroot "$ACME_WEBROOT"
    --output-dir "$1"
  )
  [[ -n "$DOMAIN" ]] && PLANNER_ARGS+=(--domain "$DOMAIN")
  [[ -n "$PUBLIC_IP" ]] && PLANNER_ARGS+=(--public-ip "$PUBLIC_IP")
  [[ -n "$RELAY_HOST" ]] && PLANNER_ARGS+=(--relay-host "$RELAY_HOST")
  [[ -n "$TLS_MODE" ]] && PLANNER_ARGS+=(--tls "$TLS_MODE")
  [[ -n "$EMAIL" ]] && PLANNER_ARGS+=(--email "$EMAIL")
  [[ -n "$SSL_CERT" ]] && PLANNER_ARGS+=(--ssl-cert "$SSL_CERT")
  [[ -n "$SSL_KEY" ]] && PLANNER_ARGS+=(--ssl-key "$SSL_KEY")
  [[ -n "$CERT_DIR" ]] && PLANNER_ARGS+=(--cert-dir "$CERT_DIR")
  [[ -n "$EASYTIER_RELAY_PORT" ]] && PLANNER_ARGS+=(--easytier-relay-port "$EASYTIER_RELAY_PORT")
  [[ -n "$ADMIN_PASSWORD" ]] && PLANNER_ARGS+=(--admin-password "$ADMIN_PASSWORD")
  if [[ "$WITH_RUSTDESK" == "1" ]]; then
    PLANNER_ARGS+=(--with-rustdesk)
  elif [[ "$WITH_RUSTDESK" == "0" ]]; then
    PLANNER_ARGS+=(--no-rustdesk)
  fi
  [[ "$ROTATE_SECRETS" -eq 1 ]] && PLANNER_ARGS+=(--rotate-secrets)
  if [[ -f "${INSTALL_BASE}/control-plane/control.env" && "$DRY_RUN" -eq 0 ]]; then
    PLANNER_ARGS+=(--existing-env "${INSTALL_BASE}/control-plane/control.env")
  fi
}

if [[ "$DRY_RUN" -eq 1 ]]; then
  [[ -n "$PYTHON_BIN" ]] || die "Python 3 is required for --dry-run"
  ensure_repo_source
  PREVIEW_DIR="${OUTPUT_DIR:-./silkwarp-selfhost-preview}"
  PREVIEW_DIR_PY="$(to_python_path "$PREVIEW_DIR")"
  PLANNER_SCRIPT_PY="$(to_python_path "${REPO_ROOT}/scripts/selfhost_config.py")"
  build_planner_args "$PREVIEW_DIR_PY"
  MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*' "$PYTHON_BIN" "$PLANNER_SCRIPT_PY" "${PLANNER_ARGS[@]}"
  echo "==> [DRY RUN] Rendered preview bundle at: ${PREVIEW_DIR}"
  cat "${PREVIEW_DIR}/summary.txt"
  echo "No system files were modified."
  exit 0
fi

[[ "$(id -u)" -eq 0 ]] || die "Live installation requires root privileges (use sudo bash ... or --dry-run to preview)"

ARCH_RAW="$(uname -m)"
case "$ARCH_RAW" in
  x86_64|amd64)
    ET_ARCH="x86_64"
    RD_ARCH="amd64"
    ;;
  aarch64|arm64)
    ET_ARCH="aarch64"
    RD_ARCH="arm64v8"
    ;;
  *)
    die "Unsupported CPU architecture: ${ARCH_RAW}"
    ;;
esac

install_system_packages() {
  local need_pkgs=()
  [[ -n "$PYTHON_BIN" ]] || need_pkgs+=(python3)
  command -v curl >/dev/null 2>&1 || need_pkgs+=(curl)
  command -v unzip >/dev/null 2>&1 || need_pkgs+=(unzip)
  command -v nginx >/dev/null 2>&1 || need_pkgs+=(nginx)
  command -v ss >/dev/null 2>&1 || need_pkgs+=(iproute2)
  command -v git >/dev/null 2>&1 || [[ -n "$REPO_ROOT" ]] || need_pkgs+=(git)
  if [[ "$TLS_MODE" == "letsencrypt" ]] && ! command -v certbot >/dev/null 2>&1; then
    need_pkgs+=(certbot)
  fi
  if [[ "$TLS_MODE" == "self-signed" ]] && ! command -v openssl >/dev/null 2>&1; then
    need_pkgs+=(openssl)
  fi

  if [[ "${#need_pkgs[@]}" -eq 0 ]]; then
    return 0
  fi

  echo "==> Installing required packages: ${need_pkgs[*]}"
  if command -v apt-get >/dev/null 2>&1; then
    apt-get update -qq
    DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "${need_pkgs[@]}"
  elif command -v dnf >/dev/null 2>&1; then
    local mapped=()
    for p in "${need_pkgs[@]}"; do
      [[ "$p" == "iproute2" ]] && mapped+=(iproute) || mapped+=("$p")
    done
    dnf install -y -q "${mapped[@]}"
  elif command -v yum >/dev/null 2>&1; then
    local mapped=()
    for p in "${need_pkgs[@]}"; do
      [[ "$p" == "iproute2" ]] && mapped+=(iproute) || mapped+=("$p")
    done
    yum install -y -q "${mapped[@]}"
  else
    die "No supported package manager (apt-get/dnf/yum) found. Install manually: ${need_pkgs[*]}"
  fi
}

install_system_packages
resolve_python3 || die "Python 3 is required after package installation"
ensure_repo_source

STAGE_DIR="$(mktemp -d)"
chmod 700 "$STAGE_DIR"
trap 'rm -rf "$STAGE_DIR"' EXIT

build_planner_args "$STAGE_DIR"
"$PYTHON_BIN" "${REPO_ROOT}/scripts/selfhost_config.py" "${PLANNER_ARGS[@]}"

plan_get() {
  "$PYTHON_BIN" - "$STAGE_DIR/plan.json" "$1" <<'PYEOF'
import json, sys
data = json.loads(open(sys.argv[1], encoding="utf-8").read())
val = data.get(sys.argv[2], "")
if isinstance(val, bool):
    print("1" if val else "0")
elif isinstance(val, list):
    for item in val:
        if isinstance(item, dict):
            print(f"{item['port']}/{item['proto']}")
        else:
            print(item)
else:
    print(val)
PYEOF
}

EFFECTIVE_MODE="$(plan_get mode)"
EFFECTIVE_TLS="$(plan_get tls)"
API_URL="$(plan_get api_url)"
CERT_PATH="$(plan_get cert_path)"
KEY_PATH="$(plan_get key_path)"
SELF_SAN="$(plan_get self_signed_san)"
PUBLIC_HOST="$(plan_get public_host)"
DOMAIN_EFF="$(plan_get domain)"
EMAIL_EFF="$(plan_get email)"
WITH_RD="$(plan_get with_rustdesk)"
CP_PORT_EFF="$(plan_get cp_port)"
ET_UNIT="$(plan_get easytier_unit)"

echo "==> [1/6] Configuring kernel BBR & UDP socket buffers"
modprobe tcp_bbr || true
echo "tcp_bbr" >/etc/modules-load.d/bbr.conf
cat >/etc/sysctl.d/99-silkwarp-selfhost.conf <<EOF
net.core.default_qdisc = fq
net.ipv4.tcp_congestion_control = bbr
net.core.rmem_max = 16777216
net.core.wmem_max = 16777216
net.core.rmem_default = 262144
net.core.wmem_default = 262144
EOF
if [[ "$EFFECTIVE_MODE" == "single" ]]; then
  cat >>/etc/sysctl.d/99-silkwarp-selfhost.conf <<'EOF'
net.ipv4.ip_forward = 1
net.ipv6.conf.all.forwarding = 1
EOF
fi
sysctl --system >/dev/null

echo "==> [2/6] Installing SilkWarp Control Plane"
CP_DIR="${INSTALL_BASE}/control-plane"
ET_DIR="${INSTALL_BASE}/easytier"
RD_DIR="${INSTALL_BASE}/rustdesk"
DL_DIR="${INSTALL_BASE}/downloads"
mkdir -p "${CP_DIR}/data" "${CP_DIR}/static" "$ET_DIR" "$DL_DIR"
chmod 700 "${CP_DIR}/data"

install -m 0644 "${REPO_ROOT}/server/control-plane/app.py" "${CP_DIR}/app.py"
install -m 0644 "${REPO_ROOT}/server/control-plane/db.py" "${CP_DIR}/db.py"
install -m 0644 "${REPO_ROOT}/server/control-plane/auth.py" "${CP_DIR}/auth.py"
if [[ -d "${REPO_ROOT}/server/control-plane/static" ]]; then
  cp -a "${REPO_ROOT}/server/control-plane/static/." "${CP_DIR}/static/"
fi
"$PYTHON_BIN" -m py_compile "${CP_DIR}/app.py" "${CP_DIR}/db.py" "${CP_DIR}/auth.py"

install -m 0600 "${STAGE_DIR}/control.env" "${CP_DIR}/control.env"
install -m 0600 "${STAGE_DIR}/silkwarp.env" "${INSTALL_BASE}/silkwarp.env"
install -m 0600 "${STAGE_DIR}/client/silkwarp.config.json" "${INSTALL_BASE}/silkwarp.config.json"
if [[ -f "${STAGE_DIR}/relay.env" ]]; then
  install -m 0600 "${STAGE_DIR}/relay.env" "${INSTALL_BASE}/relay.env"
fi

fetch_archive() {
  local filename="$1"
  local url="$2"
  local dest="$3"
  if [[ -s "${DL_DIR}/${filename}" ]]; then
    echo "    Using cached archive: ${DL_DIR}/${filename}"
    cp -f "${DL_DIR}/${filename}" "$dest"
    return 0
  fi
  local effective_url="$url"
  if [[ -n "$GITHUB_PROXY" ]]; then
    effective_url="${GITHUB_PROXY%/}/${url}"
  fi
  echo "    Downloading ${filename}"
  curl -fsSL --retry 3 --connect-timeout 20 -o "$dest" "$effective_url"
  cp -f "$dest" "${DL_DIR}/${filename}"
}

echo "==> [3/6] Installing EasyTier ${EASYTIER_VERSION} (${ET_ARCH})"
ET_ZIP="${STAGE_DIR}/easytier.zip"
ET_URL="https://github.com/EasyTier/EasyTier/releases/download/${EASYTIER_VERSION}/easytier-linux-${ET_ARCH}-${EASYTIER_VERSION}.zip"
fetch_archive "easytier-linux-${ET_ARCH}-${EASYTIER_VERSION}.zip" "$ET_URL" "$ET_ZIP"
mkdir -p "${STAGE_DIR}/et"
unzip -qo "$ET_ZIP" -d "${STAGE_DIR}/et"
ET_CORE_SRC="$(find "${STAGE_DIR}/et" -type f -name 'easytier-core' | head -n 1)"
ET_CLI_SRC="$(find "${STAGE_DIR}/et" -type f -name 'easytier-cli' | head -n 1)"
[[ -n "$ET_CORE_SRC" && -n "$ET_CLI_SRC" ]] || die "Failed to locate easytier binaries in archive"

systemctl stop "$ET_UNIT" 2>/dev/null || true
install -m 0755 "$ET_CORE_SRC" "${ET_DIR}/easytier-core"
install -m 0755 "$ET_CLI_SRC" "${ET_DIR}/easytier-cli"
install -m 0600 "${STAGE_DIR}/easytier/config.toml" "${ET_DIR}/config.toml"

if [[ "$WITH_RD" == "1" ]]; then
  echo "==> [4/6] Installing RustDesk Server ${RUSTDESK_SERVER_VERSION} (${RD_ARCH})"
  mkdir -p "$RD_DIR"
  RD_ZIP="${STAGE_DIR}/rustdesk.zip"
  RD_URL="https://github.com/rustdesk/rustdesk-server/releases/download/${RUSTDESK_SERVER_VERSION}/rustdesk-server-linux-${RD_ARCH}.zip"
  fetch_archive "rustdesk-server-linux-${RD_ARCH}-${RUSTDESK_SERVER_VERSION}.zip" "$RD_URL" "$RD_ZIP"
  mkdir -p "${STAGE_DIR}/rd"
  unzip -qo "$RD_ZIP" -d "${STAGE_DIR}/rd"
  HBBS_SRC="$(find "${STAGE_DIR}/rd" -type f -name 'hbbs' | head -n 1)"
  [[ -n "$HBBS_SRC" ]] || die "Failed to locate hbbs binary in archive"
  systemctl stop silkwarp-rustdesk-hbbs.service silkwarp-rustdesk-hbbr.service 2>/dev/null || true
  install -m 0755 "$HBBS_SRC" "${RD_DIR}/hbbs"
  if [[ "$EFFECTIVE_MODE" == "single" ]]; then
    HBBR_SRC="$(find "${STAGE_DIR}/rd" -type f -name 'hbbr' | head -n 1)"
    [[ -n "$HBBR_SRC" ]] || die "Failed to locate hbbr binary in archive"
    install -m 0755 "$HBBR_SRC" "${RD_DIR}/hbbr"
  fi
else
  echo "==> [4/6] Skipping RustDesk (--no-rustdesk)"
fi

install -m 0644 "${STAGE_DIR}/systemd/"*.service /etc/systemd/system/
systemctl daemon-reload

if [[ "$WITH_RD" == "1" ]]; then
  systemctl enable --now silkwarp-rustdesk-hbbs.service
  for _ in $(seq 1 15); do
    if [[ -f "${RD_DIR}/id_ed25519.pub" ]]; then
      break
    fi
    sleep 1
  done
  [[ -f "${RD_DIR}/id_ed25519.pub" ]] || die "Timed out waiting for RustDesk id_ed25519.pub"
  [[ -f "${RD_DIR}/id_ed25519" ]] && chmod 600 "${RD_DIR}/id_ed25519"
  chmod 644 "${RD_DIR}/id_ed25519.pub"
  RD_PUB_KEY="$(tr -d '\r\n' <"${RD_DIR}/id_ed25519.pub")"
  "$PYTHON_BIN" - "$RD_PUB_KEY" "${CP_DIR}/control.env" "${INSTALL_BASE}/silkwarp.env" <<'PYEOF'
import sys
from pathlib import Path

pub = sys.argv[1].strip()
for env_file in sys.argv[2:]:
    p = Path(env_file)
    lines = p.read_text(encoding="utf-8").splitlines()
    out = []
    seen = False
    for line in lines:
        if line.startswith("RUSTDESK_PUBLIC_KEY="):
            out.append(f"RUSTDESK_PUBLIC_KEY={pub}")
            seen = True
        else:
            out.append(line)
    if not seen:
        out.append(f"RUSTDESK_PUBLIC_KEY={pub}")
    p.write_text("\n".join(out) + "\n", encoding="utf-8")
PYEOF
  chmod 600 "${CP_DIR}/control.env" "${INSTALL_BASE}/silkwarp.env"
fi

echo "==> [5/6] Configuring Nginx & TLS (${EFFECTIVE_TLS})"
install_nginx_site() {
  local src_conf="$1"
  if [[ -d /etc/nginx/sites-available && -d /etc/nginx/sites-enabled ]]; then
    install -m 0644 "$src_conf" /etc/nginx/sites-available/silkwarp.conf
    ln -sf /etc/nginx/sites-available/silkwarp.conf /etc/nginx/sites-enabled/silkwarp.conf
  elif [[ -d /etc/nginx/conf.d ]]; then
    install -m 0644 "$src_conf" /etc/nginx/conf.d/silkwarp.conf
  else
    die "Neither /etc/nginx/sites-available nor /etc/nginx/conf.d exists"
  fi
}

systemctl enable --now nginx >/dev/null 2>&1 || true

case "$EFFECTIVE_TLS" in
  letsencrypt)
    mkdir -p "$ACME_WEBROOT"
    chmod 755 "$ACME_WEBROOT"
    install_nginx_site "${STAGE_DIR}/nginx/silkwarp-acme.conf"
    nginx -t
    systemctl reload nginx
    CERTBOT_ARGS=(
      certonly --webroot -w "$ACME_WEBROOT"
      -d "$DOMAIN_EFF"
      --non-interactive --agree-tos --keep-until-expiring
    )
    if [[ -n "$EMAIL_EFF" ]]; then
      CERTBOT_ARGS+=(--email "$EMAIL_EFF")
    else
      CERTBOT_ARGS+=(--register-unsafely-without-email)
    fi
    echo "    Requesting Let's Encrypt certificate for ${DOMAIN_EFF}"
    certbot "${CERTBOT_ARGS[@]}"
    install_nginx_site "${STAGE_DIR}/nginx/silkwarp.conf"
    nginx -t
    systemctl reload nginx
    systemctl enable --now certbot.timer 2>/dev/null || true
    ;;
  self-signed)
    mkdir -p "$(dirname "$CERT_PATH")" "$(dirname "$KEY_PATH")"
    if [[ ! -s "$CERT_PATH" || ! -s "$KEY_PATH" || "$ROTATE_SECRETS" -eq 1 ]]; then
      echo "    Generating self-signed TLS SAN certificate (${SELF_SAN})"
      openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 825 \
        -keyout "$KEY_PATH" \
        -out "$CERT_PATH" \
        -subj "/CN=${PUBLIC_HOST}" \
        -addext "subjectAltName=${SELF_SAN}" >/dev/null 2>&1
    fi
    chmod 600 "$KEY_PATH"
    chmod 644 "$CERT_PATH"
    install_nginx_site "${STAGE_DIR}/nginx/silkwarp.conf"
    nginx -t
    systemctl reload nginx
    ;;
  existing)
    [[ -s "$CERT_PATH" ]] || die "Existing SSL certificate not found: $CERT_PATH"
    [[ -s "$KEY_PATH" ]] || die "Existing SSL key not found: $KEY_PATH"
    install_nginx_site "${STAGE_DIR}/nginx/silkwarp.conf"
    nginx -t
    systemctl reload nginx
    ;;
  http-only)
    install_nginx_site "${STAGE_DIR}/nginx/silkwarp.conf"
    nginx -t
    systemctl reload nginx
    ;;
esac

if command -v ufw >/dev/null 2>&1 && ufw status 2>/dev/null | grep -q "Status: active"; then
  echo "    Applying active UFW firewall rules"
  while IFS= read -r rule; do
    [[ -n "$rule" ]] && ufw allow "$rule" >/dev/null
  done < <(plan_get firewall_ports)
fi

echo "==> [6/6] Starting SilkWarp services & verifying health"
mapfile -t UNITS < <(plan_get systemd_units)
for unit in "${UNITS[@]}"; do
  systemctl enable "$unit" >/dev/null
  systemctl restart "$unit"
done

sleep 2
for unit in "${UNITS[@]}"; do
  systemctl is-active --quiet "$unit" || die "Service $unit failed to start (check: journalctl -u $unit -n 40)"
done
systemctl is-active --quiet nginx || die "nginx is not active"

LOOPBACK_HEALTH="$(curl -fsS "http://127.0.0.1:${CP_PORT_EFF}/api/health")"
echo "$LOOPBACK_HEALTH" | grep -q '"status":[[:space:]]*"ok"' || die "Unexpected health response: $LOOPBACK_HEALTH"

echo ""
echo "================================================================"
echo "[OK] SilkWarp self-host installation completed!"
echo "================================================================"
echo "Mode          : ${EFFECTIVE_MODE}"
echo "TLS           : ${EFFECTIVE_TLS}"
echo "API URL       : ${API_URL}"
echo "Health Check  : ${LOOPBACK_HEALTH}"
echo "Client Config : ${INSTALL_BASE}/silkwarp.config.json"
echo "Admin User    : $(plan_get admin_user)"

SHOW_PASS=0
if [[ "$SHOW_SECRETS" -eq 1 ]] || plan_get generated_secrets | grep -qx 'SILKWARP_ADMIN_PASSWORD'; then
  SHOW_PASS=1
fi
if [[ "$SHOW_PASS" -eq 1 ]]; then
  ADMIN_PW_PRINT="$(grep '^SILKWARP_ADMIN_PASSWORD=' "${CP_DIR}/control.env" | cut -d= -f2- || true)"
  echo "Admin Pass    : ${ADMIN_PW_PRINT}"
  echo "  (Save this password now or log into SilkWarp Desktop and use Invite Codes)"
else
  echo "Admin Pass    : <preserved existing secret in ${CP_DIR}/control.env>"
fi

echo ""
echo "Open these firewall/security-group ports if using an external cloud firewall:"
while IFS= read -r rule; do
  [[ -n "$rule" ]] && echo "  - ${rule}"
done < <(plan_get firewall_ports)

if [[ "$EFFECTIVE_MODE" == "split" ]]; then
  echo ""
  echo "Next step for Tier-2 Relay Node:"
  echo "  Copy ${INSTALL_BASE}/relay.env (and ${RD_DIR}/id_ed25519* if RustDesk enabled) to your Relay Node"
  echo "  and run scripts/deploy-relay-r720.sh (or scripts/push-r720-relay.ps1)."
fi
echo ""
