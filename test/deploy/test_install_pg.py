"""Behavioral tests for PostgreSQL install.sh, install-pg.sh, and replace-db-to-pg.sh flows."""

from contextlib import closing
import os
from pathlib import Path
import pty
import re
import select
import shutil
import signal
import sqlite3
import stat
import subprocess
import tempfile
import time
import unittest


REPO_ROOT = Path(__file__).resolve().parents[2]
INSTALLER = REPO_ROOT / "deploy" / "install.sh"
INSTALL_PG = REPO_ROOT / "deploy" / "install-pg.sh"
BG_DEPLOY = REPO_ROOT / "deploy" / "bluegreen" / "bg-deploy.sh"
REPLACE_PG = REPO_ROOT / "deploy" / "replace-db-to-pg.sh"

DEFINITIONS, DISPATCH, _ = INSTALLER.read_text(encoding="utf-8").partition('\nCOMMAND="install"\n')
if not DISPATCH:
    raise RuntimeError("Installer command dispatch marker not found")


def run_defs(
    body: str, extra_env: dict[str, str] | None = None, no_tty: bool = False
) -> subprocess.CompletedProcess:
    env = os.environ.copy()
    env.update(extra_env or {})
    return subprocess.run(
        ["bash", "-s"],
        input=DEFINITIONS + "\n" + body,
        env=env,
        capture_output=True,
        text=True,
        timeout=15,
        # setsid: the child has no controlling terminal, as under cron, CI or ssh without -t.
        start_new_session=no_tty,
    )


def make_exe(path: Path, content: str) -> None:
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


class CragOsSyncFailureTests(unittest.TestCase):
    def test_default_crag_update_continues_when_os_asset_sync_fails(self):
        res = run_defs(
            "HOST_ARCH=amd64\nrefresh_kvm_runner_images() { :; }\n"
            "sync_crag_debian13_os() { return 1; }\ncmd_update_crag() { echo CRAG_UPDATED; }\n"
            "update_default_crag\necho \"rc=$?\"\n"
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("CRAG_UPDATED", res.stdout)
        self.assertIn("rc=0", res.stdout)
        self.assertIn("crag-os-sync", res.stdout + res.stderr)

    def test_explicit_crag_os_sync_command_still_reports_failure(self):
        res = run_defs(
            "need_root() { :; }\nresolve_host_arch() { HOST_ARCH=amd64; }\n"
            "sync_crag_debian13_os() { return 1; }\ncmd_sync_crag_os || echo \"rc=$?\"\n"
        )
        self.assertIn("rc=1", res.stdout)


class BlueGreenKitUpgradeTests(unittest.TestCase):
    """An image install gets the blue/green scripts of the release it moves to; operator config stays."""

    KIT = ("bg-deploy.sh", "compose.bluegreen.yml", "migration-guard.mjs")
    OPERATOR = {
        "bluegreen/active": "blue\n",
        "bluegreen/bg.env": "BG_HOST=10.0.0.1\n",
        "bluegreen/override.yml": "services: {}\n",
    }

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="vm2api bluegreen ")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name) / "installed"
        self.old = {
            "VERSION": "2.0.261\n",
            "docker-compose.yml": "services:\n  vm2api: {}\n",
            ".env": "VM2API_IMAGE_TAG=v2.0.261\nVM2API_DB_DRIVER=postgres\n",
            **self.OPERATOR,
            **{f"deploy/bluegreen/{name}": f"old {name}\n" for name in self.KIT},
            "deploy/bluegreen/haproxy.cfg.example": "bind :9999 # edited by the operator\n",
        }
        for name, content in self.old.items():
            (self.root / name).parent.mkdir(parents=True, exist_ok=True)
            (self.root / name).write_text(content, encoding="utf-8")
        (self.root / "deploy/bluegreen/bg-deploy.sh").chmod(0o755)

    def upgrade(self, target: str = "v2.0.262", body: str = "cmd_upgrade") -> subprocess.CompletedProcess:
        return run_defs(
            f"""
INSTALL_DIR="{self.root}"
TARGET_VERSION={target}
need_root() {{ :; }}
require_cmds() {{ :; }}
resolve_host_arch() {{ HOST_ARCH=amd64; }}
print_banner() {{ :; }}
print_login_banner() {{ :; }}
release_notes() {{ :; }}
print_changelog_slice() {{ :; }}
prepare_arm64_host() {{ :; }}
prepare_crag_host() {{ :; }}
prepare_docker_crag_apparmor() {{ :; }}
prepare_gemini_host() {{ :; }}
run_upgrade_vm_maintain() {{ :; }}
compose() {{ echo FORBIDDEN_COMPOSE; return 99; }}
SYNC_WRAP=0
fetch_file() {{ printf '%s %s\\n' "$1" "$2" > "$3.new" && mv -f "$3.new" "$3"; }}
{body}
"""
        )

    def read(self, name: str) -> str:
        return (self.root / name).read_text(encoding="utf-8")

    def test_upgrade_and_rollback_install_the_scripts_of_the_target_release(self):
        previous = self.old
        for target in ("v2.0.262", "v2.0.253"):
            with self.subTest(target=target):
                res = self.upgrade(target)
                self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
                for name in self.KIT:
                    path = f"deploy/bluegreen/{name}"
                    self.assertEqual(self.read(path), f"{target} {path}\n")
                    self.assertEqual(self.read(f"{path}.bak"), previous[path])
                self.assertTrue(os.access(self.root / "deploy/bluegreen/bg-deploy.sh", os.X_OK))
                previous = {f"deploy/bluegreen/{n}": self.read(f"deploy/bluegreen/{n}") for n in self.KIT}

    def test_a_release_without_the_full_kit_leaves_the_scripts_alone(self):
        res = self.upgrade("v1.4.200", body="start_stack() { :; }\ncmd_upgrade")
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        for name in self.KIT:
            path = f"deploy/bluegreen/{name}"
            self.assertEqual(self.read(path), self.old[path])

    def test_operator_configuration_is_not_overwritten(self):
        res = self.upgrade()
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        for name, content in self.OPERATOR.items():
            self.assertEqual(self.read(name), content, name)
        example = "deploy/bluegreen/haproxy.cfg.example"
        self.assertEqual(self.read(example), self.old[example])

    def test_either_the_script_directory_or_an_active_color_selects_the_kit(self):
        example = "deploy/bluegreen/haproxy.cfg.example"
        with self.subTest("scripts downloaded, never switched"):
            shutil.rmtree(self.root / "bluegreen")
            res = self.upgrade(body="start_stack() { :; }\ncmd_upgrade")
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertTrue(self.read("deploy/bluegreen/bg-deploy.sh").startswith("v2.0.262 "))
        with self.subTest("active color, scripts missing"):
            shutil.rmtree(self.root / "deploy")
            (self.root / "bluegreen").mkdir()
            (self.root / "bluegreen/active").write_text("blue\n", encoding="utf-8")
            res = self.upgrade()
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            for name in self.KIT:
                self.assertEqual(self.read(f"deploy/bluegreen/{name}"), f"v2.0.262 deploy/bluegreen/{name}\n")
            self.assertEqual(self.read(example), f"v2.0.262 {example}\n")
            self.assertTrue(os.access(self.root / "deploy/bluegreen/bg-deploy.sh", os.X_OK))

    def test_an_aborted_upgrade_puts_the_old_scripts_back(self):
        failures = {
            "host preparation": "prepare_crag_host() { return 1; }\ncmd_upgrade",
            # The overlay must match the script, so a failed download cannot leave a mixed pair.
            "download": """fetch_file() {
  [ "$2" != deploy/bluegreen/compose.bluegreen.yml ] || exit 1
  printf '%s %s\\n' "$1" "$2" > "$3.new" && mv -f "$3.new" "$3"
}
cmd_upgrade""",
        }
        for label, body in failures.items():
            with self.subTest(label):
                res = self.upgrade(body=body)
                self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
                for name, content in self.old.items():
                    self.assertEqual(self.read(name), content, name)
                self.assertEqual(list((self.root / "deploy/bluegreen").glob("*.bak")), [])
                self.assertTrue(os.access(self.root / "deploy/bluegreen/bg-deploy.sh", os.X_OK))

    def test_single_container_installs_get_no_blue_green_files(self):
        shutil.rmtree(self.root / "deploy")
        shutil.rmtree(self.root / "bluegreen")
        res = self.upgrade(body="start_stack() { :; }\ncmd_upgrade")
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertFalse((self.root / "deploy/bluegreen").exists())


