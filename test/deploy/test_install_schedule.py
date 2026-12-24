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
DEFINITIONS, DISPATCH, TAIL = INSTALLER.read_text().partition('\nCOMMAND="install"\n')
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
        ["bash", "-s"],
        input=script + command,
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
run_upgrade_vm_maintain() { :; }
print_login_banner() { :; }
print_changelog_slice() { :; }
release_notes() { :; }
local_version() { echo 0.0.0; }
install_mode() { echo image; }
TARGET_VERSION=v1.0.0
'''

    def test_empty_install_and_upgrade_fail_if_default_crag_download_fails(self):
        for command in ("cmd_install", "cmd_upgrade"):
            # "node": a running image with the .mjs helper; "cli": one with the subcommands.
            for container, has_cli in ((False, "0"), (True, "0"), (True, "1")):
                with self.subTest(command=command, container=container, has_cli=has_cli), tempfile.TemporaryDirectory() as tmp:
                    (Path(tmp) / "docker-compose.yml").write_text("services: {}\n")
                    mock = self.install_mock + r'''
docker() {
  if [ "$1" = inspect ]; then echo "$CONTAINER"; return; fi
  if [ "$1" = exec ]; then
    case "$3" in
      sh) [ "$HAS_CLI" = 1 ]; return ;;
      test) [[ "$5" == */update-crag.mjs ]]; return ;;
      node|*/kin-gateway) echo 'CRAG supplier download failed' >&2; return 22 ;;
    esac
  fi
  return 1
}
compose() { return 1; }
node() { echo 'host node must not run' >&2; }
'''
                    result = run_installer(
                        'INSTALL_DIR="$TEST_ROOT"; ' + command,
                        mock=mock,
                        extra_env={"TEST_ROOT": tmp, "CONTAINER": str(container).lower(), "HAS_CLI": has_cli},
                    )
                    self.assertEqual(result.returncode, 1, result.stderr)
                    # A stopped control plane cannot update CRAG; the host has no fallback.
                    self.assertIn(
                        "CRAG supplier download failed" if container else "crag-update 无法离线执行", result.stderr
                    )
                    self.assertNotIn("host node must not run", result.stderr)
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
                        function + " test-key http://127.0.0.1:16801", {"ok": ok, "data": data}
                    )
                    self.assertEqual(result.returncode, 0 if ok else 1, result.stderr)
                    self.assertIn(message, result.stdout)

    def test_http_failure_is_propagated(self):
        for function in ("pause_schedulable_slots", "resume_schedulable_slots"):
            with self.subTest(function=function):
                result = run_installer(
                    function + " test-key http://127.0.0.1:16801", mock="curl() { return 22; }"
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
            self.assertTrue((root / "store").is_dir())

    def test_fetch_release_files_asks_a_new_release_only_for_files_it_ships(self):
        repo = Path(__file__).resolve().parents[2]
        mock = r'''
fetch_file() {
  local tag="$1" rel="$2" dest="$3"
  printf '%s\n' "$rel" >> "$TEST_ROOT/requested"
  : > "$dest"
}
'''
        for arch in ("amd64", "arm64"):
            with self.subTest(arch=arch), tempfile.TemporaryDirectory() as tmp:
                res = run_installer(
                    f'INSTALL_DIR="$TEST_ROOT"; HOST_ARCH={arch}; fetch_release_files v2.0.254',
                    mock=mock,
                    extra_env={"TEST_ROOT": tmp},
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                requested = (Path(tmp) / "requested").read_text().split()
                self.assertIn("deploy/install.sh", requested)
                # Nothing on the host runs Node, so the .mjs downloader is not shipped to it.
                self.assertNotIn("scripts/fetch-payload.mjs", requested)
                self.assertEqual([], [rel for rel in requested if not (repo / rel).is_file()])

    def test_fetch_release_files_backs_up_changed_compose_and_skips_unchanged(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            compose_file = root / "docker-compose.yml"
            compose_file.write_text("# operator customized mount\nservices: {}\n")
            mock = r'''
