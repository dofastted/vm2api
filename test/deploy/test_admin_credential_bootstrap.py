"""#4436: the panel must never be seeded with a publicly known admin password.

Covers the two shipped entry points (one-click installer and container entrypoint)
across new install, legacy default install, custom credentials and restart.
Local isolated temp configs with synthetic data only: no real deployment, no real
credentials, no network, no docker.
"""

import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

REPO = Path(__file__).resolve().parents[2]
INSTALLER = REPO / "deploy" / "install.sh"
ENTRYPOINT = REPO / "scripts" / "docker-entrypoint.sh"
ENV_EXAMPLES = (REPO / ".env.example", REPO / "docs" / "deploy" / "env.example")

LEAKED_DEFAULT = "123456"
INSTALLER_DEFS, INSTALLER_DISPATCH, _ = INSTALLER.read_text().partition('\nCOMMAND="install"\n')
if not INSTALLER_DISPATCH:
    raise RuntimeError("Installer command dispatch marker not found")


def _env_value(path: Path, name: str):
    if not path.is_file():
        return None
    for line in path.read_text().splitlines():
        if line.startswith(f"{name}="):
            return line.split("=", 1)[1]
    return None


def run_installer_env_seed(install_dir: Path, seed_lines=""):
    """Run the installer's real `ensure_env` against a temp INSTALL_DIR.

    Calls the production function (not a copy of its body) so that weakening the
    seeding line is caught here.
    """
    envf = install_dir / ".env"
    envf.write_text(seed_lines)
    (install_dir / ".env.example").write_text("VM2API_ADMIN_USER=admin\nVM2API_ADMIN_PASSWORD=\n")
    body = f"""
INSTALL_DIR={install_dir}
ensure_env image >/dev/null 2>&1 || true
printf 'SEEDED=%s\\n' "${{WROTE_GENERATED_PASSWORD:-0}}"
"""
    return subprocess.run(
        ["bash", "-s"],
        input=INSTALLER_DEFS + body,
        env={**os.environ, "INSTALL_DIR": str(install_dir)},
        capture_output=True,
        text=True,
        timeout=30,
    )


def _entrypoint_admin_password_block():
    """The real `VM2API_ADMIN_PASSWORD` block from scripts/docker-entrypoint.sh, verbatim."""
    text = ENTRYPOINT.read_text()
    match = re.search(
        r'^if \[ -z "\$\{VM2API_ADMIN_PASSWORD:-\}" \]; then\n.*?^fi$',
        text,
        re.S | re.M,
    )
    if not match:
        raise RuntimeError("admin-password block not found in docker-entrypoint.sh")
    return match.group(0)


def run_entrypoint_seed(env_file: Path, preset_password=None):
    """Drive the entrypoint's real admin-credential block against a temp .env.

    The block itself is lifted from the shipped script (not re-implemented), so a
    regression in production code shows up here.
    """
    body = f"""
set -euo pipefail
ENVF={env_file}
VM2API_ADMIN_PASSWORD={preset_password or ""}
{_entrypoint_admin_password_block()}
printf 'EFFECTIVE=%s\\n' "$VM2API_ADMIN_PASSWORD"
"""
    helpers = _extract_shell_functions(ENTRYPOINT.read_text(), ("env_get_file", "env_upsert_if_empty", "rand_hex"))
    return subprocess.run(
        ["bash", "-s"],
        input=helpers + body,
        capture_output=True,
        text=True,
        timeout=20,
    )


def _extract_shell_functions(text, names):
    out = []
    for name in names:
        match = re.search(rf"^{re.escape(name)}\(\) \{{.*?^\}}$", text, re.S | re.M)
        if not match:
            raise RuntimeError(f"shell helper {name}() not found in docker-entrypoint.sh")
        out.append(match.group(0))
    return "\n".join(out) + "\n"


class ShippedTemplatesTests(unittest.TestCase):
    """The repo must not ship a fixed admin password anywhere an operator copies."""

    def test_env_examples_ship_no_fixed_admin_password(self):
        for path in ENV_EXAMPLES:
            with self.subTest(path=path.relative_to(REPO)):
                value = _env_value(path, "VM2API_ADMIN_PASSWORD")
                self.assertIsNotNone(value, "the key must still be documented")
                self.assertEqual(
                    value.strip(), "", f"{path.name} must ship an empty admin password (#4436)"
                )

    def test_entry_points_do_not_hardcode_the_leaked_default(self):
        for path in (INSTALLER, ENTRYPOINT):
            with self.subTest(path=path.relative_to(REPO)):
                for line in path.read_text().splitlines():
                    if "ADMIN_PASSWORD" in line and LEAKED_DEFAULT in line:
                        self.fail(f"{path.name} still seeds the public default: {line.strip()}")

    def test_entry_points_do_not_print_the_generated_password(self):
        """A generated secret must not reach stdout/stderr or container logs."""
        for path in (INSTALLER, ENTRYPOINT):
            with self.subTest(path=path.relative_to(REPO)):
                for line in path.read_text().splitlines():
                    stripped = line.strip()
                    if not stripped.startswith(("echo", "info", "ok", "warn")):
                        continue
                    self.assertNotIn(
                        "$VM2API_ADMIN_PASSWORD",
                        stripped,
                        f"{path.name} must not echo the admin password",
                    )
                    self.assertNotIn("${VM2API_ADMIN_PASSWORD}", stripped)