class InstallPgEnvAndComposeTests(unittest.TestCase):
    def test_env_set_preserves_query_ampersands_and_special_chars(self):
        with tempfile.TemporaryDirectory() as tmp:
            envf = Path(tmp) / ".env"
            envf.write_text("DATABASE_URL=old\nKEEP=1\n", encoding="utf-8")
            dsn = "postgresql://vm2api:p@ss&w|rd@db.example.com:5432/vm2api?sslmode=require&connect_timeout=10"
            res = run_defs(
                f'INSTALL_DIR="{tmp}"\nenv_set DATABASE_URL "$TEST_DSN"\nenv_get DATABASE_URL\n',
                extra_env={"TEST_DSN": dsn},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(res.stdout.strip(), dsn)
            self.assertIn("KEEP=1", envf.read_text(encoding="utf-8"))

    def test_sqlite_upgrade_starts_only_vm2api_with_no_deps(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / ".env.example").write_text("VM2API_DB_DRIVER=\nPORT=8787\n", encoding="utf-8")
            (Path(tmp) / "data").mkdir()
            (Path(tmp) / "data" / "kin.db").write_text("sqlite", encoding="utf-8")
            trace = Path(tmp) / "compose.log"
            body = f"""
INSTALL_DIR="{tmp}"
HOST_ARCH=amd64
prepare_crag_host() {{ :; }}
prepare_docker_crag_apparmor() {{ :; }}
resolve_local_db_ports() {{ :; }}
wait_health() {{ :; }}
verify_db_runtime() {{ :; }}
refresh_slot_services() {{ :; }}
node_preflight() {{ :; }}
compose() {{ echo "$*" >> "{trace}"; return 0; }}
ensure_env
start_stack
"""
            res = run_defs(body)
            self.assertEqual(res.returncode, 0, res.stderr)
            calls = trace.read_text(encoding="utf-8").splitlines()
            self.assertEqual(calls, ["pull vm2api", "up -d --no-deps vm2api"])
            self.assertIn("VM2API_DB_DRIVER=sqlite", (Path(tmp) / ".env").read_text(encoding="utf-8"))

    def test_external_database_url_and_no_redis_skip_local_containers(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / ".env.example").write_text("PORT=8787\n", encoding="utf-8")
            trace = Path(tmp) / "compose.log"
            body = f"""
INSTALL_DIR="{tmp}"
HOST_ARCH=amd64
DATABASE_URL_ARG="postgresql://u:p@cloud.example.com:5432/vm2api?sslmode=require&app=vm2api"
NO_REDIS=1
prepare_crag_host() {{ :; }}
prepare_docker_crag_apparmor() {{ :; }}
resolve_local_db_ports() {{ :; }}
wait_health() {{ :; }}
verify_db_runtime() {{ :; }}
refresh_slot_services() {{ :; }}
node_preflight() {{ :; }}
compose() {{ echo "$*" >> "{trace}"; return 0; }}
ensure_env
start_stack
"""
            res = run_defs(body)
            self.assertEqual(res.returncode, 0, res.stderr)
            calls = trace.read_text(encoding="utf-8").splitlines()
            self.assertEqual(calls, ["pull vm2api", "up -d --no-deps vm2api"])
            env_text = (Path(tmp) / ".env").read_text(encoding="utf-8")
            self.assertIn("VM2API_DB_DRIVER=postgres", env_text)
            self.assertIn("VM2API_REDIS_DISABLED=1", env_text)
            self.assertIn("sslmode=require&app=vm2api", env_text)

    def test_local_pg_with_no_redis_starts_only_postgres_and_vm2api_no_deps(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / ".env.example").write_text("PORT=8787\n", encoding="utf-8")
            trace = Path(tmp) / "compose.log"
            body = f"""
INSTALL_DIR="{tmp}"
HOST_ARCH=amd64
NO_REDIS=1
prepare_crag_host() {{ :; }}
prepare_docker_crag_apparmor() {{ :; }}
resolve_local_db_ports() {{ :; }}
wait_local_service_ready() {{ echo "wait:$1" >> "{trace}"; return 0; }}
wait_health() {{ :; }}
verify_db_runtime() {{ :; }}
refresh_slot_services() {{ :; }}
node_preflight() {{ :; }}
compose() {{ echo "$*" >> "{trace}"; return 0; }}
ensure_env
start_stack
"""
            res = run_defs(body)
            self.assertEqual(res.returncode, 0, res.stderr)
            calls = trace.read_text(encoding="utf-8").splitlines()
            self.assertEqual(
                calls,
                [
                    "pull postgres vm2api",
                    "up -d postgres",
                    "wait:postgres",
                    "up -d --no-deps vm2api",
                ],
            )

    def test_auto_migrate_defers_external_dsn_during_upgrade_to_protect_existing_sqlite(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / ".env.example").write_text("PORT=8787\n", encoding="utf-8")
            (Path(tmp) / "data").mkdir()
            (Path(tmp) / "data" / "kin.db").write_text("sqlite", encoding="utf-8")
            body = f"""
INSTALL_DIR="{tmp}"
AUTO_MIGRATE=1
DATABASE_URL_ARG="postgresql://u:p@cloud.example.com:5432/vm2api?sslmode=require"
ensure_env
"""
            res = run_defs(body)
            self.assertEqual(res.returncode, 0, res.stderr)
            env_text = (Path(tmp) / ".env").read_text(encoding="utf-8")
            self.assertIn("VM2API_DB_DRIVER=sqlite", env_text)
            self.assertNotIn("DATABASE_URL=postgresql://", env_text)

    def test_local_database_url_and_redis_url_still_start_local_containers(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / ".env.example").write_text("PORT=8787\n", encoding="utf-8")
            (Path(tmp) / ".env").write_text(
                "VM2API_DB_DRIVER=postgres\n"
                "DATABASE_URL=postgresql://vm2api:secret@127.0.0.1:5432/vm2api?sslmode=disable\n"
                "REDIS_URL=redis://:secret@localhost:6379/0\n"
                "VM2API_REDIS_DISABLED=0\n",
                encoding="utf-8",
            )
            trace = Path(tmp) / "compose.log"
            body = f"""
INSTALL_DIR="{tmp}"
HOST_ARCH=amd64
prepare_crag_host() {{ :; }}
prepare_docker_crag_apparmor() {{ :; }}
resolve_local_db_ports() {{ :; }}
wait_health() {{ :; }}
verify_db_runtime() {{ :; }}
refresh_slot_services() {{ :; }}
node_preflight() {{ :; }}
compose() {{ echo "$*" >> "{trace}"; return 0; }}
start_stack
"""
            res = run_defs(body)
            self.assertEqual(res.returncode, 0, res.stderr)
            calls = trace.read_text(encoding="utf-8").splitlines()
            self.assertEqual(calls, ["pull", "up -d"])

    def test_local_data_wires_docker_compose_local_yml(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / ".env.example").write_text("PORT=8787\n", encoding="utf-8")
            (Path(tmp) / "docker-compose.local.yml").write_text("services: {}\n", encoding="utf-8")
            body = f"""
INSTALL_DIR="{tmp}"
LOCAL_DATA=1
PG_DATA_DIR_ARG="/mnt/data/pg"
REDIS_DATA_DIR_ARG="/mnt/data/redis"
ensure_env
"""
            res = run_defs(body)
            self.assertEqual(res.returncode, 0, res.stderr)
            env_text = (Path(tmp) / ".env").read_text(encoding="utf-8")
            self.assertIn("COMPOSE_FILE=docker-compose.yml:docker-compose.local.yml", env_text)
            self.assertIn("VM2API_PG_DATA_DIR=/mnt/data/pg", env_text)
            self.assertIn("VM2API_REDIS_DATA_DIR=/mnt/data/redis", env_text)
            self.assertIn("VM2API_REDIS_STATE_DATA_DIR=/mnt/data/redis-state", env_text)

    def test_ensure_env_sets_default_dual_redis_state_port(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / ".env.example").write_text("PORT=8787\n", encoding="utf-8")
            res = run_defs(f'INSTALL_DIR="{tmp}"\nensure_env\n')
            self.assertEqual(res.returncode, 0, res.stderr)
            env_text = (Path(tmp) / ".env").read_text(encoding="utf-8")
            self.assertIn("VM2API_REDIS_PORT=6379\n", env_text)
            self.assertIn("VM2API_REDIS_STATE_PORT=6380\n", env_text)

    def test_external_database_url_with_local_redis_starts_dual_redis_containers(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / ".env.example").write_text("PORT=8787\n", encoding="utf-8")
            trace = Path(tmp) / "compose.log"
            body = f"""
INSTALL_DIR="{tmp}"
HOST_ARCH=amd64
DATABASE_URL_ARG="postgresql://u:p@cloud.example.com:5432/vm2api?sslmode=require"
prepare_crag_host() {{ :; }}
prepare_docker_crag_apparmor() {{ :; }}
resolve_local_db_ports() {{ :; }}
wait_local_service_ready() {{ echo "wait:$1" >> "{trace}"; return 0; }}
wait_health() {{ :; }}
verify_db_runtime() {{ :; }}
refresh_slot_services() {{ :; }}
node_preflight() {{ :; }}
compose() {{ echo "$*" >> "{trace}"; return 0; }}
ensure_env
start_stack
"""
            res = run_defs(body)
            self.assertEqual(res.returncode, 0, res.stderr)
            calls = trace.read_text(encoding="utf-8").splitlines()
            self.assertEqual(
                calls,
                [
                    "pull redis redis-state vm2api",
                    "up -d redis",
                    "wait:redis",
                    "up -d redis-state",
                    "wait:redis-state",
                    "up -d --no-deps vm2api",
                ],
            )

    def test_compose_files_enable_dual_redis_by_default(self):
        compose_text = (REPO_ROOT / "docker-compose.yml").read_text(encoding="utf-8")
        arm64_text = (REPO_ROOT / "docker-compose.arm64.yml").read_text(encoding="utf-8")
        local_text = (REPO_ROOT / "docker-compose.local.yml").read_text(encoding="utf-8")
        self.assertIn("${REDIS_CACHE_APPENDONLY:-no}", compose_text)
        self.assertIn("REDIS_STATE_HOST: ${REDIS_STATE_HOST:-127.0.0.1}", compose_text)
        self.assertIn("VM2API_REDIS_STATE_DISABLED:", compose_text)
        redis_state_section = compose_text.split("  redis-state:", 1)[1].split("  vm2api:", 1)[0]
        self.assertNotIn("profiles:", redis_state_section)
        vm2api_depends = compose_text.split("    depends_on:", 1)[1].split("    environment:", 1)[0]
        self.assertIn("redis-state:", vm2api_depends)
        self.assertIn("  redis-state:\n    platform: linux/arm64", arm64_text)
        self.assertIn("VM2API_REDIS_STATE_DATA_DIR", local_text)


ENTRYPOINT_TEXT = (REPO_ROOT / "scripts" / "docker-entrypoint.sh").read_text(encoding="utf-8")


class CustomSqlitePathGuardTests(unittest.TestCase):
    """Installs whose SQLite file is not data/kin.db must not be pointed at an empty PostgreSQL."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "app"
        (self.root / "data").mkdir(parents=True)

    def install(self, env_text: str, body: str) -> subprocess.CompletedProcess:
        (self.root / ".env").write_text(env_text, encoding="utf-8")
        return run_defs(f'INSTALL_DIR="{self.root}"\nHOST_ARCH=amd64\nis_interactive() {{ return 1; }}\n{body}\n')

    def test_upgrade_refuses_a_custom_kin_db_path_before_changing_anything(self):
        (self.root / "data" / "custom.db").write_text("sqlite", encoding="utf-8")
        for path in ("/opt/vm2api/data/custom.db", "./data/custom.db", str(self.root / "data" / "custom.db")):
            for driver in ("", "VM2API_DB_DRIVER=sqlite\n"):
                with self.subTest(path=path, driver=driver):
                    env_text = f"KIN_DB_PATH={path}\n{driver}"
                    res = self.install(env_text, "resolve_sqlite_upgrade_choice v2.0.254 image\necho REACHED")
                    out = res.stdout + res.stderr
                    self.assertNotEqual(res.returncode, 0, out)
                    self.assertNotIn("REACHED", out)
                    self.assertIn("data/custom.db", out)
                    self.assertIn("KIN_DB_PATH", out)
                    self.assertEqual((self.root / ".env").read_text(encoding="utf-8"), env_text)

    def test_env_keeps_sqlite_for_a_custom_kin_db_path(self):
        (self.root / "data" / "custom.db").write_text("sqlite", encoding="utf-8")
        for migrate in ("", "AUTO_MIGRATE=1\n"):
            with self.subTest(migrate=migrate):
                res = self.install("KIN_DB_PATH=/opt/vm2api/data/custom.db\n", f"{migrate}ensure_env image")
                self.assertEqual(res.returncode, 0, res.stderr)
                env_text = (self.root / ".env").read_text(encoding="utf-8")
                self.assertIn("VM2API_DB_DRIVER=sqlite", env_text)
                self.assertNotIn("DATABASE_URL=", env_text)

    def test_arm64_maps_the_container_path_to_its_data_directory(self):
        data = self.root / ".local" / "arm64" / "data"
        data.mkdir(parents=True)
        (data / "custom.db").write_text("sqlite", encoding="utf-8")
        res = self.install(
            "KIN_DB_PATH=/opt/vm2api/data/custom.db\nCOMPOSE_FILE=docker-compose.yml:docker-compose.arm64.yml\n",
            "has_unmigrated_sqlite image && echo FOUND",
        )
        self.assertIn("FOUND", res.stdout, res.stderr)

    def test_migrated_and_stale_settings_still_upgrade(self):
        (self.root / "data" / "custom.db").write_text("sqlite", encoding="utf-8")
        for env_text in (
            # What replace-db-to-pg.sh leaves behind: it keeps the SQLite file and KIN_DB_PATH.
            "KIN_DB_PATH=/opt/vm2api/data/custom.db\nVM2API_DB_DRIVER=postgres\nDATABASE_URL=postgresql://u:p@127.0.0.1:5432/v\n",
            "KIN_DB_PATH=/opt/vm2api/data/custom.db\nVM2API_DB_DRIVER=postgres\n",
            "KIN_DB_PATH=/opt/vm2api/data/absent.db\n",
        ):
            with self.subTest(env_text=env_text):
                res = self.install(env_text, "resolve_sqlite_upgrade_choice v2.0.254 image\necho REACHED")
                self.assertIn("REACHED", res.stdout, res.stderr)

    def test_explicit_sqlite_with_a_kin_db_path_the_host_cannot_see_is_refused(self):
        env_text = "KIN_DB_PATH=/var/lib/elsewhere/kin.db\nVM2API_DB_DRIVER=sqlite\n"
        res = self.install(env_text, "resolve_sqlite_upgrade_choice v2.0.254 image\necho REACHED")
        self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertNotIn("REACHED", res.stdout)

    def test_migrate_pg_migrates_before_boot_for_a_custom_kin_db_path(self):
        (self.root / "data" / "custom.db").write_text("sqlite", encoding="utf-8")
        (self.root / "docker-compose.yml").write_text("services:\n  vm2api: {}\n", encoding="utf-8")
        res = self.install(
            "KIN_DB_PATH=/opt/vm2api/data/custom.db\n",
            """AUTO_MIGRATE=1
SYNC_WRAP=0
TARGET_VERSION=v2.0.251
need_root() { :; }
require_cmds() { :; }
resolve_host_arch() { HOST_ARCH=amd64; }
fetch_release_files() { :; }
prepare_arch_env() { :; }
prepare_arm64_host() { :; }
compose() { :; }
start_stack() { echo FORBIDDEN_START_STACK; return 99; }
image_upgrade_begin() { :; }
cmd_db_migrate() { echo "MIGRATE driver=$(env_get VM2API_DB_DRIVER)"; }
require_unused_pg_target() { :; }
prepare_gemini_host() { :; }
run_upgrade_vm_maintain() { :; }
cmd_upgrade""",
        )
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        self.assertIn("MIGRATE driver=sqlite", res.stdout)
        self.assertNotIn("FORBIDDEN_START_STACK", res.stdout)

    def boot(self, **env: str) -> subprocess.CompletedProcess:
        """Run the entrypoint's SQLite guard the way a container from the current compose file sees it."""
        helper_start = ENTRYPOINT_TEXT.index("env_get_file() {")
        helper = ENTRYPOINT_TEXT[helper_start : ENTRYPOINT_TEXT.index("env_upsert_if_empty() {")]
        start = ENTRYPOINT_TEXT.index('ENV_DB_DRIVER="$(env_get_file')
        guard = ENTRYPOINT_TEXT[start : ENTRYPOINT_TEXT.index("# Wait briefly for PostgreSQL", start)]
        script = f'set -eu\nROOT="{self.root}"\nENVF="$ROOT/.env"\n{helper}{guard}echo reached\n'
        base = {"PATH": os.environ["PATH"], "VM2API_DB_DRIVER": "postgres", "DATABASE_URL": ""}
        base["KIN_DATA_DIR"] = str(self.root / "data")
        return subprocess.run(["sh", "-c", script], env={**base, **env}, capture_output=True, text=True, timeout=10)

    def test_entrypoint_refuses_sqlite_outside_the_default_path(self):
        custom_dir = self.root / "store" / "db"
        custom_dir.mkdir(parents=True)
        (custom_dir / "kin.db").write_text("sqlite", encoding="utf-8")
        (self.root / "data" / "custom.db").write_text("sqlite", encoding="utf-8")
        for env in (
            {"KIN_DB_PATH": str(self.root / "data" / "custom.db")},
            {"KIN_DB_PATH": "./data/custom.db"},
            # Only a docker-compose.override.yml can move KIN_DATA_DIR; .env cannot.
            {"KIN_DATA_DIR": str(custom_dir)},
        ):
            with self.subTest(env=env):
                res = self.boot(**env)
                self.assertEqual(res.returncode, 78, res.stdout + res.stderr)
                self.assertNotIn("reached", res.stdout)
                # An install an older release already moved to PostgreSQL needs to know the way out.
                self.assertEqual("remove KIN_DB_PATH" in res.stderr, "KIN_DB_PATH" in env)

    def test_entrypoint_boots_migrated_and_stale_settings(self):
        (self.root / "data" / "custom.db").write_text("sqlite", encoding="utf-8")
        for env in (
            {"KIN_DB_PATH": str(self.root / "data" / "custom.db"), "DATABASE_URL": "postgresql://u:p@127.0.0.1/v"},
            {"KIN_DB_PATH": str(self.root / "data" / "absent.db")},
        ):
            with self.subTest(env=env):
                res = self.boot(**env)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn("reached", res.stdout)


class SourceUpgradeStateTests(unittest.TestCase):
    """Exercise release switching against real Git repositories, without Docker."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="vm2api source upgrade ")
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name)
        self.remote = self.base / "upstream"
        self.root = self.base / "installed"
        self.remote.mkdir()
        self.git(self.remote, "init", "-q", "-b", "production")
        self.git(self.remote, "config", "user.email", "fixture@invalid")
        self.git(self.remote, "config", "user.name", "Fixture")
        files = {
            ".gitignore": ".env\noperator.conf\n",
            ".dockerignore": "*.md\n",
            "Dockerfile": "FROM scratch\n",
            "VERSION": "1.2.6\n",
            "CHANGELOG.md": "release history\n",
            "docker-compose.build.yml": "old compose\n",
            "config/routing.json": "old routing\n",
            "config/claude-code-spec.json": "old Claude protocol\n",
            "config/agy-acp-spec.json": "old Gemini protocol\n",
        }
        for name, content in files.items():
            file = self.remote / name
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(content)
        self.git(self.remote, "add", ".")
        self.git(self.remote, "commit", "-qm", "old release")
        self.old = self.git(self.remote, "rev-parse", "HEAD").strip()
        self.git(self.remote, "checkout", "--detach")
        for name, content in {
            "VERSION": "1.2.7\n",
            "docker-compose.build.yml": "new compose\n",
            "config/claude-code-spec.json": "new Claude protocol\n",
            "config/agy-acp-spec.json": "new Gemini protocol\n",
        }.items():
            (self.remote / name).write_text(content)
        self.git(self.remote, "commit", "-qam", "new release")
        self.target = self.git(self.remote, "rev-parse", "HEAD").strip()
        self.git(self.remote, "tag", "v1.2.7")
        self.git(self.remote, "checkout", "production")
        self.git(self.base, "clone", "-q", str(self.remote), str(self.root))
        self.git(self.root, "config", f"url.{self.remote}.insteadOf", "https://github.com/dofastted/vm2api.git")
        (self.root / ".env").write_text("KEEP=operator\n")
        self.trace = self.base / "compose.log"
        self.scratch = self.base / "snapshots"
        self.scratch.mkdir()

    @staticmethod
    def git(root, *args):
        return subprocess.run(
            ["git", "-C", str(root), *args], check=True, text=True,
            capture_output=True, timeout=15,
        ).stdout

    def upgrade(self, body="checkout_tag v1.2.7\nstart_stack\n", **env):
        return run_defs(
            """
INSTALL_DIR="$TEST_INSTALL_DIR"
HOST_ARCH=amd64
ensure_git_safe() { :; }
prepare_crag_host() { :; }
prepare_docker_crag_apparmor() { :; }
resolve_local_db_ports() { :; }
wait_local_service_ready() { :; }
wait_health() { :; }
verify_db_runtime() { :; }
refresh_slot_services() { :; }
node_preflight() { :; }
need_local_pg() { return "${TEST_LOCAL_PG:-1}"; }
need_local_redis() { return "${TEST_LOCAL_REDIS:-1}"; }
compose() {
  printf '%s\\n' "$*" >> "$TEST_COMPOSE_LOG"
  if [ "$1" = build ]; then
    [ -f Dockerfile.dockerignore ] || return 3
    if [ "${TEST_STAGE_DURING_BUILD:-0}" = 1 ]; then
      printf 'old compose\\n' > docker-compose.build.yml
      git add docker-compose.build.yml
      return 1
    fi
    return "${TEST_FAIL_BUILD:-0}"
  fi
  return "${TEST_FAIL_UP:-0}"
}
""" + body,
            {
                "TEST_INSTALL_DIR": str(self.root), "TEST_COMPOSE_LOG": str(self.trace),
                "TMPDIR": str(self.scratch), "VM2API_GITHUB_REPO": "dofastted/vm2api",
                **env,
            },
        )

    def calls(self):
        return self.trace.read_text().splitlines() if self.trace.exists() else []

    def test_release_fetch_preserves_local_tags_and_nonconflicting_staged_edits(self):
        self.git(self.root, "tag", "-f", "v1.2.7", self.old)
        (self.root / "config/routing.json").write_text("operator routing\n")
        self.git(self.root, "add", "config/routing.json")
        res = self.upgrade()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(self.git(self.root, "rev-parse", "HEAD").strip(), self.target)
        self.assertEqual(self.git(self.root, "rev-parse", "v1.2.7").strip(), self.old)
        self.assertEqual(self.git(self.root, "diff", "--cached", "--name-only").strip(), "config/routing.json")
        self.assertEqual((self.root / "config/agy-acp-spec.json").read_text(), "new Gemini protocol\n")
        self.assertEqual((self.root / ".dockerignore").read_text(), "*.md\n")
        self.assertFalse((self.root / "Dockerfile.dockerignore").exists())
        self.assertEqual(self.calls(), ["build vm2api", "up -d --no-build --no-deps vm2api"])

    def test_staged_edit_identical_to_target_is_not_consumed(self):
        (self.root / "docker-compose.build.yml").write_text("new compose\n")
        self.git(self.root, "add", "docker-compose.build.yml")
        res = self.upgrade()
        self.assertNotEqual(res.returncode, 0)
        self.assertEqual(self.git(self.root, "rev-parse", "HEAD").strip(), self.old)
        self.assertEqual(self.git(self.root, "show", ":docker-compose.build.yml"), "new compose\n")
        self.assertEqual(self.git(self.root, "diff", "--cached", "--name-only").strip(), "docker-compose.build.yml")
        self.assertEqual(self.calls(), [])

    def test_failed_build_restores_branch_environment_and_staging(self):
        (self.root / "config/routing.json").write_text("operator routing\n")
        self.git(self.root, "add", "config/routing.json")
        (self.root / ".env").rename(self.root / "operator.env")
        (self.root / ".env").symlink_to("operator.env")
        res = self.upgrade("checkout_tag v1.2.7\nenv_set KEEP prepared\nstart_stack\n", TEST_FAIL_BUILD="1")
        self.assertNotEqual(res.returncode, 0)
        self.assertEqual(self.git(self.root, "branch", "--show-current").strip(), "production")
        self.assertEqual((self.root / "VERSION").read_text(), "1.2.6\n")
        self.assertTrue((self.root / ".env").is_symlink())
        self.assertEqual((self.root / ".env").read_text(), "KEEP=operator\n")
        self.assertEqual(self.git(self.root, "diff", "--cached", "--name-only").strip(), "config/routing.json")
        self.assertEqual(self.calls(), ["build vm2api"])
        self.assertFalse((self.root / "Dockerfile.dockerignore").exists())
        self.assertEqual(list(self.scratch.iterdir()), [])

    def test_old_node_settings_restore_the_source_before_any_container_changes(self):
        res = self.upgrade(
            "checkout_tag v1.2.7\nenv_set KEEP prepared\nnode_preflight() { return 1; }\nstart_stack\n"
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertEqual(self.git(self.root, "branch", "--show-current").strip(), "production")
        self.assertEqual((self.root / "VERSION").read_text(), "1.2.6\n")
        self.assertEqual((self.root / ".env").read_text(), "KEEP=operator\n")
        self.assertEqual(self.calls(), ["build vm2api"])

    def release_changing_routing(self):
        """Publish v1.2.8, a release that also changes the panel-written routing.json."""
        self.git(self.remote, "checkout", "-q", "--detach", self.target)
        (self.remote / "config/routing.json").write_text("new routing\n")
        self.git(self.remote, "commit", "-qam", "release that changes routing")
        self.git(self.remote, "tag", "v1.2.8")
        self.git(self.remote, "checkout", "-q", "production")

    def test_operator_routing_edit_survives_a_release_that_changes_it(self):
        self.release_changing_routing()
        (self.root / "config/routing.json").write_text("operator routing\n")
        res = self.upgrade("checkout_tag v1.2.8\nstart_stack\n")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual((self.root / "config/routing.json").read_text(), "operator routing\n")
        self.assertEqual((self.root / "config/agy-acp-spec.json").read_text(), "new Gemini protocol\n")
        self.assertEqual((self.root / "VERSION").read_text(), "1.2.7\n")
        self.assertIn("config/routing.json", res.stderr + res.stdout)

    def test_unedited_routing_follows_a_release_that_changes_it(self):
        self.release_changing_routing()
        res = self.upgrade("checkout_tag v1.2.8\nstart_stack\n")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual((self.root / "config/routing.json").read_text(), "new routing\n")

    def test_failed_build_restores_an_operator_routing_edit_the_release_changed(self):
        self.release_changing_routing()
        (self.root / "config/routing.json").write_text("operator routing\n")
        res = self.upgrade("checkout_tag v1.2.8\nstart_stack\n", TEST_FAIL_BUILD="1")
        self.assertNotEqual(res.returncode, 0)
        self.assertEqual(self.git(self.root, "branch", "--show-current").strip(), "production")
        self.assertEqual((self.root / "VERSION").read_text(), "1.2.6\n")
        self.assertEqual((self.root / "config/routing.json").read_text(), "operator routing\n")
        self.assertEqual(list(self.scratch.iterdir()), [])

    def test_failed_recreation_keeps_target_source(self):
        res = self.upgrade(TEST_FAIL_UP="1")
        self.assertNotEqual(res.returncode, 0)
        self.assertEqual(self.git(self.root, "rev-parse", "HEAD").strip(), self.target)
        self.assertEqual(self.calls(), ["build vm2api", "up -d --no-build --no-deps vm2api"])
        self.assertEqual(list(self.scratch.iterdir()), [])

    def test_full_local_stack_keeps_full_project_scope(self):
        res = self.upgrade(TEST_LOCAL_PG="0", TEST_LOCAL_REDIS="0")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(self.calls(), ["build", "up -d --no-build"])

    def test_newly_staged_edit_prevents_destructive_rollback(self):
        res = self.upgrade(TEST_STAGE_DURING_BUILD="1")
        self.assertNotEqual(res.returncode, 0)
        self.assertEqual(self.git(self.root, "rev-parse", "HEAD").strip(), self.target)
        self.assertEqual(self.git(self.root, "show", ":docker-compose.build.yml"), "old compose\n")
        self.assertEqual(self.git(self.root, "diff", "--cached", "--name-only").strip(), "docker-compose.build.yml")
        self.assertEqual(self.calls(), ["build vm2api"])
        self.assertTrue(list(self.scratch.iterdir()))

    def test_gitfile_checkout_is_treated_as_source(self):
        (self.root / ".git").rename(self.root / ".git-real")
        (self.root / ".git").write_text("gitdir: .git-real\n")
        res = self.upgrade()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(self.calls(), ["build vm2api", "up -d --no-build --no-deps vm2api"])

    def test_locally_edited_protocol_specs_are_rejected(self):
        spec = self.root / "config/agy-acp-spec.json"
        spec.write_text("operator protocol\n")
        res = self.upgrade()
        self.assertNotEqual(res.returncode, 0)
        self.assertEqual(spec.read_text(), "operator protocol\n")
        self.assertEqual(self.git(self.root, "branch", "--show-current").strip(), "production")
        self.assertEqual(self.calls(), [])

    def test_ignored_file_collision_is_not_overwritten(self):
        self.git(self.remote, "checkout", "--detach", self.target)
        (self.remote / "operator.conf").write_text("release file\n")
        self.git(self.remote, "add", "-f", "operator.conf")
        self.git(self.remote, "commit", "-qm", "introduce file")
        self.git(self.remote, "tag", "-f", "v1.2.7")
        (self.root / "operator.conf").write_text("operator secret\n")
        res = self.upgrade()
        self.assertNotEqual(res.returncode, 0)
        self.assertEqual((self.root / "operator.conf").read_text(), "operator secret\n")
        self.assertEqual(self.git(self.root, "branch", "--show-current").strip(), "production")
        self.assertEqual(self.calls(), [])

    def test_release_cannot_replace_the_active_env_symlink_target(self):
        (self.root / ".env").unlink()
        (self.root / ".env").symlink_to("config/agy-acp-spec.json")
        res = self.upgrade()
        self.assertNotEqual(res.returncode, 0)
        self.assertEqual((self.root / ".env").read_text(), "old Gemini protocol\n")
        self.assertEqual(self.git(self.root, "branch", "--show-current").strip(), "production")
        self.assertEqual(self.calls(), [])


class ImageUpgradeAbortTests(unittest.TestCase):
    """An image upgrade that stops before changing any container leaves the deployment as it was."""

    OLD = {
        "VERSION": "1.2.6\n",
        "docker-compose.yml": "services:\n  vm2api: {} # old\n",
        "deploy/install.sh": "old installer\n",
        ".env": "VM2API_IMAGE_TAG=v1.2.6\nKEEP=operator\nVM2API_DB_DRIVER=postgres\n",
    }

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="vm2api image upgrade ")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name) / "installed"
        for name, content in self.OLD.items():
            (self.root / name).parent.mkdir(parents=True, exist_ok=True)
            (self.root / name).write_text(content)

    def run_cli(self, body="cmd_upgrade", **env):
        return run_defs(
            """
INSTALL_DIR="$TEST_INSTALL_DIR"
TARGET_VERSION=v1.2.7
need_root() { :; }
require_cmds() { :; }
resolve_host_arch() { HOST_ARCH=amd64; }
print_banner() { :; }
print_login_banner() { :; }
latest_release_tag() { echo v1.2.7; }
release_notes() { :; }
print_changelog_slice() { :; }
prepare_arm64_host() { :; }
prepare_crag_host() { :; }
prepare_docker_crag_apparmor() { :; }
prepare_gemini_host() { :; }
resolve_local_db_ports() { :; }
need_local_pg() { return 1; }
need_local_redis() { return 1; }
need_local_redis_state() { return 1; }
wait_health() { :; }
verify_db_runtime() { :; }
refresh_slot_services() { :; }
run_upgrade_vm_maintain() { :; }
SYNC_WRAP=0
fetch_file() {
  case "$2" in
    VERSION) printf '1.2.7\\n' > "$3" ;;
    docker-compose.yml) printf 'services:\\n  vm2api: {} # new\\n' > "$3" ;;
    *) printf 'new %s\\n' "$2" > "$3" ;;
  esac
}
node_preflight() { return "${TEST_PREFLIGHT:-0}"; }
compose() {
  case "$1" in
    pull) return "${TEST_FAIL_PULL:-0}" ;;
    up) return "${TEST_FAIL_UP:-0}" ;;
  esac
}
""" + body,
            {"TEST_INSTALL_DIR": str(self.root), **env},
        )

    def assert_untouched(self, res):
        self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
        for name, content in self.OLD.items():
            self.assertEqual((self.root / name).read_text(), content, name)
        self.assertFalse((self.root / "CHANGELOG.md").exists())
        self.assertFalse((self.root / "docker-compose.yml.bak").exists())

    def test_old_node_settings_leave_the_old_release_reported_and_upgradable(self):
        self.assert_untouched(self.run_cli(TEST_PREFLIGHT="1"))
        check = self.run_cli("cmd_check")
        self.assertIn("当前: 1.2.6", check.stdout)
        self.assertNotIn("已是最新", check.stdout + check.stderr)

        res = self.run_cli()
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual((self.root / "VERSION").read_text(), "1.2.7\n")
        self.assertIn("VM2API_IMAGE_TAG=v1.2.7", (self.root / ".env").read_text())

    def test_failed_image_pull_restores_the_deployment_files(self):
        self.assert_untouched(self.run_cli(TEST_FAIL_PULL="1"))

    def test_failed_host_preparation_restores_the_deployment_files(self):
        self.assert_untouched(self.run_cli("prepare_crag_host() { return 1; }\ncmd_upgrade"))

    def test_failed_recreation_keeps_the_target_release(self):
        res = self.run_cli(TEST_FAIL_UP="1")
        self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual((self.root / "VERSION").read_text(), "1.2.7\n")
        self.assertIn("VM2API_IMAGE_TAG=v1.2.7", (self.root / ".env").read_text())

    def test_failed_migration_restores_the_release_and_leaves_env_to_the_migrator(self):
        res = self.run_cli(
            "has_unmigrated_sqlite() { return 0; }\nAUTO_MIGRATE=1\nTARGET_VERSION=v2.0.251\n"
            "require_unused_pg_target() { :; }\n"
            'cmd_db_migrate() { env_set MIGRATOR_WROTE 1; return 1; }\ncmd_upgrade'
        )
        self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
        for name in ("VERSION", "docker-compose.yml", "deploy/install.sh"):
            self.assertEqual((self.root / name).read_text(), self.OLD[name], name)
        self.assertIn("MIGRATOR_WROTE=1", (self.root / ".env").read_text())


class RemigrateTargetGuardTests(unittest.TestCase):
    """Step 1 does not empty PostgreSQL, so it must not start over a used database."""

    OLD = ImageUpgradeAbortTests.OLD
    setUp = ImageUpgradeAbortTests.setUp
    assert_untouched = ImageUpgradeAbortTests.assert_untouched
    SECTION = "回滚到 SQLite 之后，想再次迁移"
    FAKES = r"""