fetch_file() {
  local tag="$1" rel="$2" dest="$3"
  printf 'upstream %s %s\n' "$tag" "$rel" > "$dest"
}
'''
            res = run_installer(
                'INSTALL_DIR="$TEST_ROOT"; HOST_ARCH=amd64; fetch_release_files v1.5.104',
                mock=mock,
                extra_env={"TEST_ROOT": str(root)},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(compose_file.read_text(), "upstream v1.5.104 docker-compose.yml\n")
            self.assertEqual(
                (root / "docker-compose.yml.bak").read_text(),
                "# operator customized mount\nservices: {}\n",
            )
            self.assertIn("docker-compose.yml.bak", res.stdout)
            self.assertIn("docker-compose.override.yml", res.stdout)

            # Re-running with identical upstream content should not overwrite .bak or warn.
            (root / "docker-compose.yml.bak").unlink()
            res_same = run_installer(
                'INSTALL_DIR="$TEST_ROOT"; HOST_ARCH=amd64; fetch_release_files v1.5.104',
                mock=mock,
                extra_env={"TEST_ROOT": str(root)},
            )
            self.assertEqual(res_same.returncode, 0, res_same.stderr)
            self.assertFalse((root / "docker-compose.yml.bak").exists())
            self.assertFalse((root / "docker-compose.yml.upstream").exists())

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
        for has_cli, command in (
            ("0", "node /opt/vm2api/legacy/scripts/fleet-services.mjs"),
            ("1", "/opt/vm2api/image-bin/kin-gateway fleet-services"),
        ):
            with self.subTest(has_cli=has_cli):
                self.check_fleet_reconcile(has_cli, command)

    def check_fleet_reconcile(self, has_cli, command):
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
    exec)
      shift
      if [ "$2" = sh ]; then [ "$HAS_CLI" = 1 ]; return; fi
      if [ "$2" = "test" ] && [ "$3" = "-f" ]; then return 0; fi
      printf 'exec %s\n' "$*" >> "$TRACE"
      ;;
  esac
}
'''
            res_dry = run_installer(
                "RECONCILE_DRY_RUN=1; cmd_fleet_reconcile",
                mock=mock,
                extra_env={"TRACE": str(trace), "HAS_CLI": has_cli},
            )
            self.assertEqual(res_dry.returncode, 0, res_dry.stderr)
            self.assertEqual(
                trace.read_text().splitlines(),
                [f"exec vm2api {command} /opt/vm2api --reconcile --dry-run"],
            )

            trace.unlink()
            res_apply = run_installer(
                'RECONCILE_DRY_RUN=0; RECONCILE_PULL_CRAG=1; RECONCILE_RECREATE_OUTDATED=1; CRAG_TARGET_VERSION=payload-2026.11.28-crag-3.1.31; RECONCILE_COMPONENTS=crag; cmd_fleet_reconcile',
                mock=mock,
                extra_env={"TRACE": str(trace), "HAS_CLI": has_cli},
            )
            self.assertEqual(res_apply.returncode, 0, res_apply.stderr)
            self.assertEqual(
                trace.read_text().splitlines(),
                [
                    "pull ghcr.io/dofastted/kin-kvm-debian:13",
                    f"exec vm2api {command} /opt/vm2api --reconcile --pull-crag --recreate-outdated --crag-tag=payload-2026.11.28-crag-3.1.31 --components=crag",
                ],
            )


class GatewayCliMarkerTests(unittest.TestCase):
    def test_scripts_probe_for_a_string_the_gateway_reads(self):
        repo = INSTALLER.parents[1]
        source = (repo / "crates/gateway/gateway-bin/src/cli_ops/update_crag.rs").read_text()
        for script in ("deploy/install.sh", "scripts/panel-upgrade.sh"):
            with self.subTest(script=script):
                marker = re.search(r"grep -qaF (\w+)", (repo / script).read_text()).group(1)
                self.assertIn(f'"{marker}"', source)


