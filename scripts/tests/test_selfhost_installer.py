#!/usr/bin/env python3
"""Unit and integration tests for SilkWarp self-host planner and installer script."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPTS_DIR = REPO_ROOT / "scripts"
CP_DIR = REPO_ROOT / "server" / "control-plane"

if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))
if str(CP_DIR) not in sys.path:
    sys.path.insert(0, str(CP_DIR))

import app as cp_app  # noqa: E402
import selfhost_config as sc  # noqa: E402


def _find_bash() -> str | None:
    candidates = [
        shutil.which("bash"),
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\WorkBuddy\resources\vendor\PortableGit\bin\bash.exe",
    ]
    for cand in candidates:
        if cand and Path(cand).is_file():
            # Avoid Windows WSL stub if no distro is installed; verify simple echo works.
            proc = subprocess.run([cand, "-c", "echo ok"], capture_output=True, text=True, check=False)
            if proc.returncode == 0 and proc.stdout.strip() == "ok":
                return cand
    return None


class SelfHostInstallerTestCase(unittest.TestCase):
    def test_single_mode_domain_letsencrypt(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "out"
            rc = sc.main([
                "--mode", "single",
                "--domain", "sw.example.com",
                "--email", "ops@example.com",
                "--output-dir", str(out),
            ])
            self.assertEqual(rc, 0)

            plan = json.loads((out / "plan.json").read_text(encoding="utf-8"))
            self.assertEqual(plan["mode"], "single")
            self.assertEqual(plan["tls"], "letsencrypt")
            self.assertEqual(plan["api_url"], "https://sw.example.com/silkwarp")
            self.assertEqual(plan["easytier_unit"], "silkwarp-easytier-hub.service")
            self.assertFalse(plan["with_rustdesk"])
            self.assertFalse((out / "relay.env").exists())

            client_cfg = json.loads((out / "client" / "silkwarp.config.json").read_text(encoding="utf-8"))
            self.assertEqual(client_cfg["apiUrl"], "https://sw.example.com/silkwarp")
            self.assertEqual(client_cfg["signalingHost"], "sw.example.com")
            self.assertEqual(client_cfg["relayHost"], "sw.example.com")
            self.assertEqual(client_cfg["easytierCoordPort"], 11010)
            self.assertEqual(client_cfg["easytierRelayPort"], 11010)

            toml_text = (out / "easytier" / "config.toml").read_text(encoding="utf-8")
            self.assertIn('hostname = "silkwarp-hub"', toml_text)
            self.assertIn('relay_network_whitelist = "silkwarp-team"', toml_text)
            self.assertNotIn("no_tun = true", toml_text)

            nginx_acme = (out / "nginx" / "silkwarp-acme.conf").read_text(encoding="utf-8")
            self.assertIn("/.well-known/acme-challenge/", nginx_acme)

            nginx_final = (out / "nginx" / "silkwarp.conf").read_text(encoding="utf-8")
            self.assertIn("ssl_certificate /etc/letsencrypt/live/sw.example.com/fullchain.pem;", nginx_final)
            self.assertIn("return 301 https://$host$request_uri;", nginx_final)
            self.assertIn("location /silkwarp/ {", nginx_final)
            self.assertIn("proxy_pass http://127.0.0.1:18800/;", nginx_final)

            # Generated secrets are strong and never placeholders
            env_map = sc.parse_env_file(out / "control.env")
            for k in (
                "SILKWARP_ADMIN_PASSWORD",
                "SILKWARP_NETWORK_SECRET",
                "SILKWARP_COORD_SECRET",
                "SILKWARP_WOL_TOKEN",
                "SILKWARP_SESSION_SECRET",
            ):
                self.assertGreaterEqual(len(env_map[k]), 20)
                self.assertFalse(env_map[k].startswith("replace-with-"))

    def test_single_mode_ip_only_defaults_self_signed_and_rustdesk(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "out"
            rc = sc.main([
                "--mode", "single",
                "--public-ip", "203.0.113.10",
                "--with-rustdesk",
                "--output-dir", str(out),
            ])
            self.assertEqual(rc, 0)

            plan = json.loads((out / "plan.json").read_text(encoding="utf-8"))
            self.assertEqual(plan["tls"], "self-signed")
            self.assertEqual(plan["self_signed_san"], "IP:203.0.113.10")
            self.assertEqual(plan["api_url"], "https://203.0.113.10/silkwarp")
            self.assertTrue(plan["with_rustdesk"])
            self.assertIn("silkwarp-rustdesk-hbbs.service", plan["systemd_units"])
            self.assertIn("silkwarp-rustdesk-hbbr.service", plan["systemd_units"])

            port_pairs = {(p["port"], p["proto"]) for p in plan["firewall_ports"]}
            for expected in (
                ("443", "tcp"),
                ("11010", "tcp"),
                ("11010", "udp"),
                ("21115", "tcp"),
                ("21116", "tcp"),
                ("21116", "udp"),
                ("21117", "tcp"),
                ("21118", "tcp"),
            ):
                self.assertIn(expected, port_pairs)

            nginx_conf = (out / "nginx" / "silkwarp.conf").read_text(encoding="utf-8")
            self.assertIn("server_name _;", nginx_conf)
            self.assertIn("ssl_certificate /opt/silkwarp/ssl/fullchain.pem;", nginx_conf)

    def test_split_mode_generates_coord_and_matching_relay_env(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "out"
            rc = sc.main([
                "--mode", "split",
                "--domain", "coord.example.com",
                "--relay-host", "relay.example.com",
                "--output-dir", str(out),
            ])
            self.assertEqual(rc, 0)

            plan = json.loads((out / "plan.json").read_text(encoding="utf-8"))
            self.assertEqual(plan["mode"], "split")
            self.assertTrue(plan["with_rustdesk"])
            self.assertEqual(plan["easytier_unit"], "silkwarp-easytier-coord.service")
            self.assertNotIn("silkwarp-rustdesk-hbbr.service", plan["systemd_units"])
            self.assertTrue((out / "relay.env").is_file())

            control_env = sc.parse_env_file(out / "control.env")
            relay_env = sc.parse_env_file(out / "relay.env")
            self.assertEqual(relay_env["SILKWARP_SIGNALING_HOST"], "coord.example.com")
            self.assertEqual(relay_env["SILKWARP_RELAY_HOST"], "relay.example.com")
            self.assertEqual(relay_env["SILKWARP_NETWORK_SECRET"], control_env["SILKWARP_NETWORK_SECRET"])
            self.assertEqual(relay_env["SILKWARP_WOL_TOKEN"], control_env["SILKWARP_WOL_TOKEN"])
            self.assertNotEqual(control_env["SILKWARP_COORD_SECRET"], control_env["SILKWARP_NETWORK_SECRET"])

            toml_text = (out / "easytier" / "config.toml").read_text(encoding="utf-8")
            self.assertIn("no_tun = true", toml_text)
            self.assertIn('relay_network_whitelist = ""', toml_text)
            self.assertIn('network_name = "silkwarp-coord-only"', toml_text)

    def test_root_path_custom_port_existing_tls_and_http_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out1 = Path(tmp) / "existing"
            rc1 = sc.main([
                "--domain", "sw.example.com",
                "--tls", "existing",
                "--ssl-cert", "/etc/custom/fullchain.pem",
                "--ssl-key", "/etc/custom/privkey.pem",
                "--path", "/",
                "--https-port", "8443",
                "--output-dir", str(out1),
            ])
            self.assertEqual(rc1, 0)
            plan1 = json.loads((out1 / "plan.json").read_text(encoding="utf-8"))
            self.assertEqual(plan1["api_url"], "https://sw.example.com:8443")
            nginx1 = (out1 / "nginx" / "silkwarp.conf").read_text(encoding="utf-8")
            self.assertIn("listen 8443 ssl;", nginx1)
            self.assertIn("ssl_certificate /etc/custom/fullchain.pem;", nginx1)
            self.assertIn("proxy_pass http://127.0.0.1:18800;", nginx1)

            out2 = Path(tmp) / "http_only"
            rc2 = sc.main([
                "--public-ip", "203.0.113.20",
                "--tls", "http-only",
                "--http-port", "8080",
                "--output-dir", str(out2),
            ])
            self.assertEqual(rc2, 0)
            plan2 = json.loads((out2 / "plan.json").read_text(encoding="utf-8"))
            self.assertEqual(plan2["api_url"], "http://203.0.113.20:8080/silkwarp")
            nginx2 = (out2 / "nginx" / "silkwarp.conf").read_text(encoding="utf-8")
            self.assertNotIn("ssl_certificate", nginx2)
            self.assertIn("listen 8080;", nginx2)

    def test_secret_idempotency_placeholder_replacement_and_rotation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out1 = Path(tmp) / "run1"
            self.assertEqual(sc.main(["--domain", "sw.example.com", "--output-dir", str(out1)]), 0)
            env1 = sc.parse_env_file(out1 / "control.env")

            # Add simulated generated RustDesk key and placeholder session secret in an override file
            custom_env = Path(tmp) / "existing.env"
            lines = (out1 / "control.env").read_text(encoding="utf-8").splitlines()
            patched = []
            for line in lines:
                if line.startswith("RUSTDESK_PUBLIC_KEY="):
                    patched.append("RUSTDESK_PUBLIC_KEY=testPublicKeyBase64==")
                elif line.startswith("SILKWARP_WOL_TOKEN="):
                    patched.append("SILKWARP_WOL_TOKEN=replace-with-strong-wol-token")
                else:
                    patched.append(line)
            custom_env.write_text("\n".join(patched) + "\n", encoding="utf-8")

            out2 = Path(tmp) / "run2"
            self.assertEqual(
                sc.main([
                    "--domain", "sw.example.com",
                    "--existing-env", str(custom_env),
                    "--output-dir", str(out2),
                ]),
                0,
            )
            env2 = sc.parse_env_file(out2 / "control.env")
            self.assertEqual(env2["SILKWARP_ADMIN_PASSWORD"], env1["SILKWARP_ADMIN_PASSWORD"])
            self.assertEqual(env2["SILKWARP_NETWORK_SECRET"], env1["SILKWARP_NETWORK_SECRET"])
            self.assertEqual(env2["RUSTDESK_PUBLIC_KEY"], "testPublicKeyBase64==")
            # Placeholder must be replaced with a new random token
            self.assertNotEqual(env2["SILKWARP_WOL_TOKEN"], "replace-with-strong-wol-token")
            self.assertGreaterEqual(len(env2["SILKWARP_WOL_TOKEN"]), 24)

            out3 = Path(tmp) / "run3"
            self.assertEqual(
                sc.main([
                    "--domain", "sw.example.com",
                    "--existing-env", str(custom_env),
                    "--rotate-secrets",
                    "--output-dir", str(out3),
                ]),
                0,
            )
            env3 = sc.parse_env_file(out3 / "control.env")
            self.assertNotEqual(env3["SILKWARP_ADMIN_PASSWORD"], env1["SILKWARP_ADMIN_PASSWORD"])
            self.assertNotEqual(env3["SILKWARP_NETWORK_SECRET"], env1["SILKWARP_NETWORK_SECRET"])
            self.assertEqual(env3["RUSTDESK_PUBLIC_KEY"], "")

    def test_validation_rejects_bad_inputs_and_injections(self) -> None:
        bad_cases = [
            ["--mode", "single", "--output-dir", "x"],  # missing domain/public-ip
            ["--mode", "split", "--domain", "sw.example.com", "--output-dir", "x"],  # missing relay-host
            ["--mode", "single", "--public-ip", "203.0.113.10", "--tls", "letsencrypt", "--output-dir", "x"],
            ["--mode", "single", "--domain", "sw.example.com", "--tls", "existing", "--output-dir", "x"],
            ["--mode", "single", "--domain", "sw.example.com;rm -rf /", "--output-dir", "x"],
            ["--mode", "single", "--domain", "sw.example.com", "--network-name", "bad team", "--output-dir", "x"],
            ["--mode", "single", "--domain", "sw.example.com", "--path", "/bad;path", "--output-dir", "x"],
            ["--mode", "single", "--domain", "sw.example.com", "--http-port", "443", "--https-port", "443", "--output-dir", "x"],
            ["--mode", "single", "--domain", "sw.example.com", "--relay-mesh-ip", "192.168.1.5", "--output-dir", "x"],
        ]
        for argv in bad_cases:
            with self.subTest(argv=argv):
                rc = sc.main(argv)
                self.assertEqual(rc, 2)

    def test_integration_with_control_plane_config_loader(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "out"
            rc = sc.main([
                "--mode", "single",
                "--domain", "sw.example.com",
                "--with-rustdesk",
                "--output-dir", str(out),
            ])
            self.assertEqual(rc, 0)
            env_map = sc.parse_env_file(out / "control.env")
            env_map["SILKWARP_CONFIG_FILE"] = str(Path(tmp) / "nonexistent.json")

            with mock.patch.dict(os.environ, env_map, clear=True):
                cfg = cp_app.ControlPlaneConfig.from_env()
                payload = cp_app.build_bootstrap_payload(
                    cfg,
                    {"id": "dev-1", "name": "GPU-Host", "os": "windows", "mesh_ip": "10.144.0.10"},
                )

            self.assertEqual(cfg.api_url, "https://sw.example.com/silkwarp")
            self.assertEqual(cfg.admin_user, "admin")
            self.assertEqual(payload["api_url"], "https://sw.example.com/silkwarp")
            self.assertEqual(payload["easytier"]["network_name"], "silkwarp-team")
            self.assertEqual(payload["easytier"]["network_secret"], env_map["SILKWARP_NETWORK_SECRET"])
            self.assertEqual(
                payload["easytier"]["peers"],
                [
                    "udp://sw.example.com:11010",
                    "tcp://sw.example.com:11010",
                    "udp://sw.example.com:11010",
                    "tcp://sw.example.com:11010",
                ],
            )
            self.assertEqual(payload["wol"]["url"], "http://10.144.0.1:9580")
            self.assertEqual(payload["wol"]["token"], env_map["SILKWARP_WOL_TOKEN"])

    def test_shell_script_line_endings_syntax_and_dry_run(self) -> None:
        for script_path in (SCRIPTS_DIR / "install-selfhost.sh", SCRIPTS_DIR / "selfhost_config.py"):
            raw = script_path.read_bytes()
            self.assertNotIn(b"\r\n", raw, f"{script_path.name} must use LF line endings only")

        bash_exe = _find_bash()
        if not bash_exe:
            self.skipTest("No working bash executable available on this host")

        syntax = subprocess.run(
            [bash_exe, "-n", str(SCRIPTS_DIR / "install-selfhost.sh")],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(syntax.returncode, 0, syntax.stderr)

        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "preview"
            env = os.environ.copy()
            env["PYTHON_BIN_OVERRIDE"] = Path(sys.executable).as_posix()

            proc = subprocess.run(
                [
                    bash_exe,
                    (SCRIPTS_DIR / "install-selfhost.sh").as_posix(),
                    "--dry-run",
                    "--mode", "single",
                    "--domain", "sw.example.com",
                    "--email", "ops@example.com",
                    "--yes",
                    "--output-dir", out_dir.as_posix(),
                ],
                cwd=str(REPO_ROOT),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}")
            self.assertIn("[DRY RUN]", proc.stdout)
            self.assertIn("https://sw.example.com/silkwarp", proc.stdout)
            self.assertTrue((out_dir / "plan.json").is_file())
            self.assertTrue((out_dir / "client" / "silkwarp.config.json").is_file())


if __name__ == "__main__":
    unittest.main()