has_unmigrated_sqlite() { return 0; }
AUTO_MIGRATE=1
TARGET_VERSION="${TEST_TARGET:-v2.0.251}"
cmd_db_migrate() { echo MIGRATE; }
start_stack() { echo START_STACK; }
answer() {
  case "$1" in
    *to_regclass*) [ "$TEST_DB" = garbled ] && { echo t; echo 'Time: 1.0 ms'; return 0; }; [ "$TEST_DB" = error ] && { echo 'psql: boom' >&2; return 2; }; [ "$TEST_DB" = blank ] && echo f || echo t ;;
    *"from settings"*) [ "$TEST_DB" = used ] && echo t || echo f ;;
  esac
}
docker() {
  echo "$*" >>"$TEST_INSTALL_DIR/docker.log"
  case "$1" in
    ps) [ "$TEST_PG" = none ] || echo "${TEST_PG_NAME:-vm2api-postgres}" ;;
    inspect) [ "$TEST_PG" = running ] && echo true || echo false ;;
    exec) case "$*" in *psql*) answer "$*" ;; esac ;;
  esac
}
psql() { echo "host-psql $*" >>"$TEST_INSTALL_DIR/docker.log"; answer "$*"; }
"""

    def upgrade(self, db="used", pg="running", extra="", **env):
        res = ImageUpgradeAbortTests.run_cli(
            self, self.FAKES + extra + "\ncmd_upgrade", TEST_DB=db, TEST_PG=pg, **env
        )
        log = self.root / "docker.log"
        return res, log.read_text().splitlines() if log.exists() else []

    def assert_blocked(self, res):
        self.assert_untouched(res)
        self.assertNotIn("MIGRATE", res.stdout)
        self.assertNotIn("START_STACK", res.stdout)

    def assert_migrates(self, res):
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("MIGRATE", res.stdout)

    def test_used_database_aborts_before_anything_changes(self):
        res, calls = self.upgrade()
        self.assert_blocked(res)
        self.assertIn(self.SECTION, res.stdout + res.stderr)
        self.assertFalse([c for c in calls if c.split()[0] in ("start", "stop")], calls)

    def test_blank_database_and_bare_schema_migrate(self):
        for db in ("blank", "schema"):
            with self.subTest(db=db):
                self.assert_migrates(self.upgrade(db=db)[0])

    def test_missing_container_migrates(self):
        res, calls = self.upgrade(pg="none")
        self.assert_migrates(res)
        self.assertFalse([c for c in calls if c.startswith(("exec", "start"))], calls)

    def test_stopped_container_is_stopped_again(self):
        for db, check in (("used", self.assert_blocked), ("blank", self.assert_migrates)):
            with self.subTest(db=db):
                (self.root / "docker.log").unlink(missing_ok=True)
                res, calls = self.upgrade(db=db, pg="stopped")
                check(res)
                self.assertIn("start vm2api-postgres", calls)
                self.assertIn("stop vm2api-postgres", calls)

    def test_failed_query_aborts_and_is_not_read_as_empty(self):
        for pg in ("running", "stopped"):
            with self.subTest(pg=pg):
                res, calls = self.upgrade(db="error", pg=pg)
                self.assert_blocked(res)
                self.assertIn("psql: boom", res.stderr)
                self.assertIn("查不出", res.stderr)
                self.assertEqual("stop vm2api-postgres" in calls, pg == "stopped")

    def test_unexpected_output_is_not_read_as_empty(self):
        res, _ = self.upgrade(db="garbled")
        self.assert_blocked(res)
        self.assertIn("查不出", res.stderr)

    def test_unlistable_containers_abort(self):
        res, _ = self.upgrade(extra='docker() { echo "daemon down" >&2; return 1; }')
        self.assert_blocked(res)

    def test_container_and_database_names_come_from_env(self):
        with (self.root / ".env").open("a") as f:
            f.write("VM2API_PG_CONTAINER_NAME=pg-x\nPOSTGRES_USER=u-x\nPOSTGRES_DB=db-x\n")
        self.OLD = {**self.OLD, ".env": (self.root / ".env").read_text()}
        res, calls = self.upgrade(TEST_PG_NAME="pg-x")
        self.assert_blocked(res)
        self.assertTrue([c for c in calls if c.startswith("exec pg-x psql -X -U u-x -d db-x ")], calls)

    def test_external_database_is_checked_when_possible(self):
        url = 'DATABASE_URL_ARG="postgresql://u:fixture@db.invalid/vm2api"'
        res, calls = self.upgrade(extra=url)
        self.assert_blocked(res)
        self.assertFalse([c for c in calls if not c.startswith("host-psql")], calls)
        for db in ("error", "garbled"):
            with self.subTest(db=db):
                res, _ = self.upgrade(db=db, extra=url)
                self.assert_migrates(res)
                self.assertIn("外部 PostgreSQL", res.stdout)

    def test_upgrade_then_migrate_path_is_guarded_too(self):
        res, _ = self.upgrade(TEST_TARGET="v1.5.160")
        self.assert_blocked(res)
        res, _ = self.upgrade(db="blank", TEST_TARGET="v1.5.160")
        self.assert_migrates(res)
        self.assertIn("START_STACK", res.stdout)


class MigrateScriptVersionTests(unittest.TestCase):
    """Releases up to v2.0.253 migrate with their own script; the current one cannot."""

    def run_ensure(self, target: str, installed: str | None) -> tuple[subprocess.CompletedProcess, str, str]:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "app"
            (root / "deploy").mkdir(parents=True)
            # A newer installer run from a local file, with the script of its own release beside it.
            local = Path(tmp) / "local" / "deploy"
            local.mkdir(parents=True)
            (local / "replace-db-to-pg.sh").write_text("# beside the installer\n", encoding="utf-8")
            script = root / "deploy" / "replace-db-to-pg.sh"
            if installed is not None:
                script.write_text(installed, encoding="utf-8")
            log = Path(tmp) / "fetch.log"
            (local / "harness.sh").write_text(
                DEFINITIONS
                + f"""