class NodePreflightTests(unittest.TestCase):
    """The target image is asked about old Node settings before the old container is replaced."""

    # PREFLIGHT_EXIT stands for what `compose run` returns: 78 is kin-gateway's refusal.
    # Keeps the real start_stack: the check sits between its pull and its up.
    mock = ScheduleTests.install_mock.replace("start_stack() { :; }\n", "") + r'''
prepare_crag_host() { :; }
prepare_docker_crag_apparmor() { :; }
prepare_gemini_host() { :; }
update_default_crag() { :; }
need_local_pg() { return 1; }
need_local_redis() { return 1; }
need_local_redis_state() { return 1; }
resolve_local_db_ports() { :; }
wait_health() { :; }
verify_db_runtime() { :; }
refresh_slot_services() { :; }
print_login_banner() { :; }
env_get() { case "$1" in VM2API_IMAGE_TAG) cat "$INSTALL_DIR/tag" ;; esac; }
env_set() { [ "$1" != VM2API_IMAGE_TAG ] || printf '%s' "$2" >"$INSTALL_DIR/tag"; }
image_tag_for() { echo "$1"; }
compose() {
  echo "compose $1 tag=$(cat "$INSTALL_DIR/tag")" >>"$INSTALL_DIR/calls"
  if [ "$1" = run ]; then return "$PREFLIGHT_EXIT"; fi
}
'''

    def upgrade(self, preflight_exit):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docker-compose.yml").write_text("services: {}\n")
            (root / "tag").write_text("v0.9.0")
            result = run_installer(
                "cmd_upgrade",
                extra_env={"TEST_INSTALL_DIR": tmp, "PREFLIGHT_EXIT": str(preflight_exit)},
                mock=self.mock + 'INSTALL_DIR="$TEST_INSTALL_DIR"\n',
            )
            calls = (root / "calls").read_text().splitlines()
            return result, calls, (root / "tag").read_text()

    def test_refusal_stops_before_up_and_restores_the_image_tag(self):
        result, calls, tag = self.upgrade(78)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls, ["compose pull tag=v1.0.0", "compose run tag=v1.0.0"])
        self.assertEqual(tag, "v0.9.0")

    def test_a_passing_or_failing_check_does_not_block(self):
        for code in (0, 1):
            with self.subTest(code=code):
                result, calls, tag = self.upgrade(code)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual([c.split()[1] for c in calls], ["pull", "run", "up"])
                self.assertEqual(tag, "v1.0.0")

    def test_every_script_runs_the_same_check(self):
        repo = INSTALLER.parents[1]
        scripts = ("deploy/install.sh", "scripts/panel-upgrade.sh", "deploy/bluegreen/bg-deploy.sh")
        checks = {re.search(r"^NODE_PREFLIGHT=(.+)$", (repo / s).read_text(), re.M).group(1) for s in scripts}
        self.assertEqual(len(checks), 1, checks)
        subcommand = re.search(r"kin-gateway ([a-z-]+)'", checks.pop()).group(1)
        dispatch = (repo / "crates/gateway/gateway-bin/src/cli_ops/mod.rs").read_text()
        self.assertIn(f'"{subcommand}" =>', dispatch)


