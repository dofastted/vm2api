"""Run with: python3 -m unittest discover -s test/deploy -v."""

import ast
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


INSTALLER = Path(__file__).resolve().parents[2] / "deploy" / "install.sh"
# Load definitions without running the installer's command dispatch.
DEFINITIONS, DISPATCH, _ = INSTALLER.read_text().partition('\nCOMMAND="install"\n')
if not DISPATCH:
    raise RuntimeError("Installer command dispatch marker not found")


def run_installer(command, response=None, extra_env=None, mock=None):
    env = os.environ.copy()
    env["MOCK_RESPONSE"] = json.dumps(response)
    env.update(extra_env or {})
    script = DEFINITIONS + '\ncurl() { printf "%s" "$MOCK_RESPONSE"; }\n'
    if mock:
        script += mock + "\n"
    return subprocess.run(
        ["bash", "-c", script + command],
        env=env, capture_output=True, text=True, timeout=10,
    )


class ScheduleTests(unittest.TestCase):
    install_mock = r'''
need_root() { :; }
require_cmds() { :; }
resolve_host_arch() { HOST_ARCH="${TEST_ARCH:-amd64}"; }
fetch_release_files() { :; }
ensure_env() { :; }
env_set() { :; }
prepare_arch_env() { :; }
prepare_arm64_host() { :; }
start_stack() { :; }
sync_wrap_cli() { :; }
print_login_banner() { :; }
print_changelog_slice() { :; }
release_notes() { :; }
local_version() { echo 0.0.0; }
install_mode() { echo image; }
TARGET_VERSION=v1.0.0
'''

    def test_empty_install_and_upgrade_fail_if_default_crag_download_fails(self):
        for command in ("cmd_install", "cmd_upgrade"):
            for container in (False, True):
                with self.subTest(command=command, container=container), tempfile.TemporaryDirectory() as tmp:
                    (Path(tmp) / "docker-compose.yml").write_text("services: {}\n")
                    mock = self.install_mock + r'''
docker() {
  if [ "$1" = inspect ]; then echo "$CONTAINER"; return; fi
  if [ "$1" = exec ] && [ "$3" = node ]; then
    echo 'CRAG supplier download failed' >&2
    return 22
  fi
  return 1
}
node() { echo 'CRAG supplier download failed' >&2; return 22; }
'''
                    result = run_installer(
                        'INSTALL_DIR="$TEST_ROOT"; ' + command,
                        mock=mock,
                        extra_env={"TEST_ROOT": tmp, "CONTAINER": str(container).lower()},
                    )
                    self.assertEqual(result.returncode, 1, result.stderr)
                    self.assertIn("CRAG supplier download failed", result.stderr)
                    self.assertNotIn("安装完成", result.stdout)
                    self.assertNotIn("已更新到", result.stdout)
                    self.assertFalse((Path(tmp) / "share").exists())

    def test_default_crag_download_respects_no_start_no_sync_and_arm64(self):
        for command in ("cmd_install", "cmd_upgrade"):
            for setup in ("NO_START=1", "SYNC_WRAP=0", "TEST_ARCH=arm64"):
                with self.subTest(command=command, setup=setup), tempfile.TemporaryDirectory() as tmp:
                    (Path(tmp) / "docker-compose.yml").write_text("services: {}\n")
                    result = run_installer(
                        'INSTALL_DIR="$TEST_ROOT"; ' + setup + '; ' + command,
                        mock=self.install_mock + '\ndocker() { exit 99; }; node() { exit 99; }',
                        extra_env={"TEST_ROOT": tmp},
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertFalse((Path(tmp) / "share").exists())

    def test_crag_update_rejects_no_start_before_any_mutation(self):
        result = run_installer(
            'NO_START=1; cmd_update_crag',
            mock='need_root() { :; }; node() { exit 99; }; docker() { exit 99; }',
        )
        self.assertEqual(result.returncode, 1, result.stderr)

    def test_inline_python_supports_python_38_grammar(self):
        snippets = re.findall(r"python3 -c '([^']*)'", DEFINITIONS)
        self.assertTrue(snippets)
        for i, code in enumerate(snippets, 1):
            with self.subTest(snippet=i):
                ast.parse(code, feature_version=(3, 8))

    def test_hold_and_resume_responses(self):
        for function, data, message in (
            ("pause_schedulable_slots", {"paused": 2, "inflight": 1},
             "schedule hold: paused=2 inflight=1"),
            ("resume_schedulable_slots", {"restored": 2},
             "schedule resume: restored=2"),
            ("pause_schedulable_slots", {},
             "schedule hold: paused=0 inflight=0"),
            ("resume_schedulable_slots", {"restored": None},
             "schedule resume: restored=0"),
        ):
            for ok in (True, False):
                with self.subTest(function=function, data=data, ok=ok):
                    result = run_installer(
                        function + " test-key 16801", {"ok": ok, "data": data}
                    )
                    self.assertEqual(result.returncode, 0 if ok else 1, result.stderr)
                    self.assertIn(message, result.stdout)

    def test_http_failure_is_propagated(self):
        for function in ("pause_schedulable_slots", "resume_schedulable_slots"):
            with self.subTest(function=function):
                result = run_installer(
                    function + " test-key 16801", mock="curl() { return 22; }"
                )
                self.assertEqual(result.returncode, 1, result.stderr)

    def test_sync_sequence_and_recovery(self):
        mock = r'''
read_env_key() {
  case "$1" in
    VM2API_API_KEY) echo test-key ;;
    PORT) echo 16801 ;;
  esac
}
curl() {
  local args="$*" step
  case "$args" in
    */schedule/hold*)
      step=hold
      printf '%s' '{"ok":true,"data":{"paused":2,"inflight":0}}'
      ;;
    */schedule/resume*)
      step=resume
      printf '%s' '{"ok":true,"data":{"restored":2}}'
      ;;
    *'"restart":false'*)
      step=check
      printf '%s' '{"ok":true,"data":{"total":2,"changed_count":2,"failed_count":0}}'
      ;;
    *'"restart":true'*)
      step=sync
      if [ "$FAIL_SYNC" = 1 ]; then
        echo "$step" >> "$TRACE"
        return 22
      fi
      printf '%s' '{"ok":true,"data":{"total":2,"ok_count":2,"failed_count":0}}'
      ;;
    *) return 22 ;;
  esac
  echo "$step" >> "$TRACE"
}
'''
        for fail in (False, True):
            with self.subTest(fail_sync=fail), tempfile.TemporaryDirectory() as tmp:
                trace = Path(tmp) / "trace"
                result = run_installer(
                    "sync_wrap_cli", mock=mock,
                    extra_env={"TRACE": str(trace), "FAIL_SYNC": str(int(fail))},
                )
                self.assertEqual(result.returncode, int(fail), result.stderr)
                self.assertEqual(trace.read_text().splitlines(),
                                 ["check", "hold", "sync", "resume"])
                self.assertIn("schedule resume: restored=2", result.stdout)
                if not fail:
                    self.assertIn("wrap-cli/sync: 2/2, failed=0", result.stdout)

    def test_fetch_release_files_preserves_existing_local_compose_and_refreshes_kvm_images(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            local_compose = root / "docker-compose.local.yml"
            local_compose.write_text("# custom ph24 overrides\nservices: {}\n")
            mock = r'''
fetch_file() {
  local tag="$1" rel="$2" dest="$3"
  printf 'upstream %s %s\n' "$tag" "$rel" > "$dest"
}
'''
            res = run_installer(
                'INSTALL_DIR="$TEST_ROOT"; HOST_ARCH=amd64; fetch_release_files v1.4.277',
                mock=mock,
                extra_env={"TEST_ROOT": str(root)},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(local_compose.read_text(), "# custom ph24 overrides\nservices: {}\n")
            self.assertTrue((root / "docker-compose.local.yml.upstream").exists())

        with tempfile.TemporaryDirectory() as tmp:
            trace = Path(tmp) / "docker-trace"
            mock = r'''
docker() {
  case "$1" in
    ps) printf 'kin-31\nkin-32\n' ;;
    inspect) printf 'ghcr.io/dofastted/kin-kvm-debian:13\n' ;;
    pull) printf 'pull %s\n' "$2" >> "$TRACE" ;;
  esac
}
'''
            res = run_installer(
                "HOST_ARCH=amd64; refresh_kvm_runner_images",
                mock=mock,
                extra_env={"TRACE": str(trace)},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(trace.read_text().splitlines(), ["pull ghcr.io/dofastted/kin-kvm-debian:13"])

    def test_fleet_reconcile_subcommand_forwards_flags_and_guards_dry_run_pull(self):
        with tempfile.TemporaryDirectory() as tmp:
            trace = Path(tmp) / "exec-trace"
            mock = r'''
need_root() { :; }
resolve_host_arch() { HOST_ARCH=amd64; }
docker() {
  case "$1" in
    ps) printf 'kin-31\n' ;;
    inspect)
      if [ "$2" = "--format" ] && [ "$3" = "{{.State.Running}}" ]; then
        printf 'true\n'
      else
        printf 'ghcr.io/dofastted/kin-kvm-debian:13\n'
      fi
      ;;
    pull) printf 'pull %s\n' "$2" >> "$TRACE" ;;
    exec) shift; printf 'exec %s\n' "$*" >> "$TRACE" ;;
  esac
}
'''
            res_dry = run_installer(
                "RECONCILE_DRY_RUN=1; cmd_fleet_reconcile",
                mock=mock,
                extra_env={"TRACE": str(trace)},
            )
            self.assertEqual(res_dry.returncode, 0, res_dry.stderr)
            self.assertEqual(
                trace.read_text().splitlines(),
                ["exec vm2api node /opt/vm2api/scripts/fleet-services.mjs /opt/vm2api --reconcile --dry-run"],
            )

            trace.unlink()
            res_apply = run_installer(
                'RECONCILE_DRY_RUN=0; RECONCILE_PULL_CRAG=1; RECONCILE_RECREATE_OUTDATED=1; CRAG_TARGET_VERSION=payload-2026.11.28-crag-3.1.31; RECONCILE_COMPONENTS=crag; cmd_fleet_reconcile',
                mock=mock,
                extra_env={"TRACE": str(trace)},
            )
            self.assertEqual(res_apply.returncode, 0, res_apply.stderr)
            self.assertEqual(
                trace.read_text().splitlines(),
                [
                    "pull ghcr.io/dofastted/kin-kvm-debian:13",
                    "exec vm2api node /opt/vm2api/scripts/fleet-services.mjs /opt/vm2api --reconcile --pull-crag --recreate-outdated --crag-tag=payload-2026.11.28-crag-3.1.31 --components=crag",
                ],
            )


if __name__ == "__main__":
    unittest.main()