INSTALL_DIR="{root}"
TARGET_VERSION="{target}"
fetch_file() {{ echo "$1 $2" >> "{log}"; echo "# fetched $1" > "$3"; }}
ensure_migrate_script
""",
                encoding="utf-8",
            )
            res = subprocess.run(
                ["bash", str(local / "harness.sh")], capture_output=True, text=True, timeout=15
            )
            if res.returncode == 0:
                # The caller runs whatever this prints.
                self.assertEqual(res.stdout, f"{script}\n")
            return (
                res,
                script.read_text(encoding="utf-8") if script.exists() else "",
                log.read_text(encoding="utf-8") if log.exists() else "",
            )

    def test_old_target_keeps_the_target_releases_script(self):
        own = "verify_pg_migrator_ready() { :; }\n"
        for target in ("v2.0.251", "v2.0.253"):
            with self.subTest(target=target):
                res, script, fetched = self.run_ensure(target, own)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(script, own)
                self.assertEqual(fetched, "")

    def test_old_target_downloads_its_script_over_one_that_cannot_migrate(self):
        for installed in (None, "# current release, cannot migrate\n"):
            with self.subTest(installed=installed):
                res, script, fetched = self.run_ensure("v2.0.251", installed)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(fetched, "v2.0.251 deploy/replace-db-to-pg.sh\n")
                self.assertEqual(script, "# fetched v2.0.251\n")

    def test_piped_installer_reuses_an_installed_script_that_can_roll_back(self):
        # curl | bash has no file of its own, so db-rollback must not need the network.
        for installed in ("select_rollback_backup() { :; }\n", "verify_pg_migrator_ready() { :; }\n"):
            with self.subTest(installed=installed), tempfile.TemporaryDirectory() as tmp:
                script = Path(tmp) / "deploy" / "replace-db-to-pg.sh"
                script.parent.mkdir()
                script.write_text(installed, encoding="utf-8")
                res = run_defs(f'INSTALL_DIR="{tmp}"\nfetch_file() {{ echo FETCHED >&2; return 1; }}\nensure_migrate_script\n')
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(res.stdout, f"{script}\n")

    # v2.0.146 onwards: records the source database identity that the current rollback verifies.
    OLD_ROLLBACK_SCRIPT = "verify_pg_migrator_ready() { :; }\nselect_rollback_backup() { :; }\n# sqlite-source-id\n"
    NEW_ROLLBACK_SCRIPT = "#!/usr/bin/env bash\nselect_rollback_backup() { :; }  # main\nif false; then\n  do_rollback\nfi\n"

    def run_piped(self, command: str, fetch: str, source: bool = False, installed: str = OLD_ROLLBACK_SCRIPT):
        """curl | bash: the installer has no file of its own, only the one it finds on the host."""
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        script = Path(temp.name) / "deploy" / "replace-db-to-pg.sh"
        script.parent.mkdir()
        script.write_text(installed, encoding="utf-8")
        if source:
            (Path(temp.name) / ".git").mkdir()
        res = run_defs(
            f"""
INSTALL_DIR="{temp.name}"
fetch_file() {{ {fetch}; }}
{command}
""",
            {"NEW": self.NEW_ROLLBACK_SCRIPT},
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(sorted(p.name for p in script.parent.iterdir()), ["replace-db-to-pg.sh"])
        return res, script, script.read_text(encoding="utf-8")

    def test_piped_rollback_replaces_an_installed_script_with_mains(self):
        # The installer silences the download, so the call is recorded in a file.
        fetch = 'echo "$1 $2" >> "$INSTALL_DIR/fetch.log"; printf %s "$NEW" > "$3"'
        res, script, content = self.run_piped("ensure_migrate_script rollback", fetch)
        self.assertEqual(res.stdout, f"{script}\n")
        self.assertEqual((script.parents[1] / "fetch.log").read_text(), "main deploy/replace-db-to-pg.sh\n")
        self.assertEqual(content, self.NEW_ROLLBACK_SCRIPT)
        self.assertTrue(os.access(script, os.X_OK))

    def test_piped_rollback_keeps_the_installed_script_when_the_download_is_unusable(self):
        cases = {
            "offline, partial file left behind": 'printf half > "$3.new"; return 0',
            "truncated script": 'printf "select_rollback_backup() {" > "$3"',
            "not the rollback script": 'printf "<html>rate limited</html>\\n" > "$3"',
            "empty": ': > "$3"',
            "cut before the rollback dispatch": 'printf "select_rollback_backup() { :; }\\n" > "$3"',
        }
        for label, fetch in cases.items():
            with self.subTest(label):
                res, script, content = self.run_piped("ensure_migrate_script rollback", fetch)
                self.assertEqual(res.stdout, f"{script}\n")
                self.assertEqual(content, self.OLD_ROLLBACK_SCRIPT)
                self.assertIn("改用本机已有的脚本", res.stderr)

    def test_piped_migration_and_source_checkouts_do_not_refresh_the_script(self):
        fetch = 'echo "$1 $2" >> "$INSTALL_DIR/fetch.log"; printf %s "$NEW" > "$3"'
        for label, command, source in (("migration", "ensure_migrate_script", False),
                                       ("source checkout", "ensure_migrate_script rollback", True)):
            with self.subTest(label):
                res, script, content = self.run_piped(command, fetch, source)
                self.assertFalse((script.parents[1] / "fetch.log").exists())
                self.assertEqual(content, self.OLD_ROLLBACK_SCRIPT)

    def test_scripts_that_never_recorded_the_source_identity_stay(self):
        # v2.0.0-v2.0.145 roll back without it; the current script would refuse their backups.
        installed = "verify_pg_migrator_ready() { :; }\ndo_rollback() { :; }\n"
        fetch = 'echo "$1 $2" >> "$INSTALL_DIR/fetch.log"; printf %s "$NEW" > "$3"'
        res, script, content = self.run_piped("ensure_migrate_script rollback", fetch, installed=installed)
        self.assertEqual(content, installed)
        self.assertFalse((script.parents[1] / "fetch.log").exists())

    def test_the_repository_script_passes_the_download_checks(self):
        res, _, content = self.run_piped("ensure_migrate_script rollback", f'cp "{REPLACE_PG}" "$3"')
        self.assertEqual(content, REPLACE_PG.read_text(encoding="utf-8"), res.stderr)

    def test_db_status_from_a_local_installer_leaves_the_installed_script_alone(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = Path(tmp) / "app" / "deploy" / "replace-db-to-pg.sh"
            local = Path(tmp) / "local" / "deploy"
            script.parent.mkdir(parents=True)
            local.mkdir(parents=True)
            script.write_text("echo installed\n", encoding="utf-8")
            (local / "replace-db-to-pg.sh").write_text("echo beside-the-installer\n", encoding="utf-8")
            (local / "harness.sh").write_text(
                DEFINITIONS + f'\nINSTALL_DIR="{Path(tmp) / "app"}"\ncmd_db_status\n', encoding="utf-8"
            )
            res = subprocess.run(["bash", str(local / "harness.sh")], capture_output=True, text=True, timeout=15)
            self.assertEqual(res.stdout, "installed\n", res.stderr)

    def test_db_status_and_rollback_run_the_refreshed_script(self):
        refreshed = 'printf "echo ran-new \\$*\\nif false; then\\n  select_rollback_backup\\n  do_rollback\\nfi\\n" > "$3"'
        for command, flag in (("cmd_db_status", "--status"), ("cmd_db_rollback", "--rollback")):
            with self.subTest(command):
                res, _, _ = self.run_piped(f"need_root() {{ :; }}\n{command}", refreshed)
                self.assertIn("ran-new --dir", res.stdout)
                self.assertIn(flag, res.stdout)

    def test_the_current_script_is_never_taken_for_a_migrator(self):
        # ensure_migrate_script keeps an installed script for an old target only when it has this marker.
        self.assertNotIn("verify_pg_migrator_ready", REPLACE_PG.read_text(encoding="utf-8"))

    def test_current_and_unversioned_runs_take_the_script_beside_the_installer(self):
        for target in ("", "v2.0.254"):
            with self.subTest(target=target):
                res, script, _ = self.run_ensure(target, "verify_pg_migrator_ready() { :; }\n")
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(script, "# beside the installer\n")


class InstallPgWrapperRoutingTests(unittest.TestCase):
    def run_wrapper(self, setup_dir: Path, extra_args: list[str]) -> list[str]:
        with tempfile.TemporaryDirectory() as wrapper_dir:
            wdir = Path(wrapper_dir)
            shutil.copy2(INSTALL_PG, wdir / "install-pg.sh")
            out_file = wdir / "invoked.txt"
            make_exe(
                wdir / "install.sh",
                f'#!/usr/bin/env bash\nprintf "%s\\n" "$@" > "{out_file}"\n',
            )
            res = subprocess.run(
                ["bash", str(wdir / "install-pg.sh"), "--dir", str(setup_dir), *extra_args],
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            return out_file.read_text(encoding="utf-8").splitlines()

    def test_routes_fresh_existing_sqlite_systemd_and_maintenance_commands(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            # 1. Fresh host -> install --db postgres
            self.assertEqual(
                self.run_wrapper(d, ["--no-redis"]),
                ["install", "--db", "postgres", "--dir", str(d), "--no-redis"],
            )
            # 2. Existing SQLite systemd host (no docker-compose.yml) -> db-migrate
            (d / "data").mkdir()
            (d / "data" / "kin.db").write_text("sqlite", encoding="utf-8")
            self.assertEqual(
                self.run_wrapper(d, ["--yes"]),
                ["db-migrate", "--dir", str(d), "--yes"],
            )
            # 3. Existing SQLite Docker Compose host -> upgrade --auto-migrate
            (d / "docker-compose.yml").write_text("services: {}\n", encoding="utf-8")
            self.assertEqual(
                self.run_wrapper(d, ["--yes"]),
                ["upgrade", "--auto-migrate", "--dir", str(d), "--yes"],
            )
            # 4. Already migrated PostgreSQL Docker host -> upgrade --db postgres
            (d / ".env").write_text("VM2API_DB_DRIVER=postgres\n", encoding="utf-8")
            self.assertEqual(
                self.run_wrapper(d, []),
                ["upgrade", "--db", "postgres", "--dir", str(d)],
            )
            # 5. Rollback & status
            self.assertEqual(self.run_wrapper(d, ["--rollback"]), ["db-rollback", "--dir", str(d)])
            self.assertEqual(self.run_wrapper(d, ["--status"]), ["db-status", "--dir", str(d)])
            self.assertEqual(
                self.run_wrapper(d, ["--check-deps"]),
                ["db-migrate", "--dir", str(d), "--check-deps"],
            )
            self.assertEqual(
                self.run_wrapper(d, ["--preflight"]),
                ["db-migrate", "--dir", str(d), "--preflight"],
            )

    def test_a_rehearsal_flag_never_turns_into_a_rollback(self):
        with tempfile.TemporaryDirectory() as tmp:
            shutil.copy2(INSTALL_PG, Path(tmp) / "install-pg.sh")
            make_exe(Path(tmp) / "install.sh", f'#!/usr/bin/env bash\ntouch "{tmp}/invoked"\n')
            for flags in (["--rollback", "--dry-run"], ["--preflight", "--rollback"]):
                with self.subTest(flags=flags):
                    res = subprocess.run(
                        ["bash", str(Path(tmp) / "install-pg.sh"), "--dir", tmp, *flags],
                        capture_output=True,
                        text=True,
                        timeout=10,
                    )
                    self.assertNotEqual(res.returncode, 0, res.stdout)
                    self.assertFalse((Path(tmp) / "invoked").exists())

    def test_rollback_with_an_explicit_database_path_reaches_the_script(self):
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(
                self.run_wrapper(Path(tmp), ["--rollback", "--sqlite", "/data/kin.db"]),
                ["db-migrate", "--dir", tmp, "--rollback", "--sqlite", "/data/kin.db"],
            )

    def test_routes_systemd_host_with_leftover_docker_compose_to_db_migrate(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp) / "app"
            fake_bin = Path(tmp) / "bin"
            wrapper_dir = Path(tmp) / "wrapper"
            (d / "data").mkdir(parents=True)
            (d / "data" / "kin.db").write_text("sqlite", encoding="utf-8")
            # Leftover docker-compose.yml co-existing on a live systemd/overlay host
            (d / "docker-compose.yml").write_text("services: {}\n", encoding="utf-8")
            fake_bin.mkdir()
            wrapper_dir.mkdir()

            make_exe(
                fake_bin / "systemctl",
                "#!/usr/bin/env bash\nif [ \"$1\" = \"is-active\" ] || [ \"$1\" = \"is-enabled\" ]; then exit 0; fi\nexit 0\n",
            )
            make_exe(
                fake_bin / "docker",
                "#!/usr/bin/env bash\n# Only slot containers running, no vm2api control container\necho 'kin-01'\n",
            )
            shutil.copy2(INSTALL_PG, wrapper_dir / "install-pg.sh")
            out_file = wrapper_dir / "invoked.txt"
            make_exe(
                wrapper_dir / "install.sh",
                f'#!/usr/bin/env bash\nprintf "%s\\n" "$@" > "{out_file}"\n',
            )
            env = os.environ.copy()
            env["PATH"] = f"{fake_bin}:{env.get('PATH', '')}"
            env["VM2API_SYSTEMD_DROPIN_DIR"] = str(Path(tmp) / "dropin")

            # Unmigrated SQLite on systemd + leftover docker-compose.yml -> MUST route to db-migrate (not Docker upgrade!)
            res = subprocess.run(
                ["bash", str(wrapper_dir / "install-pg.sh"), "--dir", str(d), "--yes"],
                env=env,
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(out_file.read_text(encoding="utf-8").splitlines(), ["db-migrate", "--dir", str(d), "--yes"])

            # Once migrated via .env.postgres -> routes to db-status (never Docker upgrade!)
            (d / ".env.postgres").write_text("VM2API_DB_DRIVER=postgres\n", encoding="utf-8")
            res2 = subprocess.run(
                ["bash", str(wrapper_dir / "install-pg.sh"), "--dir", str(d)],
                env=env,
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(res2.returncode, 0, res2.stderr)
            self.assertEqual(out_file.read_text(encoding="utf-8").splitlines(), ["db-status", "--dir", str(d)])


class ReplaceDbToPgPreflightTests(unittest.TestCase):
    def test_systemd_effective_env_reads_strangler_port_and_db_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "app"
            fake_bin = Path(tmp) / "bin"
            (root / "data").mkdir(parents=True)
            custom_db = root / "data" / "custom-kin.db"
            custom_db.write_text("sqlite", encoding="utf-8")
            # Stale .env has PORT=8787, while systemd strangler.conf overrides PORT=8788 & KIN_DB_PATH
            (root / ".env").write_text("PORT=8787\nVM2API_API_KEY=old-key\n", encoding="utf-8")
            fake_bin.mkdir()

            make_exe(
                fake_bin / "systemctl",
                f"""#!/usr/bin/env bash