class ControlContainerTests(unittest.TestCase):
    """Blue/green (`vm2api-<color>`) or VM2API_CONTAINER_NAME: no container is called `vm2api`."""

    mock = r'''
need_root() { :; }
resolve_host_arch() { HOST_ARCH=amd64; }
refresh_kvm_runner_images() { :; }
docker() {
  local cmd="$1"; shift
  case "$cmd" in
    inspect)
      [ "${@: -1}" = "$TARGET" ] || return 1
      echo true ;;
    exec)
      while [ "$1" = -e ]; do shift 2; done
      [ "$1" = "$TARGET" ] || { echo "No such container: $1" >&2; return 1; }
      [ "$2" != sh ] || return 0
      printf '%s\n' "$*" >> "$TRACE"
      [ "$2" != cat ] || printf '{"claude_version":"9.9.9"}\n' ;;
  esac
}
'''

    def test_every_control_plane_exec_targets_the_running_container(self):
        green = {"bluegreen/active": "green\n", "bluegreen/container": "vm2api-green\n"}
        custom = {".env": "VM2API_CONTAINER_NAME=vm2api-main\n"}
        for target, files in (("vm2api-green", green), ("vm2api-main", custom)):
            cli = f"{target} /opt/vm2api/image-bin/kin-gateway"
            for function, expected in (
                ("cmd_update_crag", f"{cli} update-crag /opt/vm2api "),
                ("refresh_slot_services", f"{cli} fleet-services"),
                ("cmd_fleet_reconcile", f"{cli} fleet-services /opt/vm2api --reconcile"),
                ("sync_crag_protocol_spec", f"{target} cat /opt/vm2api/image-config/claude-code-spec.json"),
            ):
                with self.subTest(target=target, function=function), tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    for name, text in files.items():
                        (root / name).parent.mkdir(exist_ok=True)
                        (root / name).write_text(text)
                    trace = root / "trace"
                    result = run_installer(
                        f'INSTALL_DIR="$TEST_ROOT"; HOST_ARCH=amd64; {function}',
                        mock=self.mock,
                        extra_env={"TEST_ROOT": tmp, "TRACE": str(trace), "TARGET": target,
                                   "BG_STATE_DIR": "", "VM2API_CONTAINER_NAME": ""},
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    calls = trace.read_text().splitlines()
                    self.assertTrue(any(c.startswith(expected) for c in calls), calls)


class StoppedControlPlaneTests(unittest.TestCase):
    """No host Node: with the control plane stopped, only the image can do the work."""

    # The real `compose run` attaches stdin, which under `curl | bash` is the script itself.
    mock = r'''
need_root() { :; }
resolve_host_arch() { HOST_ARCH=amd64; }
compose() {
  cat >/dev/null
  printf 'compose %s\n' "$*" >> "$TRACE"
  case "$*" in
    *"--entrypoint sh "*) [ "$HAS_CLI" = 1 ] ;;
    *--check) return 1 ;;
  esac
}
docker() {
  if [ "$1" = inspect ]; then echo false; return; fi
  exit 99
}
node() { printf 'node %s\n' "$*" >> "$TRACE"; }
'''

    def run_stopped(self, command, **env):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "scripts").mkdir()
            (root / "deploy").mkdir()
            # Left over from an older release; must not be run.
            (root / "scripts" / "fetch-payload.mjs").write_text("// stub\n")
            (root / "scripts" / "update-crag.mjs").write_text("// stub\n")
            (root / "deploy" / "payload.json").write_text("{}\n")
            (root / "docker-compose.yml").write_text("services: {}\n")
            trace = root / "trace"
            result = run_installer(
                f'INSTALL_DIR="$TEST_ROOT"; HOST_ARCH=amd64; {command}\necho script-still-running\n',
                mock=self.mock,
                extra_env={"TEST_ROOT": tmp, "TRACE": str(trace), "HAS_CLI": "1", **env},
            )
            return result, trace.read_text().splitlines() if trace.exists() else []

    def test_crag_os_sync_runs_the_image_subcommand(self):
        result, calls = self.run_stopped(
            "cmd_sync_crag_os", VM2API_PAYLOAD_BASE_URL="http://mirror.test"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("script-still-running", result.stdout)
        sync = (
            "compose run --rm --no-deps -T -e VM2API_PAYLOAD_BASE_URL=http://mirror.test"
            " --entrypoint /opt/vm2api/image-bin/kin-gateway vm2api crag-os-sync"
            " --dest=/opt/vm2api --manifest=/opt/vm2api/deploy/payload.json --if-pinned"
        )
        self.assertTrue(calls[0].startswith("compose run --rm --no-deps -T --entrypoint sh vm2api -c "), calls)
        self.assertEqual([c for c in calls if " crag-os-sync " in c], [f"{sync} --check", sync])
        self.assertEqual([c for c in calls if c.startswith("node ")], [])

    def test_crag_os_sync_fails_when_the_image_cannot_do_it(self):
        result, calls = self.run_stopped("cmd_sync_crag_os", HAS_CLI="0")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("crag-os-sync", result.stderr)
        self.assertEqual([c for c in calls if c.startswith("node ")], [])

    def test_crag_update_needs_a_running_control_plane(self):
        result, calls = self.run_stopped("cmd_update_crag")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("控制面容器 vm2api 未运行", result.stderr)
        self.assertEqual(calls, [])


class VmMaintainTests(unittest.TestCase):
    def run_cli(self, cli_args, *, mock="", extra_env=None):
        env = os.environ.copy()
        env.update(extra_env or {})
        script = DEFINITIONS + "\n" + mock + '\nset -- ' + " ".join(f'"{a}"' for a in cli_args) + "\n" + DISPATCH + TAIL
        return subprocess.run(
            ["bash", "-s"],
            input=script,
            env=env,
            capture_output=True,
            text=True,
            timeout=10,
        )

    def test_vm_maintain_cli_dispatch_defaults_dry_run_and_forwards_all_flags(self):
        for has_cli, command in (
            ("0", "node /opt/vm2api/legacy/scripts/vm-maintain.mjs"),
            ("1", "/opt/vm2api/image-bin/kin-gateway vm-maintain"),
        ):
            with self.subTest(has_cli=has_cli):
                self.check_vm_maintain_dispatch(has_cli, command)

    def check_vm_maintain_dispatch(self, has_cli, command):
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
    exec)
      shift
      if [ "$2" = sh ]; then [ "$HAS_CLI" = 1 ]; return; fi
      if [ "$2" = "test" ] && [ "$3" = "-f" ]; then
        return 0
      fi
      printf 'exec %s\n' "$*" >> "$TRACE"
      if [[ "$*" == *"--json"* ]]; then
        printf '{"ok":true,"mode":"dry-run"}\n'
      fi
      ;;
  esac
}
'''
            res_dry = self.run_cli(
                [
                    "vm-maintain",
                    "--ids=vm-01,vm-02",
                    "--components=disk,config",
                    "--concurrency",
                    "3",
                    "--disk-warn-pct=85",
                    "--no-resize",
                    "--recreate-outdated",
                    "--pull-crag",
                    "--crag-tag=payload-2026.11.30-crag-4.0.1",
                    "--strict",
                    "--json",
                ],
                mock=mock,
                extra_env={"TRACE": str(trace), "HAS_CLI": has_cli},
            )
            self.assertEqual(res_dry.returncode, 0, res_dry.stderr)
            self.assertEqual(json.loads(res_dry.stdout), {"ok": True, "mode": "dry-run"})
            self.assertEqual(
                trace.read_text().splitlines(),
                [
                    f"exec vm2api {command} /opt/vm2api --dry-run --json --ids=vm-01,vm-02 --components=disk,config --concurrency=3 --disk-warn-pct=85 --no-resize --recreate-outdated --pull-crag --crag-tag=payload-2026.11.30-crag-4.0.1 --strict",
                ],
            )

            trace.unlink()
            res_apply = self.run_cli(
                ["maintain", "--apply", "--concurrency=4"],
                mock=mock,
                extra_env={"TRACE": str(trace), "HAS_CLI": has_cli},
            )
            self.assertEqual(res_apply.returncode, 0, res_apply.stderr)
            self.assertEqual(
                trace.read_text().splitlines(),
                [
                    "pull ghcr.io/dofastted/kin-kvm-debian:13",
                    f"exec vm2api {command} /opt/vm2api --apply --concurrency=4",
                ],
            )

    def test_vm_maintain_strict_exit_2_and_flag_validation(self):
        mock = r'''
