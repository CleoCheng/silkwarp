#!/usr/bin/env python3
"""Self-host planning, secret generation, validation, and config rendering for SilkWarp.

Generates ready-to-deploy Linux configurations for either:
- ``single`` mode: one VPS/cloud host running Control Plane + Nginx TLS + EasyTier Hub
  (and optionally RustDesk hbbs + hbbr) with minimal setup friction.
- ``split`` mode: Tier-1 fixed-IP signaling + Control Plane node plus a matching
  ``relay.env`` bundle ready for a Tier-2 high-bandwidth relay + WOL gateway node.

Pure Python 3 standard library only so it runs cleanly on stock Linux servers
before any dependencies are installed.
"""

from __future__ import annotations

import argparse
import ipaddress
import json
import re
import secrets
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Mapping, Sequence

# Unambiguous alphanumeric secret alphabet: avoids shell, systemd EnvironmentFile,
# and TOML quoting hazards while preserving >110 bits of entropy for length 20+.
SECRET_ALPHABET = "ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789"
DEFAULT_INSTALL_BASE = "/opt/silkwarp"
DEFAULT_ACME_WEBROOT = "/var/www/silkwarp-acme"

_UNSAFE_VALUE_RE = re.compile(r"[\r\n\x00'\"`;$|&<>\\]")
_DOMAIN_LABEL_RE = re.compile(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$")
_SAFE_IDENT_RE = re.compile(r"^[A-Za-z0-9._-]{1,64}$")
_SAFE_USER_RE = re.compile(r"^[A-Za-z0-9._-]{1,32}$")
_SAFE_PATH_PREFIX_RE = re.compile(r"^/[A-Za-z0-9/_-]*$")
_EMAIL_RE = re.compile(r"^[^@\s]+@[^@\s]+\.[^@\s]+$")


class ConfigValidationError(ValueError):
    """Raised when user-supplied self-host parameters fail validation."""


def generate_secret(length: int = 24) -> str:
    """Return a cryptographically random alphanumeric token of ``length`` chars."""
    if length < 12:
        raise ValueError("secret length must be at least 12")
    return "".join(secrets.choice(SECRET_ALPHABET) for _ in range(length))


def _ensure_safe_chars(value: str, field_name: str) -> str:
    text = value.strip()
    if not text:
        raise ConfigValidationError(f"{field_name} cannot be empty")
    if _UNSAFE_VALUE_RE.search(text) or any(ch.isspace() for ch in text):
        raise ConfigValidationError(
            f"{field_name} contains unsupported whitespace or control characters"
        )
    return text


def validate_domain(domain: str) -> str:
    """Validate an internet hostname/FQDN (not an IP address)."""
    cleaned = _ensure_safe_chars(domain, "domain").rstrip(".").lower()
    if len(cleaned) > 253 or "." not in cleaned:
        raise ConfigValidationError(
            f"Invalid domain {domain!r}: provide a valid FQDN such as sw.example.com"
        )
    try:
        ipaddress.ip_address(cleaned)
    except ValueError:
        pass
    else:
        raise ConfigValidationError(
            f"{domain!r} is an IP address; pass it via --public-ip instead of --domain"
        )
    labels = cleaned.split(".")
    if any(not _DOMAIN_LABEL_RE.match(label) for label in labels):
        raise ConfigValidationError(f"Invalid domain {domain!r}")
    return cleaned


def validate_ip(value: str, field_name: str = "public-ip") -> str:
    """Validate an IPv4 or IPv6 literal and normalize its canonical string."""
    cleaned = _ensure_safe_chars(value, field_name)
    if cleaned.startswith("[") and cleaned.endswith("]"):
        cleaned = cleaned[1:-1]
    try:
        return str(ipaddress.ip_address(cleaned))
    except ValueError as exc:
        raise ConfigValidationError(f"Invalid {field_name} {value!r}: {exc}") from exc


def validate_host_or_ip(value: str, field_name: str) -> str:
    """Validate a host as either an IP literal or a DNS hostname."""
    cleaned = _ensure_safe_chars(value, field_name)
    stripped = cleaned[1:-1] if cleaned.startswith("[") and cleaned.endswith("]") else cleaned
    try:
        return str(ipaddress.ip_address(stripped))
    except ValueError:
        return validate_domain(cleaned)


def validate_port(port: int, field_name: str) -> int:
    if not isinstance(port, int) or isinstance(port, bool) or not (1 <= port <= 65535):
        raise ConfigValidationError(f"Invalid port for {field_name}: {port!r}")
    return port


def normalize_cp_path(raw_path: str) -> str:
    """Normalize control-plane mount prefix to ``/`` or ``/subpath`` without trailing slash."""
    cleaned = _ensure_safe_chars(raw_path or "/silkwarp", "path")
    if not cleaned.startswith("/"):
        cleaned = "/" + cleaned
    if not _SAFE_PATH_PREFIX_RE.match(cleaned) or "//" in cleaned or ".." in cleaned:
        raise ConfigValidationError(f"Invalid URL path prefix {raw_path!r}")
    trimmed = cleaned.rstrip("/")
    return trimmed or "/"


def validate_abs_posix_path(raw_path: str, field_name: str) -> str:
    cleaned = _ensure_safe_chars(raw_path, field_name)
    if not cleaned.startswith("/") or ".." in Path(cleaned).parts:
        raise ConfigValidationError(f"{field_name} must be a normalized absolute POSIX path: {raw_path!r}")
    return cleaned


def validate_mesh(mesh_cidr: str, relay_mesh_ip: str) -> tuple[str, str, int]:
    cleaned_cidr = _ensure_safe_chars(mesh_cidr, "mesh-cidr")
    cleaned_ip = validate_ip(relay_mesh_ip, "relay-mesh-ip")
    try:
        network = ipaddress.IPv4Network(cleaned_cidr, strict=False)
        host_ip = ipaddress.IPv4Address(cleaned_ip)
    except ValueError as exc:
        raise ConfigValidationError(f"Invalid IPv4 mesh configuration: {exc}") from exc
    if host_ip not in network or host_ip == network.network_address or host_ip == network.broadcast_address:
        raise ConfigValidationError(
            f"relay-mesh-ip {host_ip} must be a usable host address inside {network}"
        )
    return str(network), str(host_ip), network.prefixlen


def parse_env_file(path: Path) -> dict[str, str]:
    """Parse ``KEY=VALUE`` lines from an existing env file (ignores comments)."""
    if not path.is_file():
        return {}
    result: dict[str, str] = {}
    for raw_line in path.read_text(encoding="utf-8").splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, value = line.split("=", 1)
        key = key.strip()
        if not key:
            continue
        val = value.strip()
        if len(val) >= 2 and ((val[0] == '"' and val[-1] == '"') or (val[0] == "'" and val[-1] == "'")):
            val = val[1:-1]
        result[key] = val
    return result


def _is_placeholder(value: str) -> bool:
    lower = value.strip().lower()
    return not lower or lower.startswith("replace-with-") or lower in {"changeme", "todo"}


def format_host_for_url(host: str) -> str:
    try:
        addr = ipaddress.ip_address(host)
    except ValueError:
        return host
    return f"[{addr}]" if addr.version == 6 else str(addr)


@dataclass(frozen=True)
class SelfHostSpec:
    mode: str
    domain: str
    public_ip: str
    public_host: str
    relay_host: str
    tls: str
    email: str
    cp_path: str
    http_port: int
    https_port: int
    cp_port: int
    easytier_port: int
    easytier_relay_port: int
    with_rustdesk: bool
    rustdesk_hbbs_port: int
    rustdesk_hbbr_port: int
    rustdesk_api_port: int
    wol_port: int
    mesh_cidr: str
    mesh_prefix: int
    relay_mesh_ip: str
    network_name: str
    coord_network_name: str
    admin_user: str
    install_base: str
    acme_webroot: str
    cert_path: str
    key_path: str
    nginx_server_name: str
    api_url: str
    rustdesk_api_url: str


@dataclass
class PlannedSecrets:
    admin_password: str
    network_secret: str
    coord_secret: str
    wol_token: str
    session_secret: str
    rustdesk_public_key: str
    generated_keys: list[str] = field(default_factory=list)
    preserved_keys: list[str] = field(default_factory=list)


def _resolve_secrets(
    existing_env: Mapping[str, str],
    explicit_admin_password: str,
    rotate_secrets: bool,
) -> PlannedSecrets:
    generated: list[str] = []
    preserved: list[str] = []

    def pick_secret(key: str, explicit_val: str = "", length: int = 24) -> str:
        if explicit_val:
            cleaned = _ensure_safe_chars(explicit_val, key)
            generated.append(key)
            return cleaned
        prior = existing_env.get(key, "")
        if not rotate_secrets and prior and not _is_placeholder(prior):
            preserved.append(key)
            return prior
        generated.append(key)
        return generate_secret(length)

    admin_password = pick_secret("SILKWARP_ADMIN_PASSWORD", explicit_admin_password, length=20)
    network_secret = pick_secret("SILKWARP_NETWORK_SECRET", length=24)
    coord_secret = pick_secret("SILKWARP_COORD_SECRET", length=24)
    wol_token = pick_secret("SILKWARP_WOL_TOKEN", length=24)
    session_secret = pick_secret("SILKWARP_SESSION_SECRET", length=32)

    prior_pub = existing_env.get("RUSTDESK_PUBLIC_KEY", "").strip()
    rustdesk_public_key = "" if (rotate_secrets or _is_placeholder(prior_pub)) else prior_pub
    if rustdesk_public_key:
        preserved.append("RUSTDESK_PUBLIC_KEY")

    return PlannedSecrets(
        admin_password=admin_password,
        network_secret=network_secret,
        coord_secret=coord_secret,
        wol_token=wol_token,
        session_secret=session_secret,
        rustdesk_public_key=rustdesk_public_key,
        generated_keys=generated,
        preserved_keys=preserved,
    )


def build_spec(args: argparse.Namespace) -> SelfHostSpec:
    mode = (args.mode or "single").strip().lower()
    if mode not in {"single", "split"}:
        raise ConfigValidationError(f"Unsupported mode {mode!r}; use 'single' or 'split'")

    domain = validate_domain(args.domain) if args.domain else ""
    public_ip = validate_ip(args.public_ip, "public-ip") if args.public_ip else ""
    if not domain and not public_ip:
        raise ConfigValidationError("Provide at least one of --domain or --public-ip")
    public_host = domain or public_ip

    if args.relay_host:
        relay_host = validate_host_or_ip(args.relay_host, "relay-host")
    elif mode == "split":
        raise ConfigValidationError(
            "split mode requires --relay-host (the domain or public IP of your Tier-2 relay node)"
        )
    else:
        relay_host = public_host

    tls = (args.tls or ("letsencrypt" if domain else "self-signed")).strip().lower()
    if tls not in {"letsencrypt", "existing", "self-signed", "http-only"}:
        raise ConfigValidationError(f"Unsupported --tls mode {tls!r}")
    if tls == "letsencrypt" and not domain:
        raise ConfigValidationError(
            "--tls letsencrypt requires --domain (Let's Encrypt does not issue certs via domainless IP here); "
            "pass --domain sw.example.com or switch to --tls self-signed / --tls http-only"
        )

    email = ""
    if args.email:
        email = _ensure_safe_chars(args.email, "email")
        if not _EMAIL_RE.match(email):
            raise ConfigValidationError(f"Invalid email address {args.email!r}")

    cp_path = normalize_cp_path(args.path or "/silkwarp")
    http_port = validate_port(args.http_port, "http-port")
    https_port = validate_port(args.https_port, "https-port")
    cp_port = validate_port(args.cp_port, "cp-port")
    easytier_port = validate_port(args.easytier_port, "easytier-port")
    easytier_relay_port = validate_port(
        args.easytier_relay_port if args.easytier_relay_port is not None else (easytier_port if mode == "single" else 11011),
        "easytier-relay-port",
    )
    rustdesk_hbbs_port = validate_port(args.rustdesk_hbbs_port, "rustdesk-hbbs-port")
    rustdesk_hbbr_port = validate_port(args.rustdesk_hbbr_port, "rustdesk-hbbr-port")
    rustdesk_api_port = validate_port(args.rustdesk_api_port, "rustdesk-api-port")
    wol_port = validate_port(args.wol_port, "wol-port")

    if len({http_port, cp_port, easytier_port}) < 3 or (
        tls != "http-only" and len({http_port, https_port, cp_port, easytier_port}) < 4
    ):
        raise ConfigValidationError("Listening ports (--http-port, --https-port, --cp-port, --easytier-port) must be distinct")

    if args.with_rustdesk is None:
        with_rustdesk = mode == "split"
    else:
        with_rustdesk = bool(args.with_rustdesk)

    mesh_cidr, relay_mesh_ip, mesh_prefix = validate_mesh(args.mesh_cidr, args.relay_mesh_ip)

    network_name = _ensure_safe_chars(args.network_name, "network-name")
    if not _SAFE_IDENT_RE.match(network_name):
        raise ConfigValidationError(f"Invalid network-name {network_name!r}")
    coord_network_name = _ensure_safe_chars(args.coord_network_name, "coord-network-name")
    if not _SAFE_IDENT_RE.match(coord_network_name):
        raise ConfigValidationError(f"Invalid coord-network-name {coord_network_name!r}")

    admin_user = _ensure_safe_chars(args.admin_user, "admin-user")
    if not _SAFE_USER_RE.match(admin_user):
        raise ConfigValidationError(f"Invalid admin-user {admin_user!r}")

    install_base = validate_abs_posix_path(args.install_base or DEFAULT_INSTALL_BASE, "install-base").rstrip("/") or "/"
    acme_webroot = validate_abs_posix_path(args.acme_webroot or DEFAULT_ACME_WEBROOT, "acme-webroot").rstrip("/") or "/"

    cert_path = ""
    key_path = ""
    if tls == "existing":
        if not args.ssl_cert or not args.ssl_key:
            raise ConfigValidationError("--tls existing requires both --ssl-cert and --ssl-key")
        cert_path = validate_abs_posix_path(args.ssl_cert, "ssl-cert")
        key_path = validate_abs_posix_path(args.ssl_key, "ssl-key")
    elif tls == "letsencrypt":
        cert_dir = validate_abs_posix_path(
            args.cert_dir or f"/etc/letsencrypt/live/{domain}", "cert-dir"
        ).rstrip("/")
        cert_path = f"{cert_dir}/fullchain.pem"
        key_path = f"{cert_dir}/privkey.pem"
    elif tls == "self-signed":
        cert_dir = validate_abs_posix_path(
            args.cert_dir or f"{install_base}/ssl", "cert-dir"
        ).rstrip("/")
        cert_path = f"{cert_dir}/fullchain.pem"
        key_path = f"{cert_dir}/privkey.pem"

    url_host = format_host_for_url(public_host)
    if tls == "http-only":
        port_suffix = "" if http_port == 80 else f":{http_port}"
        scheme = "http"
    else:
        port_suffix = "" if https_port == 443 else f":{https_port}"
        scheme = "https"

    path_suffix = "" if cp_path == "/" else cp_path
    api_url = f"{scheme}://{url_host}{port_suffix}{path_suffix}"
    rustdesk_api_url = (
        f"https://{url_host}:{rustdesk_api_port}" if (with_rustdesk and tls != "http-only") else ""
    )
    nginx_server_name = domain if domain else "_"

    return SelfHostSpec(
        mode=mode,
        domain=domain,
        public_ip=public_ip,
        public_host=public_host,
        relay_host=relay_host,
        tls=tls,
        email=email,
        cp_path=cp_path,
        http_port=http_port,
        https_port=https_port,
        cp_port=cp_port,
        easytier_port=easytier_port,
        easytier_relay_port=easytier_relay_port,
        with_rustdesk=with_rustdesk,
        rustdesk_hbbs_port=rustdesk_hbbs_port,
        rustdesk_hbbr_port=rustdesk_hbbr_port,
        rustdesk_api_port=rustdesk_api_port,
        wol_port=wol_port,
        mesh_cidr=mesh_cidr,
        mesh_prefix=mesh_prefix,
        relay_mesh_ip=relay_mesh_ip,
        network_name=network_name,
        coord_network_name=coord_network_name,
        admin_user=admin_user,
        install_base=install_base,
        acme_webroot=acme_webroot,
        cert_path=cert_path,
        key_path=key_path,
        nginx_server_name=nginx_server_name,
        api_url=api_url,
        rustdesk_api_url=rustdesk_api_url,
    )


def render_env_text(pairs: Sequence[tuple[str, str]]) -> str:
    return "\n".join(f"{k}={v}" for k, v in pairs) + "\n"


def render_control_env(spec: SelfHostSpec, sec: PlannedSecrets) -> str:
    pairs = [
        ("SILKWARP_SELFHOST_MODE", spec.mode),
        ("SILKWARP_CP_BIND", "127.0.0.1"),
        ("SILKWARP_CP_PORT", str(spec.cp_port)),
        ("SILKWARP_CP_PATH", spec.cp_path),
        ("SILKWARP_CP_DB", f"{spec.install_base}/control-plane/data/silkwarp.db"),
        ("SILKWARP_API_URL", spec.api_url),
        ("SILKWARP_DOMAIN", spec.domain or spec.public_host),
        ("SILKWARP_SIGNALING_HOST", spec.public_host),
        ("SILKWARP_RELAY_HOST", spec.relay_host),
        ("SILKWARP_EASYTIER_COORD_PORT", str(spec.easytier_port)),
        ("SILKWARP_EASYTIER_RELAY_PORT", str(spec.easytier_relay_port)),
        ("SILKWARP_RUSTDESK_HBBS_PORT", str(spec.rustdesk_hbbs_port)),
        ("SILKWARP_RUSTDESK_HBBR_PORT", str(spec.rustdesk_hbbr_port)),
        ("SILKWARP_RUSTDESK_API_URL", spec.rustdesk_api_url),
        ("SILKWARP_RUSTDESK_API_PORT", str(spec.rustdesk_api_port)),
        ("SILKWARP_MESH_CIDR", spec.mesh_cidr),
        ("SILKWARP_RELAY_MESH_IP", spec.relay_mesh_ip),
        ("SILKWARP_NETWORK_NAME", spec.network_name),
        ("SILKWARP_NETWORK_SECRET", sec.network_secret),
        ("SILKWARP_COORD_NETWORK_NAME", spec.coord_network_name),
        ("SILKWARP_COORD_SECRET", sec.coord_secret),
        ("SILKWARP_WOL_PORT", str(spec.wol_port)),
        ("SILKWARP_WOL_TOKEN", sec.wol_token),
        ("RUSTDESK_PUBLIC_KEY", sec.rustdesk_public_key),
        ("SILKWARP_ADMIN_USER", spec.admin_user),
        ("SILKWARP_ADMIN_PASSWORD", sec.admin_password),
        ("SILKWARP_SESSION_SECRET", sec.session_secret),
        ("SILKWARP_TLS_MODE", spec.tls),
        ("SILKWARP_SSL_CERT", spec.cert_path),
        ("SILKWARP_SSL_KEY", spec.key_path),
    ]
    return render_env_text(pairs)


def render_relay_env(spec: SelfHostSpec, sec: PlannedSecrets) -> str:
    pairs = [
        ("SILKWARP_SIGNALING_HOST", spec.public_host),
        ("SILKWARP_RELAY_HOST", spec.relay_host),
        ("SILKWARP_RELAY_HOSTNAME", "silkwarp-relay"),
        ("SILKWARP_EASYTIER_COORD_PORT", str(spec.easytier_port)),
        ("SILKWARP_EASYTIER_RELAY_PORT", str(spec.easytier_relay_port)),
        ("SILKWARP_RUSTDESK_HBBR_PORT", str(spec.rustdesk_hbbr_port)),
        ("SILKWARP_RELAY_MESH_IP", spec.relay_mesh_ip),
        ("SILKWARP_WOL_PORT", str(spec.wol_port)),
        ("SILKWARP_WOL_BROADCAST", "255.255.255.255"),
        ("SILKWARP_NETWORK_NAME", spec.network_name),
        ("SILKWARP_NETWORK_SECRET", sec.network_secret),
        ("SILKWARP_WOL_TOKEN", sec.wol_token),
    ]
    return render_env_text(pairs)


def render_easytier_toml(spec: SelfHostSpec, sec: PlannedSecrets) -> str:
    if spec.mode == "single":
        lines = [
            'hostname = "silkwarp-hub"',
            f'ipv4 = "{spec.relay_mesh_ip}/{spec.mesh_prefix}"',
            "dhcp = false",
            "",
            "listeners = [",
            f'    "udp://0.0.0.0:{spec.easytier_port}",',
            f'    "udp://[::]:{spec.easytier_port}",',
            f'    "tcp://0.0.0.0:{spec.easytier_port}",',
            f'    "tcp://[::]:{spec.easytier_port}",',
            "]",
            "",
            'rpc_portal = "127.0.0.1:15888"',
            "",
            "[network_identity]",
            f'network_name = "{spec.network_name}"',
            f'network_secret = "{sec.network_secret}"',
            "",
            "[flags]",
            'default_protocol = "udp"',
            f'relay_network_whitelist = "{spec.network_name}"',
            "relay_all_peer_rpc = true",
            "multi_thread = true",
            "multi_thread_count = 4",
            "enable_ipv6 = true",
            "enable_encryption = true",
            'compression = "none"',
            "disable_tcp_hole_punching = true",
            "disable_sym_hole_punching = false",
            "mtu = 1360",
            "",
        ]
        return "\n".join(lines)

    lines = [
        'hostname = "silkwarp-coord"',
        "dhcp = false",
        "",
        "listeners = [",
        f'    "tcp://0.0.0.0:{spec.easytier_port}",',
        f'    "udp://0.0.0.0:{spec.easytier_port}",',
        "]",
        "",
        'rpc_portal = "127.0.0.1:15888"',
        "",
        "[network_identity]",
        f'network_name = "{spec.coord_network_name}"',
        f'network_secret = "{sec.coord_secret}"',
        "",
        "[flags]",
        "no_tun = true",
        'relay_network_whitelist = ""',
        "relay_all_peer_rpc = true",
        "multi_thread = true",
        "enable_encryption = true",
        "",
    ]
    return "\n".join(lines)


def _render_proxy_locations(spec: SelfHostSpec) -> str:
    if spec.cp_path == "/":
        return f"""    location / {{
        proxy_pass http://127.0.0.1:{spec.cp_port};
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_read_timeout 60s;
    }}"""
    return f"""    location = {spec.cp_path} {{
        return 301 {spec.cp_path}/;
    }}

    location {spec.cp_path}/ {{
        proxy_pass http://127.0.0.1:{spec.cp_port}/;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header X-Forwarded-Prefix {spec.cp_path};
        proxy_read_timeout 60s;
    }}"""


def render_nginx_acme_conf(spec: SelfHostSpec) -> str:
    return f"""# SilkWarp Stage-1 ACME HTTP-01 challenge site
server {{
    listen {spec.http_port};
    listen [::]:{spec.http_port};
    server_name {spec.nginx_server_name};

    location /.well-known/acme-challenge/ {{
        root {spec.acme_webroot};
    }}

    location / {{
        return 200 "SilkWarp ACME challenge ready\\n";
        add_header Content-Type text/plain;
    }}
}}
"""


def render_nginx_conf(spec: SelfHostSpec) -> str:
    locations = _render_proxy_locations(spec)
    if spec.tls == "http-only":
        return f"""# SilkWarp Self-Host Control Plane (HTTP)
server {{
    listen {spec.http_port};
    listen [::]:{spec.http_port};
    server_name {spec.nginx_server_name};

{locations}
}}
"""

    acme_block = ""
    if spec.tls == "letsencrypt":
        acme_block = f"""    location /.well-known/acme-challenge/ {{
        root {spec.acme_webroot};
    }}

"""

    https_redirect = (
        "https://$host$request_uri"
        if spec.https_port == 443
        else f"https://$host:{spec.https_port}$request_uri"
    )
    http_block = f"""server {{
    listen {spec.http_port};
    listen [::]:{spec.http_port};
    server_name {spec.nginx_server_name};

{acme_block}    location / {{
        return 301 {https_redirect};
    }}
}}

"""

    return f"""# SilkWarp Self-Host Control Plane (HTTPS)
{http_block}server {{
    listen {spec.https_port} ssl;
    listen [::]:{spec.https_port} ssl;
    server_name {spec.nginx_server_name};

    ssl_certificate {spec.cert_path};
    ssl_certificate_key {spec.key_path};
    ssl_protocols TLSv1.2 TLSv1.3;
    ssl_ciphers HIGH:!aNULL:!MD5;
    ssl_prefer_server_ciphers on;
    ssl_session_cache shared:SilkWarpSSL:10m;
    ssl_session_timeout 1d;

{locations}
}}
"""


def render_systemd_units(spec: SelfHostSpec) -> dict[str, str]:
    cp_dir = f"{spec.install_base}/control-plane"
    et_dir = f"{spec.install_base}/easytier"
    rd_dir = f"{spec.install_base}/rustdesk"
    env_cp = f"{cp_dir}/control.env"
    env_global = f"{spec.install_base}/silkwarp.env"

    units: dict[str, str] = {
        "silkwarp-control-plane.service": f"""[Unit]
Description=SilkWarp Control Plane & Web Companion
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=0

[Service]
Type=simple
WorkingDirectory={cp_dir}
EnvironmentFile={env_cp}
Environment=SILKWARP_CP_BIND=127.0.0.1
Environment=SILKWARP_CP_PORT={spec.cp_port}
Environment=SILKWARP_CP_DB={cp_dir}/data/silkwarp.db
ExecStart=/usr/bin/python3 {cp_dir}/app.py
Restart=always
RestartSec=3
MemoryMax=256M
TimeoutStopSec=10

[Install]
WantedBy=multi-user.target
"""
    }

    et_unit = "silkwarp-easytier-hub.service" if spec.mode == "single" else "silkwarp-easytier-coord.service"
    et_desc = "SilkWarp EasyTier Hub (Single-Server Mesh)" if spec.mode == "single" else "SilkWarp EasyTier RPC Coordinator"
    units[et_unit] = f"""[Unit]
Description={et_desc}
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart={et_dir}/easytier-core -c {et_dir}/config.toml --rpc-portal 127.0.0.1:15888 --rpc-portal-whitelist 127.0.0.1,127.0.0.0/8,::1/128
Restart=always
RestartSec=3
LimitNOFILE=1048576

[Install]
WantedBy=multi-user.target
"""

    if spec.with_rustdesk:
        relay_target = f"{spec.relay_host}:{spec.rustdesk_hbbr_port}"
        units["silkwarp-rustdesk-hbbs.service"] = f"""[Unit]
Description=SilkWarp RustDesk ID/Rendezvous Server (hbbs)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory={rd_dir}
EnvironmentFile=-{env_global}
ExecStart={rd_dir}/hbbs -r {relay_target} -k _
Restart=always
RestartSec=3
LimitNOFILE=1048576

[Install]
WantedBy=multi-user.target
"""
        if spec.mode == "single":
            units["silkwarp-rustdesk-hbbr.service"] = f"""[Unit]
Description=SilkWarp RustDesk Relay Server (hbbr)
After=network-online.target silkwarp-rustdesk-hbbs.service
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory={rd_dir}
ExecStart={rd_dir}/hbbr -p {spec.rustdesk_hbbr_port} -k _
Restart=always
RestartSec=3
LimitNOFILE=1048576

[Install]
WantedBy=multi-user.target
"""

    return units


def render_client_config(spec: SelfHostSpec) -> str:
    payload = {
        "apiUrl": spec.api_url,
        "signalingHost": spec.public_host,
        "relayHost": spec.relay_host,
        "easytierCoordPort": spec.easytier_port,
        "easytierRelayPort": spec.easytier_relay_port,
        "rustdeskHbbsPort": spec.rustdesk_hbbs_port,
        "rustdeskHbbrPort": spec.rustdesk_hbbr_port,
        "rustdeskApiUrl": spec.rustdesk_api_url,
        "meshCidr": spec.mesh_cidr,
        "relayMeshIp": spec.relay_mesh_ip,
        "wolPort": spec.wol_port,
        "defaultBroadcastIp": "255.255.255.255",
        "networkName": spec.network_name,
    }
    return json.dumps(payload, indent=2, ensure_ascii=False) + "\n"


def compute_firewall_ports(spec: SelfHostSpec) -> list[dict[str, str]]:
    ports: list[dict[str, str]] = []
    if spec.tls == "http-only":
        ports.append({"port": str(spec.http_port), "proto": "tcp", "role": "Control Plane HTTP"})
    else:
        ports.append({"port": str(spec.https_port), "proto": "tcp", "role": "Control Plane HTTPS"})
        ports.append({"port": str(spec.http_port), "proto": "tcp", "role": "ACME / HTTPS redirect"})

    et_role = "EasyTier Mesh Hub" if spec.mode == "single" else "EasyTier Coordinator"
    ports.append({"port": str(spec.easytier_port), "proto": "tcp", "role": et_role})
    ports.append({"port": str(spec.easytier_port), "proto": "udp", "role": et_role})

    if spec.with_rustdesk:
        if spec.rustdesk_hbbs_port == 21116:
            ports.append({"port": "21115", "proto": "tcp", "role": "RustDesk hbbs NAT check"})
        ports.append({"port": str(spec.rustdesk_hbbs_port), "proto": "tcp", "role": "RustDesk hbbs ID"})
        ports.append({"port": str(spec.rustdesk_hbbs_port), "proto": "udp", "role": "RustDesk hbbs ID"})
        if spec.rustdesk_hbbs_port == 21116:
            ports.append({"port": "21118", "proto": "tcp", "role": "RustDesk hbbs WebSocket"})
        if spec.mode == "single":
            ports.append({"port": str(spec.rustdesk_hbbr_port), "proto": "tcp", "role": "RustDesk hbbr relay"})

    deduped: list[dict[str, str]] = []
    seen: set[tuple[str, str]] = set()
    for entry in ports:
        key = (entry["port"], entry["proto"])
        if key not in seen:
            seen.add(key)
            deduped.append(entry)
    return deduped


def compute_self_signed_san(spec: SelfHostSpec) -> str:
    entries: list[str] = []
    if spec.domain:
        entries.append(f"DNS:{spec.domain}")
    if spec.public_ip:
        entries.append(f"IP:{spec.public_ip}")
    if not entries:
        entries.append(f"DNS:{spec.public_host}")
    return ",".join(entries)


def write_plan_artifacts(
    spec: SelfHostSpec,
    sec: PlannedSecrets,
    output_dir: Path,
) -> dict[str, Any]:
    """Write rendered configuration tree into ``output_dir`` and return plan metadata."""
    output_dir.mkdir(parents=True, exist_ok=True)
    for sub in ("easytier", "systemd", "nginx", "client"):
        (output_dir / sub).mkdir(parents=True, exist_ok=True)

    env_text = render_control_env(spec, sec)
    (output_dir / "control.env").write_text(env_text, encoding="utf-8", newline="\n")
    (output_dir / "silkwarp.env").write_text(env_text, encoding="utf-8", newline="\n")

    if spec.mode == "split":
        (output_dir / "relay.env").write_text(render_relay_env(spec, sec), encoding="utf-8", newline="\n")

    (output_dir / "easytier" / "config.toml").write_text(
        render_easytier_toml(spec, sec), encoding="utf-8", newline="\n"
    )

    units = render_systemd_units(spec)
    for name, body in units.items():
        (output_dir / "systemd" / name).write_text(body, encoding="utf-8", newline="\n")

    if spec.tls == "letsencrypt":
        (output_dir / "nginx" / "silkwarp-acme.conf").write_text(
            render_nginx_acme_conf(spec), encoding="utf-8", newline="\n"
        )
    (output_dir / "nginx" / "silkwarp.conf").write_text(
        render_nginx_conf(spec), encoding="utf-8", newline="\n"
    )
    (output_dir / "client" / "silkwarp.config.json").write_text(
        render_client_config(spec), encoding="utf-8", newline="\n"
    )

    firewall_ports = compute_firewall_ports(spec)
    plan: dict[str, Any] = {
        "mode": spec.mode,
        "domain": spec.domain,
        "public_ip": spec.public_ip,
        "public_host": spec.public_host,
        "relay_host": spec.relay_host,
        "tls": spec.tls,
        "email": spec.email,
        "cp_path": spec.cp_path,
        "http_port": spec.http_port,
        "https_port": spec.https_port,
        "cp_port": spec.cp_port,
        "easytier_port": spec.easytier_port,
        "easytier_relay_port": spec.easytier_relay_port,
        "with_rustdesk": spec.with_rustdesk,
        "rustdesk_hbbs_port": spec.rustdesk_hbbs_port,
        "rustdesk_hbbr_port": spec.rustdesk_hbbr_port,
        "rustdesk_api_port": spec.rustdesk_api_port,
        "wol_port": spec.wol_port,
        "mesh_cidr": spec.mesh_cidr,
        "relay_mesh_ip": spec.relay_mesh_ip,
        "network_name": spec.network_name,
        "admin_user": spec.admin_user,
        "install_base": spec.install_base,
        "acme_webroot": spec.acme_webroot,
        "cert_path": spec.cert_path,
        "key_path": spec.key_path,
        "self_signed_san": compute_self_signed_san(spec) if spec.tls == "self-signed" else "",
        "api_url": spec.api_url,
        "systemd_units": list(units.keys()),
        "easytier_unit": "silkwarp-easytier-hub.service" if spec.mode == "single" else "silkwarp-easytier-coord.service",
        "firewall_ports": firewall_ports,
        "generated_secrets": sec.generated_keys,
        "preserved_secrets": sec.preserved_keys,
    }
    (output_dir / "plan.json").write_text(json.dumps(plan, indent=2, ensure_ascii=False) + "\n", encoding="utf-8", newline="\n")

    port_lines = "\n".join(
        f"  - {item['port']}/{item['proto']} ({item['role']})" for item in firewall_ports
    )
    summary = f"""SilkWarp Self-Host Plan
  Mode          : {spec.mode}
  API URL       : {spec.api_url}
  TLS           : {spec.tls}
  Public Host   : {spec.public_host}
  Relay Host    : {spec.relay_host}
  Admin User    : {spec.admin_user}
  Mesh Network  : {spec.network_name} ({spec.mesh_cidr}, Hub IP {spec.relay_mesh_ip})
  RustDesk      : {"enabled" if spec.with_rustdesk else "disabled"}
  Systemd Units : {", ".join(units.keys())}
  Open Ports    :
{port_lines}
  Secrets       : generated={len(sec.generated_keys)}, preserved={len(sec.preserved_keys)}
  Client Config : {output_dir / 'client' / 'silkwarp.config.json'}
"""
    (output_dir / "summary.txt").write_text(summary, encoding="utf-8", newline="\n")
    return plan


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Generate SilkWarp self-host configuration bundle")
    parser.add_argument("--mode", default="single", choices=["single", "split"])
    parser.add_argument("--domain", default="")
    parser.add_argument("--public-ip", default="")
    parser.add_argument("--relay-host", default="")
    parser.add_argument("--tls", default="", choices=["", "letsencrypt", "existing", "self-signed", "http-only"])
    parser.add_argument("--email", default="")
    parser.add_argument("--ssl-cert", default="")
    parser.add_argument("--ssl-key", default="")
    parser.add_argument("--cert-dir", default="")
    parser.add_argument("--path", default="/silkwarp")
    parser.add_argument("--http-port", type=int, default=80)
    parser.add_argument("--https-port", type=int, default=443)
    parser.add_argument("--cp-port", type=int, default=18800)
    parser.add_argument("--easytier-port", type=int, default=11010)
    parser.add_argument("--easytier-relay-port", type=int, default=None)
    parser.add_argument("--with-rustdesk", dest="with_rustdesk", action="store_true", default=None)
    parser.add_argument("--no-rustdesk", dest="with_rustdesk", action="store_false")
    parser.add_argument("--rustdesk-hbbs-port", type=int, default=21116)
    parser.add_argument("--rustdesk-hbbr-port", type=int, default=21117)
    parser.add_argument("--rustdesk-api-port", type=int, default=21114)
    parser.add_argument("--wol-port", type=int, default=9580)
    parser.add_argument("--mesh-cidr", default="10.144.0.0/24")
    parser.add_argument("--relay-mesh-ip", default="10.144.0.1")
    parser.add_argument("--network-name", default="silkwarp-team")
    parser.add_argument("--coord-network-name", default="silkwarp-coord-only")
    parser.add_argument("--admin-user", default="admin")
    parser.add_argument("--admin-password", default="")
    parser.add_argument("--install-base", default=DEFAULT_INSTALL_BASE)
    parser.add_argument("--acme-webroot", default=DEFAULT_ACME_WEBROOT)
    parser.add_argument("--existing-env", default="")
    parser.add_argument("--rotate-secrets", action="store_true")
    parser.add_argument("--output-dir", required=True)
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        spec = build_spec(args)
        existing_env = parse_env_file(Path(args.existing_env)) if args.existing_env else {}
        sec = _resolve_secrets(existing_env, args.admin_password, args.rotate_secrets)
        write_plan_artifacts(spec, sec, Path(args.output_dir))
    except ConfigValidationError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