if [ "$1" = "show" ]; then
  if [[ "$*" == *"--property=Environment "* ]] || [[ "$*" == *"--property=Environment"* && "$*" != *"EnvironmentFiles"* ]]; then
    echo "PORT=8788 HOST=127.0.0.1 KIN_API_KEY=real-systemd-key KIN_DB_PATH={custom_db}"
  fi
  exit 0
fi
exit 0
""",
            )
            curl_log = Path(tmp) / "curl.log"
            make_exe(fake_bin / "curl", f'#!/usr/bin/env bash\necho "$*" >> "{curl_log}"\nexit 0\n')
            make_exe(fake_bin / "docker", "#!/usr/bin/env bash\nexit 0\n")

            env = os.environ.copy()
            env["PATH"] = f"{fake_bin}:{env.get('PATH', '')}"
            res = subprocess.run(
                ["bash", str(REPLACE_PG), "--dir", str(root), "--mode", "systemd", "--status"],
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn(str(custom_db), res.stdout)
            self.assertIn("http://127.0.0.1:8788/health", res.stdout)
            self.assertIn("127.0.0.1:8788/health", curl_log.read_text(encoding="utf-8"))

    def test_v2_native_async_pg_layout_without_pg_sync_db_passes_safety_gate(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "app"
            fake_bin = Path(tmp) / "bin"
            (root / "src" / "lib" / "db" / "pg").mkdir(parents=True)
            (root / "src" / "lib" / "db" / "pg" / "config.mjs").write_text("export {}\n", encoding="utf-8")
            (root / "src" / "lib" / "db" / "pg" / "pg-pool.mjs").write_text("export {}\n", encoding="utf-8")
            (root / "data").mkdir(parents=True)
            (root / "data" / "kin.db").write_text("sqlite", encoding="utf-8")
            fake_bin.mkdir()
            for tool in ("curl", "openssl", "python3", "psql", "pg_dump", "pg_isready", "systemctl"):
                make_exe(fake_bin / tool, "#!/usr/bin/env bash\nexit 0\n")
            env = os.environ.copy()
            env["PATH"] = f"{fake_bin}:{env.get('PATH', '')}"
            status_res = subprocess.run(
                ["bash", str(REPLACE_PG), "--dir", str(root), "--mode", "systemd", "--status"],
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(status_res.returncode, 0, status_res.stderr)
            self.assertIn("native-async", status_res.stdout)
            self.assertNotIn("UNSAFE", status_res.stdout)

    def test_install_upgrade_sqlite_choice_keep_migrate_and_arm64_data_dir(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "app"
            (root / ".local" / "arm64" / "data").mkdir(parents=True)
            (root / ".local" / "arm64" / "data" / "kin.db").write_text("sqlite", encoding="utf-8")
            (root / ".env").write_text("COMPOSE_FILE=docker-compose.yml:docker-compose.arm64.yml\n", encoding="utf-8")

            # 1. Non-interactive upgrade targeting v2.0.0 without explicit choice fails closed
            fail_res = run_defs(
                f"""
INSTALL_DIR="{root}"
HOST_ARCH=arm64
is_interactive() {{ return 1; }}
resolve_sqlite_upgrade_choice v2.0.0 source
"""
            )
            self.assertNotEqual(fail_res.returncode, 0)
            self.assertIn("--migrate-pg", fail_res.stdout + fail_res.stderr)
            self.assertIn("--keep-sqlite", fail_res.stdout + fail_res.stderr)

            # 2. --keep-sqlite clamps v2.0.0 to SQLITE_LAST_TAG
            keep_res = run_defs(
                f"""
INSTALL_DIR="{root}"
HOST_ARCH=arm64
KEEP_SQLITE=1
resolve_sqlite_upgrade_choice v2.0.0 source
echo "ACTION=$UPGRADE_SQLITE_ACTION TAG=$UPGRADE_RESOLVED_TAG DATA=$(resolve_host_data_dir source)"
"""
            )
            self.assertEqual(keep_res.returncode, 0, keep_res.stderr)
            self.assertIn("ACTION=keep_sqlite", keep_res.stdout)
            self.assertIn("TAG=v1.5.160", keep_res.stdout)
            self.assertIn(".local/arm64/data", keep_res.stdout)

            # 3. --keep-sqlite + explicit --version v2.0.0 is rejected
            conflict_res = run_defs(
                f"""
INSTALL_DIR="{root}"
HOST_ARCH=arm64
KEEP_SQLITE=1
TARGET_VERSION=v2.0.0
resolve_sqlite_upgrade_choice v2.0.0 source
"""
            )
            self.assertNotEqual(conflict_res.returncode, 0)

            # 4. A saved VM2API_LEGACY_SQLITE_PIN does not authorize an unattended upgrade
            pin_env = "COMPOSE_FILE=docker-compose.yml:docker-compose.arm64.yml\nVM2API_LEGACY_SQLITE_PIN=v1.5.160\n"
            (root / ".env").write_text(pin_env, encoding="utf-8")
            pin_res = run_defs(
                f"""
INSTALL_DIR="{root}"
HOST_ARCH=arm64
is_interactive() {{ return 1; }}
resolve_sqlite_upgrade_choice v2.0.0 source
echo REACHED
"""
            )
            pin_out = pin_res.stdout + pin_res.stderr
            self.assertNotEqual(pin_res.returncode, 0, pin_out)
            self.assertNotIn("REACHED", pin_out)
            self.assertIn("之前选择过保持 SQLite", pin_out)
            self.assertIn("upgrade --keep-sqlite", pin_out)
            self.assertEqual((root / ".env").read_text(encoding="utf-8"), pin_env)

            # 5. --migrate-pg overrides pin and selects migrate_pg action for v2.0.0
            mig_res = run_defs(
                f"""
INSTALL_DIR="{root}"
HOST_ARCH=arm64
AUTO_MIGRATE=1
resolve_sqlite_upgrade_choice v2.0.0 source
echo "ACTION=$UPGRADE_SQLITE_ACTION TAG=$UPGRADE_RESOLVED_TAG"
"""
            )
            self.assertEqual(mig_res.returncode, 0, mig_res.stderr)
            self.assertIn("ACTION=migrate_pg", mig_res.stdout)
            self.assertIn("TAG=v2.0.0", mig_res.stdout)

    def test_sqlite_upgrade_to_a_node_free_release_prints_two_steps_and_changes_nothing(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "app"
            (root / "data").mkdir(parents=True)
            (root / "data" / "kin.db").write_text("sqlite", encoding="utf-8")
            env_text = "VM2API_IMAGE_TAG=v1.5.160\nVM2API_DB_DRIVER=sqlite\n"
            (root / ".env").write_text(env_text, encoding="utf-8")
            for choice in ("AUTO_MIGRATE=1", "AUTO_MIGRATE=1\nNO_START=1", "is_interactive() { return 1; }"):
                res = run_defs(
                    f"""
INSTALL_DIR="{root}"
HOST_ARCH=amd64
{choice}
resolve_sqlite_upgrade_choice v2.0.254 image
echo REACHED
"""
                )
                out = res.stdout + res.stderr
                self.assertNotEqual(res.returncode, 0, out)
                self.assertNotIn("REACHED", out)
                self.assertIn("upgrade --migrate-pg --version v2.0.251", out)
                self.assertEqual((root / ".env").read_text(encoding="utf-8"), env_text)

    def test_migration_script_refuses_before_stopping_anything(self):
        for node_free in (True, False):
            with self.subTest(node_free=node_free), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp) / "app"
                fake_bin = Path(tmp) / "bin"
                (root / "data").mkdir(parents=True)
                (root / "data" / "kin.db").write_text("sqlite", encoding="utf-8")
                (root / "docker-compose.yml").write_text("services:\n  vm2api: {}\n", encoding="utf-8")
                fake_bin.mkdir()
                log = Path(tmp) / "docker.log"
                marker = "echo vm2api-node-free" if node_free else ":"
                make_exe(
                    fake_bin / "docker",
                    f"""#!/usr/bin/env bash
echo "$*" >> "{log}"
case "$*" in
  *node-free*) {marker} ;;
  *"--entrypoint node"*) exit 1 ;;
esac
exit 0
""",
                )
                for tool in ("curl", "openssl", "python3", "psql", "pg_dump", "pg_isready"):
                    make_exe(fake_bin / tool, "#!/usr/bin/env bash\nexit 0\n")
                env = os.environ.copy()
                env["PATH"] = f"{fake_bin}:{env.get('PATH', '')}"
                res = subprocess.run(
                    ["bash", str(REPLACE_PG), "--dir", str(root), "--mode", "docker",
                     "--database-url", "postgresql://u:p@127.0.0.1:5432/vm2api",
                     "--no-redis", "--no-install-deps", "--yes"],
                    env=env, capture_output=True, text=True, timeout=30,
                )
                out = res.stdout + res.stderr
                calls = log.read_text(encoding="utf-8").splitlines() if log.exists() else []
                self.assertNotEqual(res.returncode, 0, out)
                self.assertFalse([c for c in calls if " stop" in f" {c}" or " up " in f" {c} "], calls)
                self.assertIn("upgrade --migrate-pg --version v2.0.251", out)

    def test_cmd_upgrade_v2_migrate_pg_uses_migrate_before_boot_without_starting_v2_on_sqlite(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "app"
            (root / "data").mkdir(parents=True)
            (root / "data" / "kin.db").write_text("sqlite", encoding="utf-8")
            (root / "docker-compose.yml").write_text("services:\n  vm2api: {}\n", encoding="utf-8")
            (root / ".env.example").write_text("PORT=8787\n", encoding="utf-8")
            (root / ".env").write_text(
                "VM2API_ADMIN_PASSWORD=keep\nVM2API_IMAGE_TAG=v1.5.160\nVM2API_DB_DRIVER=sqlite\n",
                encoding="utf-8",
            )
            (root / "VERSION").write_text("1.5.160\n", encoding="utf-8")
            trace = Path(tmp) / "trace.log"
            body = f"""