need_root() { :; }
resolve_host_arch() { HOST_ARCH=amd64; }
docker() {
  case "$1" in
    inspect) printf 'true\n' ;;
    exec)
      shift
      if [ "$2" = "test" ] && [ "$3" = "-f" ]; then return 0; fi
      return 2
      ;;
  esac
}
'''
        res_strict = self.run_cli(["vm-maintain", "--strict"], mock=mock)
        self.assertEqual(res_strict.returncode, 2, res_strict.stderr)

        for bad_args in (
            ["vm-maintain", "--dry-run", "--apply"],
            ["vm-maintain", "--concurrency", "9"],
            ["vm-maintain", "--disk-warn-pct", "30"],
        ):
            with self.subTest(bad_args=bad_args):
                res_bad = self.run_cli(bad_args, mock=mock)
                self.assertEqual(res_bad.returncode, 64, res_bad.stderr)

    # inspect answers "running" per container name; only CLI_HOLDER carries the subcommands.
    stopped_mock = r'''
need_root() { :; }
resolve_host_arch() { HOST_ARCH=amd64; }
refresh_kvm_runner_images() { echo refresh >> "$TRACE"; }
compose() {
  printf 'compose %s\n' "$*" >> "$TRACE"
  case "$*" in
    *"--entrypoint sh "*) [ "$HAS_CLI" = 1 ] ;;
  esac
}
docker() {
  case "$1" in
    inspect) if [ "${@: -1}" = "$RUNNING" ]; then echo true; else echo false; fi ;;
    exec)
      shift
      if [ "$2" = sh ]; then [ "$HAS_CLI" = 1 ]; return; fi
      if [ "$2" = test ]; then return 0; fi
      printf 'exec %s\n' "$*" >> "$TRACE"
      ;;
    *) exit 99 ;;
  esac
}
node() { printf 'node %s\n' "$*" >> "$TRACE"; }
'''

    def run_stopped(self, root, args, **env):
        trace = root / "trace"
        trace.unlink(missing_ok=True)
        base = {"TRACE": str(trace), "HAS_CLI": "1", "RUNNING": "none"}
        base.update(env)
        result = self.run_cli(
            ["vm-maintain", "--dir", str(root), *args], mock=self.stopped_mock, extra_env=base
        )
        return result, trace.read_text().splitlines() if trace.exists() else []

    def test_vm_maintain_never_goes_offline_by_itself(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "app"
            (root / "scripts").mkdir(parents=True)
            (root / "scripts" / "vm-maintain.mjs").write_text("// stub\n")
            (root / "docker-compose.yml").write_text("services: {}\n")
            for args in ([], ["--apply"]):
                with self.subTest(args=args):
                    result, calls = self.run_stopped(root, args)
                    self.assertEqual(result.returncode, 1, result.stderr)
                    self.assertIn("--offline", result.stderr)
                    self.assertEqual(calls, [])

    def test_vm_maintain_explicit_offline_with_stopped_control_plane(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "app"
            (root / "scripts").mkdir(parents=True)
            (root / "scripts" / "vm-maintain.mjs").write_text("// stub\n")
            (root / "docker-compose.yml").write_text("services: {}\n")

            result, calls = self.run_stopped(root, ["--offline"])
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                calls[-1],
                "compose run --rm --no-deps -T --entrypoint /opt/vm2api/image-bin/kin-gateway"
                " vm2api vm-maintain /opt/vm2api --dry-run --offline",
            )

            # An image without the subcommand has no offline tool: the host never runs Node.
            result, calls = self.run_stopped(root, ["--offline"], HAS_CLI="0")
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual([c for c in calls if c.startswith("node ")], [])

    def test_vm_maintain_uses_the_active_blue_green_container(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "app"
            (root / "bluegreen").mkdir(parents=True)
            (root / "bluegreen" / "active").write_text("green\n")
            (root / "bluegreen" / "container").write_text("vm2api-green\n")

            for args in ([], ["--apply"]):
                with self.subTest(args=args):
                    result, calls = self.run_stopped(root, args, RUNNING="vm2api-green")
                    self.assertEqual(result.returncode, 0, result.stderr)
                    mode = "--apply" if args else "--dry-run"
                    self.assertEqual(
                        calls[-1],
                        "exec vm2api-green /opt/vm2api/image-bin/kin-gateway"
                        f" vm-maintain /opt/vm2api {mode}",
                    )

            result, calls = self.run_stopped(
                root, ["--offline", "--apply"], RUNNING="vm2api-green"
            )
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual(calls, [])

    def test_upgrade_runs_vm_maintain_and_respects_guards(self):
        base_mock = r'''