class InstallerSeedTests(unittest.TestCase):
    """deploy/install.sh: new install, custom value, restart idempotence."""

    def test_new_install_generates_unique_strong_password(self):
        seen = set()
        for _ in range(3):
            with tempfile.TemporaryDirectory() as tmp:
                install_dir = Path(tmp)
                proc = run_installer_env_seed(install_dir)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                value = _env_value(install_dir / ".env", "VM2API_ADMIN_PASSWORD")
                self.assertIsNotNone(value, proc.stderr)
                self.assertNotEqual(value, LEAKED_DEFAULT)
                self.assertGreaterEqual(len(value), 16, "generated password must be long")
                self.assertNotIn(value, proc.stdout, "must not be printed to stdout")
                self.assertNotIn(value, proc.stderr, "must not be printed to stderr")
                seen.add(value)
        self.assertEqual(len(seen), 3, "each install must get a distinct password")

    def test_custom_password_is_preserved(self):
        with tempfile.TemporaryDirectory() as tmp:
            install_dir = Path(tmp)
            proc = run_installer_env_seed(
                install_dir, "VM2API_ADMIN_PASSWORD=operator-chosen-secret\n"
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(
                _env_value(install_dir / ".env", "VM2API_ADMIN_PASSWORD"),
                "operator-chosen-secret",
                "an operator's own credential must never be rewritten",
            )

    def test_existing_legacy_default_install_is_rotated_not_locked_out(self):
        """An upgrade of a host still on 123456 rotates it in .env (the panel refuses 123456
        and its startup recovery moves the stored hash onto the new value)."""
        with tempfile.TemporaryDirectory() as tmp:
            install_dir = Path(tmp)
            proc = run_installer_env_seed(
                install_dir, f"VM2API_ADMIN_PASSWORD={LEAKED_DEFAULT}\n"
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            value = _env_value(install_dir / ".env", "VM2API_ADMIN_PASSWORD")
            self.assertIsNotNone(value)
            self.assertNotEqual(value, LEAKED_DEFAULT, "the public default must be rotated")
            self.assertGreaterEqual(len(value), 16)
            self.assertIn("SEEDED=1", proc.stdout)
            self.assertNotIn(value, proc.stdout, "must not be printed to stdout")
            self.assertNotIn(value, proc.stderr, "must not be printed to stderr")
            # Idempotent: a second upgrade keeps the rotated value.
            run_installer_env_seed(install_dir, seed_lines=(install_dir / ".env").read_text())
            self.assertEqual(_env_value(install_dir / ".env", "VM2API_ADMIN_PASSWORD"), value)

    def test_restart_does_not_regenerate(self):
        with tempfile.TemporaryDirectory() as tmp:
            install_dir = Path(tmp)
            self.assertEqual(run_installer_env_seed(install_dir).returncode, 0)
            envf = install_dir / ".env"
            first = _env_value(envf, "VM2API_ADMIN_PASSWORD")
            self.assertTrue(first, "first run must seed a password")
            # Re-run the same real entry point: an upgrade/restart must be idempotent.
            run_installer_env_seed(install_dir, seed_lines=envf.read_text())
            self.assertEqual(
                _env_value(envf, "VM2API_ADMIN_PASSWORD"),
                first,
                "a restart must keep the same password (idempotent seeding)",
            )


def _has_gnu_sed():
    """The entrypoint uses GNU `sed -i` semantics; it only ever runs in the Linux image."""
    probe = subprocess.run(
        ["bash", "-c", 'f=$(mktemp); echo a=1 >"$f"; sed -i "s|^a=.*|a=2|" "$f" 2>/dev/null'],
        capture_output=True,
    )
    return probe.returncode == 0


@unittest.skipUnless(_has_gnu_sed(), "docker-entrypoint.sh needs GNU sed (runs in the Linux image)")
class EntrypointSeedTests(unittest.TestCase):
    """scripts/docker-entrypoint.sh: the container path, same four scenarios."""

    def test_empty_password_is_generated_not_defaulted(self):
        with tempfile.TemporaryDirectory() as tmp:
            envf = Path(tmp) / ".env"
            envf.write_text("VM2API_ADMIN_PASSWORD=\n")
            proc = run_entrypoint_seed(envf)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            value = _env_value(envf, "VM2API_ADMIN_PASSWORD")
            self.assertNotEqual(value, LEAKED_DEFAULT, "#4436: no public default in containers")
            self.assertGreaterEqual(len(value or ""), 16)
            self.assertNotIn(value, proc.stderr, "must not be written to container logs")

    def test_preset_password_is_preserved(self):
        with tempfile.TemporaryDirectory() as tmp:
            envf = Path(tmp) / ".env"
            envf.write_text("VM2API_ADMIN_PASSWORD=operator-chosen-secret\n")
            proc = run_entrypoint_seed(envf, preset_password="operator-chosen-secret")
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("EFFECTIVE=operator-chosen-secret", proc.stdout)
            self.assertEqual(
                _env_value(envf, "VM2API_ADMIN_PASSWORD"), "operator-chosen-secret"
            )

    def test_existing_legacy_default_is_preserved_on_restart(self):
        with tempfile.TemporaryDirectory() as tmp:
            envf = Path(tmp) / ".env"
            envf.write_text(f"VM2API_ADMIN_PASSWORD={LEAKED_DEFAULT}\n")
            proc = run_entrypoint_seed(envf, preset_password=LEAKED_DEFAULT)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(
                _env_value(envf, "VM2API_ADMIN_PASSWORD"),
                LEAKED_DEFAULT,
                "existing deployments must not be locked out by the upgrade",
            )

    def test_restart_keeps_the_generated_password(self):
        with tempfile.TemporaryDirectory() as tmp:
            envf = Path(tmp) / ".env"
            envf.write_text("VM2API_ADMIN_PASSWORD=\n")
            self.assertEqual(run_entrypoint_seed(envf).returncode, 0)
            first = _env_value(envf, "VM2API_ADMIN_PASSWORD")
            self.assertEqual(run_entrypoint_seed(envf).returncode, 0)
            self.assertEqual(
                _env_value(envf, "VM2API_ADMIN_PASSWORD"),
                first,
                "restarting a container must not rotate the admin password",
            )


    def test_an_unwritable_env_refuses_to_start_instead_of_locking_the_operator_out(self):
        """Hand-written docker compose: the host .env is not inside the container.

        A password generated here would only live in this process and change on every
        restart, so the operator could never read it back. Refusing to start, with the
        fix spelled out, is the honest answer (maintainer review of #4459).
        """
        with tempfile.TemporaryDirectory() as tmp:
            missing = Path(tmp) / "not-mounted" / ".env"
            proc = run_entrypoint_seed(missing)
            self.assertNotEqual(proc.returncode, 0, "must not start with an unreadable password")
            self.assertIn("VM2API_ADMIN_PASSWORD", proc.stderr)
            self.assertNotIn(
                "EFFECTIVE=", proc.stdout, "the credential block must not fall through"
            )
            self.assertFalse(missing.exists())

    def test_the_refusal_message_does_not_suggest_the_old_default(self):
        with tempfile.TemporaryDirectory() as tmp:
            proc = run_entrypoint_seed(Path(tmp) / "absent" / ".env")
            self.assertNotIn(LEAKED_DEFAULT, proc.stderr)
            self.assertNotIn(LEAKED_DEFAULT, proc.stdout)


class LegacyDefaultLoginTests(unittest.TestCase):
    """#4436 follow-up: the public default must not buy admin on an existing install."""

    def test_panel_login_refuses_the_public_default(self):
        auth = (REPO / "crates/control-plane/vm2-panel/src/auth.rs").read_text()
        self.assertIn(
            f'PUBLIC_DEFAULT_ADMIN_PASSWORD: &str = "{LEAKED_DEFAULT}"',
            auth,
            "verify_panel_login must know which password is the public factory one",
        )
        self.assertIn(
            "rotate_public_default_admin_password",
            auth,
            "and must ship the host-side recovery that keeps operators from being locked out",
        )

    def test_recovery_is_documented_for_operators(self):
        deploy = (REPO / "docs/DEPLOY.md").read_text()
        self.assertIn("VM2API_ADMIN_PASSWORD", deploy)
        self.assertNotIn(
            f"`admin` / `{LEAKED_DEFAULT}`",
            deploy,
            "DEPLOY.md must stop telling operators to sign in with the public default",
        )


class OnboardingDetectionTests(unittest.TestCase):
    """The panel must still be able to flag legacy installs that kept the old default."""

    def test_panel_keeps_detecting_the_legacy_default(self):
        onboarding = (
            REPO / "crates/control-plane/vm2-panel/src/handlers/onboarding.rs"
        ).read_text()
        self.assertIn(
            f'DEFAULT_ADMIN_PASSWORD: &str = "{LEAKED_DEFAULT}"',
            onboarding,
            "detection of pre-existing default installs must stay, so the onboarding "
            "step can still tell an upgraded operator to rotate",
        )


if __name__ == "__main__":
    unittest.main()