INSTALL_DIR="{root}"
HOST_ARCH=amd64
AUTO_MIGRATE=1
SYNC_WRAP=0
TARGET_VERSION=v2.0.0
need_root() {{ :; }}
require_cmds() {{ :; }}
resolve_host_arch() {{ HOST_ARCH=amd64; }}
fetch_release_files() {{ echo "fetch:$1" >> "{trace}"; }}
prepare_arch_env() {{ echo "arch:$1" >> "{trace}"; }}
prepare_arm64_host() {{ :; }}
compose() {{ echo "compose:tag=${{VM2API_IMAGE_TAG:-}}:$*" >> "{trace}"; }}
start_stack() {{ echo "FORBIDDEN_START_STACK" >> "{trace}"; return 99; }}
cmd_db_migrate() {{ echo "migrate:$*" >> "{trace}"; echo "env_tag=$(env_get VM2API_IMAGE_TAG)" >> "{trace}"; }}
prepare_gemini_host() {{ echo "gemini:$1" >> "{trace}"; }}
run_upgrade_vm_maintain() {{ echo "maintain" >> "{trace}"; }}
require_unused_pg_target() {{ :; }}
cmd_upgrade
"""
            res = run_defs(body)
            self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
            lines = trace.read_text(encoding="utf-8").splitlines()
            self.assertNotIn("FORBIDDEN_START_STACK", lines)
            self.assertEqual(lines[0], "fetch:v2.0.0")
            self.assertIn("compose:tag=v2.0.0:pull vm2api", lines)
            check = next(i for i, l in enumerate(lines) if l.startswith("compose:tag=v2.0.0:run "))
            self.assertLess(check, next(i for i, l in enumerate(lines) if l.startswith("migrate:")))
            self.assertIn("env_tag=v1.5.160", lines)
            mig_line = next(l for l in lines if l.startswith("migrate:"))
            self.assertIn("--auto-catchup", mig_line)
            self.assertIn("--sqlite-last-tag v1.5.160", mig_line)
            self.assertIn("--target-image-tag v2.0.0", mig_line)
            self.assertLess(lines.index(mig_line), lines.index("gemini:v2.0.0"))
            self.assertLess(lines.index("gemini:v2.0.0"), lines.index("maintain"))

    def test_init_arm64_env_writes_pg_redis_credentials_and_driver(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake_root = Path(tmp)
            (fake_root / "deploy").mkdir()
            script_copy = fake_root / "deploy" / "init-arm64-env.py"
            shutil.copy2(REPO_ROOT / "deploy" / "init-arm64-env.py", script_copy)
            res = subprocess.run(
                ["python3", str(script_copy)],
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            env_text = (fake_root / ".env").read_text(encoding="utf-8")
            self.assertIn("VM2API_DB_DRIVER=postgres\n", env_text)
            self.assertIn("POSTGRES_USER=vm2api\n", env_text)
            self.assertRegex(env_text, r"POSTGRES_PASSWORD=[0-9a-f]{48}\n")
            self.assertRegex(env_text, r"REDIS_PASSWORD=[0-9a-f]{48}\n")


ROLLBACK_DEFINITIONS = REPLACE_PG.read_text().split('\nif [ "$DO_STATUS" = 1 ]; then\n')[0]
ROLLBACK_STUBS = """
ORIGINAL_STOP="$(declare -f stop_control_plane)"
detect_mode() { echo docker; }
detect_bluegreen_active() { :; }
stop_control_plane() { echo stop >> "$INSTALL_DIR/events"; }
start_control_plane() { echo start >> "$INSTALL_DIR/events"; }
restore_gemini_postgres_env() { :; }
curl() { return 0; }
"""


class RollbackSafetyTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="rollback fixture ")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        (self.root / "data/backups").mkdir(parents=True)
        self.env = self.root / ".env"
        self.env.write_text("VM2API_DB_DRIVER=postgres\nVM2API_IMAGE_TAG=v2.0.16\n")
        self.database = self.root / "data/kin.db"
        with closing(sqlite3.connect(self.database)) as db:
            db.execute("CREATE TABLE accounts(value TEXT)")
            db.execute("INSERT INTO accounts VALUES ('original')")
            db.commit()

    def run_script(self, body="do_rollback", new_group=False):
        env = dict(os.environ, VM2API_DIR=str(self.root))
        for key in ("COMPOSE_FILE", "COMPOSE_PATH_SEPARATOR", "VM2API_SQLITE_LAST_TAG"):
            env.pop(key, None)
        return subprocess.run(["bash", "-s"], input=ROLLBACK_DEFINITIONS + ROLLBACK_STUBS + body,
                              env=env, text=True, capture_output=True, timeout=12,
                              start_new_session=new_group)

    def backup(self, stamp="20261207-120000", identity=False):
        backup = self.root / "data/backups" / ("pre-pg-migration-" + stamp)
        backup.mkdir()
        (backup / ".env.bak").write_text("VM2API_DB_DRIVER=sqlite\nVM2API_IMAGE_TAG=v1.5.160\n")
        (backup / "pre-migrate-meta.env").write_text("PREV_GIT_SHA=\n")
        shutil.copy2(self.database, backup / "kin.db")
        if identity:
            self.record_identity(self.database, backup)
        return backup

    def record_identity(self, database, backup):
        """The files record_rollback_sqlite writes in the migrator of v2.0.251 (a release this script rolls back)."""
        stat_result = os.stat(database)
        (backup / "sqlite-source-path").write_text(f"{os.path.realpath(database)}\n", encoding="utf-8")
        (backup / "sqlite-source-id").write_text(f"{stat_result.st_dev}:{stat_result.st_ino}\n", encoding="utf-8")
        (backup / "sqlite-source-input-path").write_text(f"{database}\n", encoding="utf-8")

    def assert_untouched(self, result):
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertFalse((self.root / "events").exists(), result.stdout)
        self.assertIn("VM2API_DB_DRIVER=postgres", self.env.read_text())

    def test_no_backup_does_not_stop_or_switch_the_running_backend(self):
        self.assert_untouched(self.run_script())
        # A mistyped --dir cannot be locked, which is not the same as another run holding the lock.
        result = self.run_script('INSTALL_DIR="$INSTALL_DIR/missing"; do_rollback')
        self.assert_untouched(result)
        self.assertNotIn("已有一次部署", result.stderr)
        self.assertIn("没能锁住", result.stdout)

    def test_missing_original_database_is_not_recreated_as_empty_sqlite(self):
        self.backup()
        self.database.unlink()
        self.assert_untouched(self.run_script(f'SQLITE_PATH="{self.database}"; do_rollback'))
        self.assertFalse(self.database.exists())

    def test_incomplete_latest_attempt_never_replays_an_older_backup(self):
        self.backup()
        latest = self.backup("20261207-130000")
        (latest / "snapshot-incomplete").touch()
        self.assert_untouched(self.run_script(f'SQLITE_PATH="{self.database}"; do_rollback'))

    def test_old_backup_requires_explicit_sqlite_instead_of_guessing_custom_bind(self):
        self.backup()
        self.assert_untouched(self.run_script())

    def test_legacy_backup_can_be_verified_with_explicit_original_path(self):
        self.backup()
        result = self.run_script(f'SQLITE_PATH="{self.database}"; do_rollback')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / "events").read_text().splitlines(), ["stop", "start"])

    def test_changed_database_or_wal_keeps_pg_running(self):
        backup = self.backup(identity=True)
        with closing(sqlite3.connect(self.database)) as db:
            db.execute("INSERT INTO accounts VALUES ('new')")
            db.commit()
        self.assert_untouched(self.run_script())
        shutil.copyfile(backup / "kin.db", self.database)
        Path(str(self.database) + "-wal").write_bytes(b"new wal")
        self.assert_untouched(self.run_script())

    def empty_wal_cases(self):
        """Fresh identity backups, one per case, so no WAL leaks from the previous one."""
        backup = self.backup(identity=True)
        wal = Path(str(self.database) + "-wal")
        saved = backup / "kin.db-wal"

        def reset():
            for path in (wal, saved):
                path.unlink(missing_ok=True)
            (self.root / "events").unlink(missing_ok=True)
            self.env.write_text("VM2API_DB_DRIVER=postgres\nVM2API_IMAGE_TAG=v2.0.16\n")

        return wal, saved, reset

    def test_empty_wal_counts_as_no_wal_on_either_side(self):
        # A read-only open of a WAL-mode database leaves a 0-byte -wal that the backup lacks.
        wal, saved, reset = self.empty_wal_cases()
        for label, side in (("live only", (wal,)), ("backup only", (saved,)), ("both", (wal, saved))):
            with self.subTest(label):
                reset()
                for path in side:
                    path.write_bytes(b"")
                result = self.run_script()
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual((self.root / "events").read_text().splitlines(), ["stop", "start"])
                self.assertTrue(all(path.is_file() for path in side), "rollback must not delete a WAL")

    def test_wal_with_content_or_a_symlink_still_keeps_pg_running(self):
        wal, saved, reset = self.empty_wal_cases()
        empty = self.root / "empty"
        empty.write_bytes(b"")
        cases = {
            "live symlink to an empty file": lambda: wal.symlink_to(empty),
            "backup symlink to an empty file": lambda: saved.symlink_to(empty),
            "backup has content, live is empty": lambda: (saved.write_bytes(b"frames"), wal.write_bytes(b"")),
            "backup has content, live is gone": lambda: saved.write_bytes(b"frames"),
            "live has content, backup is empty": lambda: (wal.write_bytes(b"frames"), saved.write_bytes(b"")),
            "both have different content": lambda: (wal.write_bytes(b"new"), saved.write_bytes(b"old")),
            "live is a pipe": lambda: os.mkfifo(wal),
        }
        for label, arrange in cases.items():
            with self.subTest(label):
                reset()
                arrange()
                self.assert_untouched(self.run_script())
        with self.subTest("checkpointed writes: empty WAL, changed database"):
            reset()
            with closing(sqlite3.connect(self.database)) as db:
                db.execute("INSERT INTO accounts VALUES ('new')")
                db.commit()
            wal.write_bytes(b"")
            self.assert_untouched(self.run_script())

    def test_replaced_database_with_identical_content_is_rejected(self):
        backup = self.backup(identity=True)
        self.database.rename(self.database.with_suffix(".old"))
        shutil.copyfile(backup / "kin.db", self.database)
        self.assert_untouched(self.run_script())

    def test_stop_failure_keeps_configuration_and_does_not_restart(self):
        self.backup(identity=True)
        result = self.run_script('stop_control_plane() { return 1; }; do_rollback')
        self.assert_untouched(result)

    def test_database_change_while_stopping_prevents_config_switch(self):
        self.backup(identity=True)
        result = self.run_script('''
stop_control_plane() {
  echo stop >> "$INSTALL_DIR/events"
  printf changed >> "$INSTALL_DIR/data/kin.db"
}
do_rollback
''')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.root / "events").read_text().splitlines(), ["stop"])
        self.assertIn("VM2API_DB_DRIVER=postgres", self.env.read_text())
        log = self.rollback_log(result)
        self.assertIn("原 SQLite 或 WAL 与备份不一致", log)
        self.assertIn("控制面已停止", log)
        self.assertIn("docker compose start vm2api", log)

    def rollback_log(self, result=None):
        """The one log of the rollback: private, and announced before the control plane is stopped."""
        (path,) = (self.root / "data/backups").glob("rollback-*")
        self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
        if result is not None:
            self.assertIn(str(path), result.stdout)
        return path.read_text()

    def test_failed_start_is_logged_without_the_output_of_compose(self):
        self.backup(identity=True)
        # Compose quotes the line of .env it cannot read.
        result = self.run_script('''
start_control_plane() { echo 'unterminated quoted value "s3cret' >&2; return 7; }
do_rollback
''')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("s3cret", result.stdout + result.stderr)
        log = self.rollback_log(result)
        self.assertNotIn("s3cret", log)
        self.assertIn("退出码 7", log)
        self.assertIn("docker compose up -d --no-deps --force-recreate vm2api", log)

    def test_failed_configuration_switch_names_the_command_to_repeat(self):
        self.backup(identity=True)
        result = self.run_script("restore_rollback_metadata() { return 1; }; do_rollback")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.root / "events").read_text().splitlines(), ["stop"])
        log = self.rollback_log(result)
        self.assertIn("控制面已停止", log)
        self.assertRegex(log, r"replace-db-to-pg\.sh --dir .* --rollback")

    def test_rollback_goes_on_without_its_log(self):
        self.backup(identity=True)
        for label, stub in (("cannot be created", "return 1"), ("cannot be written", 'mkdir "$1"; echo "$1"')):
            with self.subTest(label):
                (self.root / "events").unlink(missing_ok=True)
                self.env.write_text("VM2API_DB_DRIVER=postgres\nVM2API_IMAGE_TAG=v2.0.16\n")
                result = self.run_script('''
mktemp() { case "$1" in */rollback-*) touch "$INSTALL_DIR/asked"; %s ;; *) command mktemp "$@" ;; esac; }
do_rollback
''' % stub)
                self.assertTrue((self.root / "asked").exists())
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual((self.root / "events").read_text().splitlines(), ["stop", "start"])
                self.assertIn("VM2API_DB_DRIVER=sqlite", self.env.read_text())

    def test_catchup_snapshot_requires_manual_recovery(self):
        backup = self.backup(identity=True)
        (backup / "pre-catchup").mkdir()
        self.assert_untouched(self.run_script())

    def test_incomplete_identity_does_not_fall_back_to_legacy(self):
        backup = self.backup(identity=True)
        (backup / "sqlite-source-id").unlink()
        self.assert_untouched(self.run_script(f'SQLITE_PATH="{self.database}"; do_rollback'))

    def test_stop_control_plane_propagates_real_command_failures(self):
        result = self.run_script('''
eval "$ORIGINAL_STOP"
compose_cmd() { return 1; }
docker() { return 1; }
stop_control_plane docker ""
''')
        self.assertNotEqual(result.returncode, 0)

    def run_bluegreen_rollback(self, **case):
        """A whole rollback against a stand-in for the Docker daemon. `state` is "running STARTED_AT"."""
        for name in ("events", "exiting", "policy", "away"):
            (self.root / name).unlink(missing_ok=True)
        (self.root / "events").touch()
        (self.root / "state").write_text("true first\n")
        self.env.write_text("VM2API_DB_DRIVER=postgres\nVM2API_IMAGE_TAG=v2.0.16\n")
        settings = "".join(f"{key}={value}\n" for key, value in case.items())
        result = self.run_script(settings + '''
eval "$ORIGINAL_STOP"
detect_bluegreen_active() { echo blue; }
docker() {
  local running started left
  if [ "${!#}" = vm2api-green ]; then
    case "${OTHER:-absent}" in
      absent) echo "Error response from daemon: No such container: vm2api-green" >&2; return 1 ;;
      unknown) echo "failed to connect to the docker API at unix:///var/run/docker.sock: dial unix /var/run/docker.sock: connect: no such file or directory" >&2; return 1 ;;
      *) echo "$OTHER"; return 0 ;;
    esac
  fi
  echo "docker $*" >> "$INSTALL_DIR/events"
  if [ "$1" = inspect ] && [ -s "$INSTALL_DIR/away" ]; then
    # One look less until the daemon is back. The text is what Docker 29 says.
    sed -i.bak 1d "$INSTALL_DIR/away"
    echo "failed to connect to the docker API at unix:///var/run/docker.sock: dial unix /var/run/docker.sock: connect: no such file or directory" >&2
    return 1
  fi
  [ "${STARTED_AT_FAILS:-0}" = 0 ] || [ "${3:-}" != '{{.State.StartedAt}}' ] || return 1
  # Told to stop and still up for that many more looks at it.
  if [ "$1" = inspect ] && [ -f "$INSTALL_DIR/exiting" ]; then
    left=$(cat "$INSTALL_DIR/exiting")
    if [ "$left" -gt 0 ]; then
      echo $((left - 1)) > "$INSTALL_DIR/exiting"
    else
      rm "$INSTALL_DIR/exiting"
      echo "false first" > "$INSTALL_DIR/state"
    fi
  fi
  read -r running started < "$INSTALL_DIR/state"
  case "$1" in
    inspect)
      started="${3//'{{.State.StartedAt}}'/$started}"
      echo "${started//'{{.State.Running}}'/$running}"
      ;;
    update) echo "$2" > "$INSTALL_DIR/policy" ;;
    kill) [ "${TERM_ENDS_IT:-0}" = 0 ] || echo "false $started" > "$INSTALL_DIR/state" ;;
    stop|restart)
      if [ "$running" = true ] && [ "${END_FAILS:-0}" = 1 ]; then
        echo 3 > "$INSTALL_DIR/exiting"
        [ "${DAEMON_AWAY:-0}" = 0 ] || printf '%s\n' 1 2 3 4 > "$INSTALL_DIR/away"
        return 1
      fi
      [ "$1" = restart ] || [ "${CTRL_C_AT_STOP:-0}" = 0 ] || kill -INT $$
      echo "false $started" > "$INSTALL_DIR/state"
      [ "$1" = stop ] || docker start "$4"
      ;;
    start)
      # Nothing to do, and no error, while the container still runs.
      [ "$running" = false ] || return 0
      [ "${START_FAILS:-0}" = 0 ] || return 1
      echo "true again" > "$INSTALL_DIR/state"
      ;;
  esac
}
sleep() {
  echo "sleep $*" >> "$INSTALL_DIR/events"
  [ "$(grep -c '^sleep' "$INSTALL_DIR/events")" != "${CTRL_C_AT_SLEEP:-0}" ] || kill -INT $$
}
do_rollback
''')
        # What becomes of a container which was still exiting when the script ended.
        exiting = (self.root / "exiting").exists()
        state = "false first" if exiting else (self.root / "state").read_text().strip()
        return result, (self.root / "events").read_text().splitlines(), state

    def test_bluegreen_stop_signals_twice_before_the_container_is_killed(self):
        self.backup(identity=True)
        for ends, waits in ((0, 40), (1, 0)):  # 60s in all, as before
            with self.subTest(ends=ends):
                result, events, state = self.run_bluegreen_rollback(TERM_ENDS_IT=ends)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(events.count("sleep 1"), waits)
                self.assertEqual([e for e in events if not e.startswith(("sleep", "docker inspect"))], [
                    "docker update --restart=no vm2api-blue",
                    "docker kill --signal=TERM vm2api-blue",
                    "docker stop -t 20 vm2api-blue",
                    # Leaves the policy as it was: whatever starts the container again may not set it.
                    "docker update --restart=unless-stopped vm2api-blue",
                    "start",
                ])
                self.assertEqual(state, "false first")
                self.assertIn("VM2API_DB_DRIVER=sqlite", self.env.read_text())

    def test_bluegreen_rollback_that_cannot_stop_leaves_the_service_running(self):
        self.backup(identity=True)
        for label, case in (
            ("the stop fails while the container still exits", {"END_FAILS": 1}),
            ("Ctrl-C during the wait", {"CTRL_C_AT_SLEEP": 5}),
            ("Ctrl-C during the wait, then the stop fails", {"CTRL_C_AT_SLEEP": 5, "END_FAILS": 1}),
            ("Ctrl-C during the last stop", {"CTRL_C_AT_STOP": 1}),
            ("the daemon itself restarts", {"END_FAILS": 1, "DAEMON_AWAY": 1}),
            ("Ctrl-C, and its first run is unknown", {"CTRL_C_AT_STOP": 1, "STARTED_AT_FAILS": 1}),
            ("it does not start again", {"END_FAILS": 1, "START_FAILS": 1}),
        ):
            with self.subTest(label):
                result, events, state = self.run_bluegreen_rollback(**case)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertNotIn("start", events)
                self.assertIn("VM2API_DB_DRIVER=postgres", self.env.read_text())
                self.assertEqual((self.root / "policy").read_text(), "--restart=unless-stopped\n")
                if "START_FAILS" in case:
                    self.assertEqual(state, "false first")
                    self.assertIn("服务现在不可用", result.stderr)
                    self.assertNotIn("已重新启动", result.stderr)
                else:
                    self.assertEqual(state, "true again")
                    self.assertEqual(events.count("docker start vm2api-blue"), 1)
                    self.assertIn("已重新启动", result.stderr)
                    self.assertEqual("已取消回滚" in result.stderr, any("CTRL_C" in key for key in case))

    def test_bluegreen_rollback_is_refused_while_the_other_color_runs(self):
        self.backup(identity=True)
        for other, message in (("true", "vm2api-green 还在运行"), ("unknown", "无法确认 vm2api-green")):
            with self.subTest(other):
                result, events, state = self.run_bluegreen_rollback(OTHER=other)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)
                if other == "true":
                    for hint in ("bg-deploy.sh --status", "--cutover blue green", "role=standby", "v2.0.282"):
                        self.assertIn(hint, result.stderr)
                self.assertEqual([e for e in events if not e.startswith("docker inspect")], [])
                self.assertEqual(state, "true first")
                self.assertIn("VM2API_DB_DRIVER=postgres", self.env.read_text())
        with self.subTest("it has already exited"):
            result, events, _ = self.run_bluegreen_rollback(OTHER="false")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("start", events)

    def test_interrupted_rollback_still_switches_and_starts_the_control_plane(self):
        self.backup(identity=True)
        # `step` signals the process group as a terminal does. Its reader is gone as well, as after `| tee`. A command
        # in that group stops: docker and git handle Ctrl-C themselves, even where the script ignores it.
        stubs = '''
step() {
  [ "$1" = "$INTERRUPT_AT" ] && [ ! -e "$INSTALL_DIR/interrupted" ] || return 0
  touch "$INSTALL_DIR/interrupted"
  kill "$READER"
  while kill -0 "$READER" 2>/dev/null; do sleep 0.05; done
  kill -s "$SIGNAL" -- "-$$"
  [ "$(ps -o pgid= -p "$BASHPID")" -ne "$$" ] || exit 130
}
wrap() { eval "real_$(declare -f "$1")"; eval "$1() { $2; real_$1 \\"\\$@\\"; }"; }
wrap stop_control_plane 'step stop'
wrap start_control_plane 'step start'
wrap restore_rollback_metadata 'step "half switched"'
wrap rollback_git_checkout 'step "git $2"'
exec > >(exec cat >/dev/null) 2>&1
READER=$!
do_rollback
'''
        for at, signal_name in (("stop", "INT"), ("git apply", "INT"), ("half switched", "HUP"), ("start", "INT")):
            with self.subTest(at):
                for name in ("events", "interrupted"):
                    (self.root / name).unlink(missing_ok=True)
                for log in (self.root / "data/backups").glob("rollback-*"):
                    log.unlink()
                self.env.write_text("VM2API_DB_DRIVER=postgres\nVM2API_IMAGE_TAG=v2.0.16\n")
                self.run_script(f"INTERRUPT_AT='{at}' SIGNAL={signal_name}\n{stubs}", new_group=True)
                self.assertTrue((self.root / "interrupted").exists())
                events = self.root / "events"
                self.assertEqual(events.read_text().split() if events.exists() else [], ["stop", "start"])
                self.assertEqual(self.env.read_text(), "VM2API_DB_DRIVER=sqlite\nVM2API_IMAGE_TAG=v1.5.160\n")
                # Nobody was there to read the result.
                self.assertIn("回滚完成", self.rollback_log())

    def test_rollback_keeps_deploys_out_and_restarts_the_color_itself(self):
        """Both real scripts, against a stand-in for Docker which waits in the rollback's stop signal."""
        self.backup(identity=True)
        for directory in ("bin", "bluegreen", "deploy/bluegreen"):
            (self.root / directory).mkdir(parents=True)
        deploy = self.root / "deploy/bluegreen/bg-deploy.sh"
        shutil.copy2(BG_DEPLOY, deploy)
        (self.root / "bluegreen/active").write_text("blue\n")
        (self.root / "state").write_text("true first\n")
        make_exe(self.root / "bin/docker", '''#!/usr/bin/env bash
echo "docker $*" >>"$FIXTURE/calls"
read -r running started <"$FIXTURE/state"
case "$*" in
  inspect*vm2api-green) echo "Error response from daemon: No such container: vm2api-green" >&2; exit 1 ;;
  inspect*) out="${3//'{{.State.Running}}'/$running}"; echo "${out//'{{.State.StartedAt}}'/$started}" ;;
  kill*)
    for ((i = 0; i < 1200; i++)); do [ ! -e "$FIXTURE/go" ] && [ -d "$FIXTURE" ] || break; /bin/sleep 0.05; done
    echo "false $started" >"$FIXTURE/state" ;;
  compose*" up -d "*) echo "true again" >"$FIXTURE/state" ;;
esac
''')
        make_exe(self.root / "bin/curl", "#!/bin/sh\necho '{\"status\":\"ok\"}'\n")
        make_exe(self.root / "bin/sleep", "#!/bin/sh\nexit 0\n")
        env = {key: value for key, value in os.environ.items() if not key.startswith(("BG_", "VM2API_", "COMPOSE_"))}
        # Whatever gets past the stand-in must not reach a real daemon.
        env.update(FIXTURE=str(self.root), DOCKER_HOST="unix:///nonexistent/docker.sock", PATH=f"{self.root / 'bin'}:{env['PATH']}")
        calls = self.root / "calls"
        rollback = ["bash", str(REPLACE_PG), "--dir", str(self.root), "--rollback"]
        with subprocess.Popen(rollback, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as running:
            try:
                for _ in range(200):
                    if calls.exists() and "docker kill" in calls.read_text():
                        break
                    time.sleep(0.05)
                before = calls.read_text()
                self.assertIn("docker kill", before)
                # The scripts agree on the lock whatever the state directory of blue/green is.
                for command, extra in ((["bash", str(deploy)], {}), (["bash", str(deploy), "--restart"], {}),
                                       (["bash", str(deploy)], {"BG_STATE_DIR": str(self.root / "elsewhere")}),
                                       (rollback, {})):
                    with self.subTest(command[1:], **extra):
                        refused = subprocess.run(command, env={**env, **extra}, text=True, capture_output=True, timeout=10)
                        self.assertNotEqual(refused.returncode, 0)
                        self.assertRegex(refused.stderr, "still running.*nothing was changed|还没做完.*什么都没有改")
                        self.assertEqual(calls.read_text(), before)
                        self.assertIn("VM2API_DB_DRIVER=postgres", self.env.read_text())
            finally:
                (self.root / "go").touch()
            output = running.communicate(timeout=30)[0]
        self.assertEqual(running.returncode, 0, output)
        self.assertRegex(calls.read_text(), "docker compose -p vm2api-blue .* up -d .*--force-recreate")
        self.assertEqual((self.root / "state").read_text(), "true again\n")
        self.assertIn("VM2API_DB_DRIVER=sqlite", self.env.read_text())
        self.assertIn("回滚完成", output)

    def git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.root), "-c", "user.name=Fixture",
                                        "-c", "user.email=fixture@invalid", *args], text=True).strip()

    def test_checkout_preserves_staged_and_unstaged_operator_changes(self):
        self.git("init", "-q")
        config = self.root / "routing.json"
        config.write_text("original")
        self.git("add", "routing.json")
        self.git("commit", "-qm", "original")
        previous = self.git("rev-parse", "HEAD")
        config.write_text("current")
        self.git("commit", "-qam", "current")
        head = self.git("rev-parse", "HEAD")
        backup = self.backup(identity=True)
        (backup / "pre-migrate-meta.env").write_text(f"PREV_GIT_SHA={previous}\n")
        for content in ("operator edit", "original"):
            with self.subTest(content=content):
                config.write_text(content)
                self.git("add", "routing.json")
                tree = self.git("write-tree")
                self.assert_untouched(self.run_script())
                self.assertEqual(self.git("rev-parse", "HEAD"), head)
                self.assertEqual(self.git("write-tree"), tree)
                self.assertEqual(config.read_text(), content)

        config.write_text("current")
        self.git("add", "routing.json")
        config.write_text("unstaged operator edit")
        tree = self.git("write-tree")
        self.assert_untouched(self.run_script())
        self.assertEqual(self.git("write-tree"), tree)
        self.assertEqual(config.read_text(), "unstaged operator edit")

    def test_clean_checkout_restores_saved_metadata_after_git(self):
        self.git("init", "-q")
        version = self.root / "VERSION"
        version.write_text("original")
        self.git("add", "VERSION")
        self.git("commit", "-qm", "original")
        previous = self.git("rev-parse", "HEAD")
        version.write_text("current")
        self.git("commit", "-qam", "current")
        backup = self.backup(identity=True)
        (backup / "VERSION.bak").write_text("saved deployment version")
        (backup / "pre-migrate-meta.env").write_text(f"PREV_GIT_SHA={previous}\n")
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git("rev-parse", "HEAD"), previous)
        self.assertEqual(version.read_text(), "saved deployment version")

    def test_checkout_refuses_to_restore_metadata_over_local_edit(self):
        # VERSION is identical in both commits, so git itself would never touch it; only the explicit
        # check keeps the later restore of VERSION.bak from silently replacing the operator's edit.
        self.git("init", "-q")
        version = self.root / "VERSION"
        routing = self.root / "routing.json"
        version.write_text("same")
        routing.write_text("original")
        self.git("add", "VERSION", "routing.json")
        self.git("commit", "-qm", "original")
        previous = self.git("rev-parse", "HEAD")
        routing.write_text("current")
        self.git("commit", "-qam", "current")
        head = self.git("rev-parse", "HEAD")
        backup = self.backup(identity=True)
        (backup / "VERSION.bak").write_text("saved deployment version")
        (backup / "pre-migrate-meta.env").write_text(f"PREV_GIT_SHA={previous}\n")
        version.write_text("operator edit")
        self.assert_untouched(self.run_script())
        self.assertEqual(self.git("rev-parse", "HEAD"), head)
        self.assertEqual(version.read_text(), "operator edit")

    def test_checkout_refuses_to_change_postgres_environment_file(self):
        self.git("init", "-q")
        env_pg = self.root / ".env.postgres"
        env_pg.write_text("PG_PASSWORD=old\n")
        self.git("add", ".env.postgres")
        self.git("commit", "-qm", "original")
        previous = self.git("rev-parse", "HEAD")
        env_pg.write_text("PG_PASSWORD=current\n")
        self.git("commit", "-qam", "current")
        head = self.git("rev-parse", "HEAD")
        backup = self.backup(identity=True)
        (backup / "pre-migrate-meta.env").write_text(f"PREV_GIT_SHA={previous}\n")
        self.assert_untouched(self.run_script())
        self.assertEqual(self.git("rev-parse", "HEAD"), head)
        self.assertEqual(env_pg.read_text(), "PG_PASSWORD=current\n")

    def test_checkout_never_overwrites_an_ignored_operator_file(self):
        self.git("init", "-q")
        (self.root / ".gitignore").write_text("operator.conf\n")
        local = self.root / "operator.conf"
        local.write_text("tracked in the old commit")
        self.git("add", ".gitignore")
        self.git("add", "-f", "operator.conf")
        self.git("commit", "-qm", "original")
        previous = self.git("rev-parse", "HEAD")
        self.git("rm", "--cached", "-q", "operator.conf")
        self.git("commit", "-qm", "current")
        head = self.git("rev-parse", "HEAD")
        backup = self.backup(identity=True)
        (backup / "pre-migrate-meta.env").write_text(f"PREV_GIT_SHA={previous}\n")
        local.write_text("ignored operator edit")
        result = self.run_script()
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertEqual(self.git("rev-parse", "HEAD"), head)
        self.assertEqual(local.read_text(), "ignored operator edit")
        self.assertIn("VM2API_DB_DRIVER=postgres", self.env.read_text())

    def test_checkout_refuses_untracked_file_collision(self):
        self.git("init", "-q")
        config = self.root / "routing.json"
        config.write_text("original")
        self.git("add", "routing.json")
        self.git("commit", "-qm", "original")
        previous = self.git("rev-parse", "HEAD")
        self.git("rm", "routing.json")
        self.git("commit", "-qm", "current")
        backup = self.backup(identity=True)
        (backup / "pre-migrate-meta.env").write_text(f"PREV_GIT_SHA={previous}\n")
        config.write_text("untracked operator edit")
        self.assert_untouched(self.run_script())
        self.assertEqual(config.read_text(), "untracked operator edit")

    def test_checkout_cannot_repoint_database_parent_symlink(self):
        self.git("init", "-q")
        live = self.root / "live-db"
        live.symlink_to("old-data", target_is_directory=True)
        self.git("add", "live-db")
        self.git("commit", "-qm", "old database link")
        previous = self.git("rev-parse", "HEAD")
        live.unlink()
        live.symlink_to("data", target_is_directory=True)
        self.git("add", "live-db")
        self.git("commit", "-qm", "current database link")
        backup = self.backup(identity=True)
        (backup / "pre-migrate-meta.env").write_text(f"PREV_GIT_SHA={previous}\n")
        result = self.run_script(f'SQLITE_PATH="{live}/kin.db"; do_rollback')
        self.assert_untouched(result)
        self.assertEqual(os.readlink(live), "data")
        # The recorded original input must also be checked without --sqlite;
        # its canonical target alone would hide the directory link.
        self.record_identity(live / "kin.db", backup)
        self.assert_untouched(self.run_script())

    def test_checkout_cannot_replace_ignored_database_parent_with_symlink(self):
        self.git("init", "-q")
        live = self.root / "live-db"
        live.symlink_to("old-data", target_is_directory=True)
        self.git("add", "live-db")
        self.git("commit", "-qm", "old database link")
        previous = self.git("rev-parse", "HEAD")
        self.git("rm", "live-db")
        (self.root / ".gitignore").write_text("live-db/\n")
        self.git("add", ".gitignore")
        self.git("commit", "-qm", "current database directory")
        live.mkdir()
        shutil.copyfile(self.database, live / "kin.db")
        backup = self.backup(identity=True)
        self.database = live / "kin.db"
        self.record_identity(self.database, backup)
        (backup / "pre-migrate-meta.env").write_text(f"PREV_GIT_SHA={previous}\n")
        self.assert_untouched(self.run_script())
        self.assertTrue(live.is_dir())
        self.assertFalse(live.is_symlink())