need_root() { :; }
require_cmds() { :; }
resolve_host_arch() { HOST_ARCH=amd64; }
fetch_release_files() { :; }
prepare_arch_env() { :; }
prepare_arm64_host() { :; }
prepare_gemini_host() { :; }
update_default_crag() { :; }
sync_wrap_cli() { :; }
print_login_banner() { :; }
print_changelog_slice() { :; }
release_notes() { :; }
local_version() { echo 1.4.303; }
install_mode() { echo image; }
start_stack() { echo "start_stack" >> "$TRACE"; }
cmd_db_migrate() { echo "db_migrate $*" >> "$TRACE"; }
TARGET_VERSION=v1.4.304
'''
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "app"
            root.mkdir()
            (root / "docker-compose.yml").write_text("services: {}\n")
            (root / ".env.example").write_text("PORT=8787\n")
            (root / "data").mkdir()
            (root / "data" / "kin.db").write_text("sqlite")
            trace = Path(tmp) / "trace"

            # 1. --no-start skips maintenance without calling docker
            res_no_start = run_installer(
                f'INSTALL_DIR="{root}"; NO_START=1; cmd_upgrade',
                mock=base_mock + '\ndocker() { exit 99; }',
                extra_env={"TRACE": str(trace)},
            )
            self.assertEqual(res_no_start.returncode, 0, res_no_start.stderr)

            # 2. bluegreen/active skips maintenance
            (root / "bluegreen").mkdir()
            (root / "bluegreen" / "active").write_text("blue")
            res_bg = run_installer(
                f'INSTALL_DIR="{root}"; cmd_upgrade',
                mock=base_mock + '\ndocker() { exit 99; }',
                extra_env={"TRACE": str(trace)},
            )
            self.assertEqual(res_bg.returncode, 0, res_bg.stderr)
            (root / "bluegreen" / "active").unlink()

            # 3. Normal SQLite upgrade with --no-sync-wrap and --auto-migrate runs db-migrate THEN vm-maintain
            docker_mock = r'''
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
    pull) echo "pull $2" >> "$TRACE" ;;
    exec)
      shift
      if [ "$2" = sh ]; then [ "${HAS_CLI:-0}" = 1 ]; return; fi
      if [ "$2" = "test" ] && [ "$3" = "-f" ]; then
        [ "${HAS_HELPER:-1}" = 1 ] && return 0 || return 1
      fi
      echo "exec $*" >> "$TRACE"
      [ "${FAIL_MAINTAIN:-0}" = 1 ] && return 1 || return 0
      ;;
  esac
}
'''
            trace.write_text("")
            res_mig = run_installer(
                f'INSTALL_DIR="{root}"; SYNC_WRAP=0; AUTO_MIGRATE=1; cmd_upgrade',
                mock=base_mock + docker_mock,
                extra_env={"TRACE": str(trace), "HAS_HELPER": "1", "FAIL_MAINTAIN": "0"},
            )
            self.assertEqual(res_mig.returncode, 0, res_mig.stderr)
            lines = trace.read_text().splitlines()
            self.assertEqual(
                lines,
                [
                    "start_stack",
                    "db_migrate ",
                    "pull ghcr.io/dofastted/kin-kvm-debian:13",
                    "exec vm2api node /opt/vm2api/legacy/scripts/vm-maintain.mjs /opt/vm2api --apply --components=inventory,config,disk,runtime,circuit",
                ],
            )
            self.assertIn("VM2API_DB_DRIVER=sqlite", (root / ".env").read_text())

            # 3b. An image with the subcommand is asked to run it instead of Node
            trace.write_text("")
            res_cli = run_installer(
                f'INSTALL_DIR="{root}"; SYNC_WRAP=0; cmd_upgrade',
                mock=base_mock + docker_mock,
                extra_env={"TRACE": str(trace), "HAS_CLI": "1"},
            )
            self.assertEqual(res_cli.returncode, 0, res_cli.stderr)
            self.assertEqual(
                trace.read_text().splitlines()[-1],
                "exec vm2api /opt/vm2api/image-bin/kin-gateway vm-maintain /opt/vm2api"
                " --apply --components=inventory,config,disk,runtime,circuit",
            )

            # 4. Older container without vm-maintain.mjs skips gracefully
            trace.write_text("")
            res_old = run_installer(
                f'INSTALL_DIR="{root}"; cmd_upgrade',
                mock=base_mock + docker_mock,
                extra_env={"TRACE": str(trace), "HAS_HELPER": "0"},
            )
            self.assertEqual(res_old.returncode, 0, res_old.stderr)
            self.assertIn("已更新到", res_old.stdout)

            # 5. Failing vm-maintain.mjs aborts cmd_upgrade before final ok banner
            res_fail = run_installer(
                f'INSTALL_DIR="{root}"; cmd_upgrade',
                mock=base_mock + docker_mock,
                extra_env={"TRACE": str(trace), "HAS_HELPER": "1", "FAIL_MAINTAIN": "1"},
            )
            self.assertEqual(res_fail.returncode, 1)
            self.assertNotIn("已更新到", res_fail.stdout)

    def test_fetch_release_files_and_sync_crag_protocol_spec_align_to_21348(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            mock = r'''