# `curl` stub: `/health` answers per HEALTH_OK; each `/api/panel/version` probe prints the next
# status code from PANEL_CODES (the last one repeats). Every call is logged to TRACE.
READY_CURL_MOCK = r'''
sleep() { echo "sleep $*" >> "$TRACE"; }
curl() {
  local url="${!#}"
  echo "curl $url" >> "$TRACE"
  case "$url" in
    */health) [ "${HEALTH_OK:-1}" = 1 ] ;;
    */api/panel/version)
      local n codes
      n="$(grep -c '/api/panel/version' "$TRACE")"
      read -r -a codes <<< "$PANEL_CODES"
      [ "$n" -le "${#codes[@]}" ] || n="${#codes[@]}"
      printf '%s' "${codes[$((n - 1))]}"
      [ "${codes[$((n - 1))]}" != 000 ]
      ;;
    *) return 1 ;;
  esac
}
'''


class ControlPlaneReadyTests(unittest.TestCase):
    """`/health` is kin-gateway liveness; panel calls must wait for hosted Node (#4513)."""

    def wait(self, panel_codes, health_ok="1", host=""):
        with tempfile.TemporaryDirectory() as tmp:
            trace = Path(tmp) / "trace"
            trace.write_text("")
            res = run_defs(
                READY_CURL_MOCK + 'docker() { [ "$1" = inspect ] && [ -n "$TEST_HOST" ] && echo "HOST=$TEST_HOST"; }\n'
                + f'INSTALL_DIR="{tmp}"; if wait_health; then echo rc=0; else echo "rc=$?"; fi\n',
                extra_env={"TRACE": str(trace), "PANEL_CODES": panel_codes, "HEALTH_OK": health_ok, "TEST_HOST": host},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            return res, trace.read_text().splitlines()

    def test_panel_address_uses_the_running_container_host(self):
        for host, expected in (("0.0.0.0", "127.0.0.1"), ("::", "127.0.0.1"), ("[::]", "127.0.0.1"),
                               ("127.0.0.2", "127.0.0.2"), (" ::1 ", "[::1]"), ("[::1]", "[::1]")):
            with self.subTest(host=host):
                _, calls = self.wait("200", host=host)
                base = f"curl http://{expected}:8787"
                self.assertEqual(calls, [base + "/health", base + "/api/panel/version"])

    def test_wait_health_holds_until_hosted_node_serves_the_panel(self):
        res, calls = self.wait("000 502 503 401")
        self.assertIn("rc=0", res.stdout)
        probes = [c for c in calls if c.endswith("/api/panel/version")]
        self.assertEqual(len(probes), 4)
        self.assertEqual(calls[0], "curl http://127.0.0.1:8787/health")
        self.assertIn("面板就绪", res.stdout)

    def test_wait_health_passes_at_once_when_the_panel_already_answers(self):
        res, calls = self.wait("200")
        self.assertIn("rc=0", res.stdout)
        self.assertEqual(calls, ["curl http://127.0.0.1:8787/health", "curl http://127.0.0.1:8787/api/panel/version"])
        self.assertNotIn("等待面板就绪", res.stdout)

    def test_wait_health_fails_after_bounded_wait_when_hosted_node_never_listens(self):
        res, calls = self.wait("502")
        self.assertIn("rc=1", res.stdout)
        self.assertEqual(sum(c.endswith("/api/panel/version") for c in calls), 45)
        self.assertIn("面板就绪超时（最后状态 502）", res.stdout + res.stderr)

    def test_wait_health_does_not_probe_the_panel_before_liveness(self):
        res, calls = self.wait("200", health_ok="0")
        self.assertIn("rc=1", res.stdout)
        self.assertFalse(any(c.endswith("/api/panel/version") for c in calls))

    def test_upgrade_slot_refresh_runs_only_after_panel_is_ready(self):
        with tempfile.TemporaryDirectory() as tmp:
            trace = Path(tmp) / "trace"
            trace.write_text("")
            mock = READY_CURL_MOCK + r'''
docker() { echo "docker $*" >> "$TRACE"; }
verify_db_runtime() { :; }
'''
            res = run_defs(
                mock + f'INSTALL_DIR="{tmp}"; wait_health || true; refresh_slot_services; echo done\n',
                extra_env={"TRACE": str(trace), "PANEL_CODES": "502 502 401"},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            calls = trace.read_text().splitlines()
            first_exec = next(i for i, c in enumerate(calls) if c.startswith("docker exec"))
            last_probe = max(i for i, c in enumerate(calls) if c.endswith("/api/panel/version"))
            self.assertLess(last_probe, first_exec)



class ControllingTerminalTests(unittest.TestCase):
    """The installer asks only when /dev/tty really opens; these do not stub is_interactive."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.tmp = Path(temp.name)
        self.root = self.tmp / "app"
        (self.root / "data").mkdir(parents=True)
        self.files = {
            "data/kin.db": "sqlite",
            "docker-compose.yml": "services:\n  vm2api: {}\n",
            ".env": "VM2API_IMAGE_TAG=v1.5.160\nVM2API_DB_DRIVER=sqlite\n",
            "VERSION": "1.5.160\n",
        }
        for name, content in self.files.items():
            (self.root / name).write_text(content, encoding="utf-8")
        fake_bin = self.tmp / "bin"
        fake_bin.mkdir()
        self.calls = self.tmp / "calls.log"
        for tool in ("docker", "curl", "systemctl"):
            make_exe(fake_bin / tool, f'#!/usr/bin/env bash\necho "{tool} $*" >> "{self.calls}"\n')
        self.env = {"PATH": f"{fake_bin}:{os.environ['PATH']}"}

    def body(self, command: str, setup: str = "") -> str:
        return f"""
INSTALL_DIR="{self.root}"
TARGET_VERSION=v2.0.254
need_root() {{ :; }}
require_cmds() {{ :; }}
resolve_host_arch() {{ HOST_ARCH=amd64; }}
{setup}
{command}
"""

    def called(self) -> list[str]:
        return self.calls.read_text(encoding="utf-8").splitlines() if self.calls.exists() else []

    def assert_unchanged(self):
        found = {str(p.relative_to(self.root)): p.read_text(encoding="utf-8")
                 for p in self.root.rglob("*") if p.is_file()}
        self.assertEqual(found, self.files)
        self.assertEqual(self.called(), [])

    def answer(self, command: str, prompt: str, reply: str) -> tuple[int, str]:
        """Run like `curl | bash` in a terminal: stdin is the script, /dev/tty is a pty."""
        script = self.tmp / "script.sh"
        script.write_text(DEFINITIONS + "\n" + self.body(command), encoding="utf-8")
        pid, master = pty.fork()
        if pid == 0:
            try:
                os.dup2(os.open(script, os.O_RDONLY), 0)
                os.execvpe("bash", ["bash", "-s"], {**os.environ, **self.env})
            finally:
                os._exit(127)
        out, sent, deadline = b"", False, time.monotonic() + 15
        try:
            while time.monotonic() < deadline:
                if not select.select([master], [], [], 0.2)[0]:
                    continue
                try:
                    chunk = os.read(master, 4096)
                except OSError:
                    break
                if not chunk:
                    break
                out += chunk
                if not sent and prompt.encode() in out:
                    os.write(master, f"{reply}\n".encode())
                    sent = True
            else:
                os.kill(pid, signal.SIGKILL)
                self.fail(f"installer did not finish: {out.decode(errors='replace')}")
        finally:
            os.close(master)
            status = os.waitpid(pid, 0)[1]
        self.assertTrue(sent, out.decode(errors="replace"))
        return os.waitstatus_to_exitcode(status), out.decode(errors="replace")

    def test_sqlite_upgrade_without_a_terminal_prints_both_steps_and_changes_nothing(self):
        env_text = self.files[".env"]
        pin = "VM2API_LEGACY_SQLITE_PIN=v1.5.160\n"
        cases = (
            ("no pin", "", "TARGET_VERSION=v2.0.254"),
            ("saved pin", pin, "TARGET_VERSION="),
            ("saved pin and --version", pin, "TARGET_VERSION=v2.0.262"),
        )
        for label, extra, version in cases:
            with self.subTest(label):
                self.calls.unlink(missing_ok=True)
                self.files[".env"] = env_text + extra
                (self.root / ".env").write_text(self.files[".env"], encoding="utf-8")
                setup = f"{version}\nlatest_release_tag() {{ echo v2.0.262; }}"
                res = run_defs(self.body("cmd_upgrade", setup), self.env, no_tty=True)
                out = res.stdout + res.stderr
                self.assertEqual(res.returncode, 1, out)
                self.assertIn("当前为非交互模式，已安全中止", out)
                self.assertIn("sudo bash -s -- upgrade --migrate-pg --version v2.0.251", out)
                self.assertRegex(out, r"完成后再执行: curl .*/install\.sh \| sudo bash -s -- upgrade\n")
                self.assertIn("sudo bash -s -- upgrade --keep-sqlite", out)
                self.assertEqual("之前选择过保持 SQLite" in out, bool(extra), out)
                self.assert_unchanged()

    def test_uninstall_without_a_terminal_or_yes_is_refused_before_docker(self):
        res = run_defs(self.body("cmd_uninstall"), self.env, no_tty=True)
        out = res.stdout + res.stderr
        self.assertEqual(res.returncode, 1, out)
        self.assertIn("--yes", out)
        self.assert_unchanged()

    def test_uninstall_with_yes_runs_without_a_terminal(self):
        res = run_defs(self.body("cmd_uninstall", "ASSUME_YES=1"), self.env, no_tty=True)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("docker compose down", self.called())

    def test_uninstall_in_a_terminal_asks_and_follows_the_answer(self):
        for reply, removed in (("n", False), ("y", True)):
            with self.subTest(reply=reply):
                self.calls.unlink(missing_ok=True)
                code, out = self.answer("cmd_uninstall", "继续? [y/N]", reply)
                self.assertEqual(code, 0, out)
                self.assertEqual("docker compose down" in self.called(), removed, self.called())

    def test_sqlite_upgrade_in_a_terminal_still_shows_the_menu(self):
        code, out = self.answer("cmd_upgrade", "请输入选项 [1/2]", "9")
        self.assertEqual(code, 1, out)
        self.assertIn("无效选项: 9", out)
        self.assert_unchanged()


if __name__ == "__main__":
    unittest.main()