fetch_file() {
  local tag="$1" rel="$2" dest="$3"
  if [ "$rel" = "config/claude-code-spec.json" ]; then
    printf '{"schema_version":1,"claude_version":"2.1.354","spec_revision":"2026-12-22.1"}\n' > "$dest"
  else
    printf 'upstream %s %s\n' "$tag" "$rel" > "$dest"
  fi
}
'''
            res_fetch = run_installer(
                'INSTALL_DIR="$TEST_ROOT"; HOST_ARCH=amd64; fetch_release_files v2.0.234',
                mock=mock,
                extra_env={"TEST_ROOT": str(root)},
            )
            self.assertEqual(res_fetch.returncode, 0, res_fetch.stderr)
            self.assertTrue((root / "config" / "claude-code-spec.json").is_file())

            # 1. Fresh install writes Tier-2 protocol-spec.json at 2.1.354.
            res_fresh = run_installer(
                'INSTALL_DIR="$TEST_ROOT"; sync_crag_protocol_spec',
                extra_env={"TEST_ROOT": str(root)},
            )
            self.assertEqual(res_fresh.returncode, 0, res_fresh.stderr)
            proto_spec = root / "share" / "crag" / "kernels" / "v2" / "protocol-spec.json"
            self.assertIn('"2.1.354"', proto_spec.read_text())

            # 2. Upgrade overwrites a stale 2.1.348 Tier-2 protocol-spec.json with 2.1.354.
            proto_spec.write_text('{"schema_version":1,"claude_version":"2.1.348"}\n')
            res_upgrade = run_installer(
                'INSTALL_DIR="$TEST_ROOT"; sync_crag_protocol_spec',
                extra_env={"TEST_ROOT": str(root)},
            )
            self.assertEqual(res_upgrade.returncode, 0, res_upgrade.stderr)
            self.assertIn('"2.1.354"', proto_spec.read_text())

            # 3. Monotonic guard: a strictly newer cloud spec (2.1.360) is never downgraded.
            proto_spec.write_text('{"schema_version":1,"claude_version":"2.1.360"}\n')
            res_keep = run_installer(
                'INSTALL_DIR="$TEST_ROOT"; sync_crag_protocol_spec',
                extra_env={"TEST_ROOT": str(root)},
            )
            self.assertEqual(res_keep.returncode, 0, res_keep.stderr)
            self.assertIn('"2.1.360"', proto_spec.read_text())


if __name__ == "__main__":
    unittest.main()
