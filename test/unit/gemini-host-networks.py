"""Independent environment networks, stable profile owners and legacy recovery."""

import fcntl
import hashlib
import ipaddress
import json
import os
import subprocess
import tempfile
import unittest
from contextlib import ExitStack
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("gemini_host", ROOT / "scripts/gemini-host.py")
impl = module_from_spec(spec)
spec.loader.exec_module(impl)
maintenance_spec = spec_from_file_location("gemini_maintenance", ROOT / "scripts/gemini-maintenance.py")
maintenance = module_from_spec(maintenance_spec)
maintenance_spec.loader.exec_module(maintenance)


def environment(slot):
    return {"id": f"gemini-{slot:024x}", "slot": slot, "auth_state": "authorized"}


class NetworkTests(unittest.TestCase):
    def test_all_environment_networks_are_distinct_and_keep_profile_uids(self):
        host = impl.Host.__new__(impl.Host)
        host.uid_base, host.egress_uid = 29000, 29008
        host.directory = Path("/unused")
        namespaces, addresses = set(), set()
        # Only construct identities; never launch a sandbox or touch the network.
        with patch.object(impl.Agy, "start"):
            for slot in range(256):
                env = environment(slot)
                worker = impl.Agy(host, env, "socks5h://192.0.2.1:1080")
                self.assertEqual(worker.slot, slot)
                self.assertEqual(worker.uid, 29000 + slot % 8)
                self.assertEqual(host.env_uid(env), worker.uid)
                self.assertNotEqual(worker.uid, host.egress_uid)
                self.assertEqual(worker.network[:2], [str(slot), "29008"])
                namespaces.add(worker.namespace)
                gateway, guest = impl.slot_network_addrs(worker.slot)
                subnet = ipaddress.ip_network(f"{gateway}/30", strict=False)
                self.assertEqual(list(subnet.hosts()), [ipaddress.ip_address(gateway), ipaddress.ip_address(guest)])
                addresses.update((gateway, guest))
        self.assertEqual(len(namespaces), 256)
        self.assertEqual(len(addresses), 512)

    def test_shell_and_host_agree_across_octet_boundaries(self):
        # Execute the helper's actual argument checks and address calculations,
        # stopping before any network operations or helper function definitions.
        source = (ROOT / "scripts/gemini-host-egress.sh").read_text().split("iptables_rule() {", 1)[0]
        source += '\nprintf "%s\\n" "$gateway" "$guest" "$rule_pref" "$namespace"\n'
        for slot in range(256):
            result = subprocess.run(
                ["bash", "-c", source, "fixture", "start", str(slot), "29008", "192.0.2.1", "1080"],
                text=True, capture_output=True, check=True,
            )
            gateway, guest, priority, namespace = result.stdout.splitlines()
            self.assertEqual((gateway, guest), impl.slot_network_addrs(slot))
            self.assertTrue(50 <= int(priority) <= 57)
            self.assertEqual(namespace, f"vm2agy{slot}")
        for slot in ("-1", "256", "999", "00", "08", "1e2", "", "999999999999999999999"):
            result = subprocess.run(
                ["bash", "-c", source, "fixture", "stop", slot, "29008", "192.0.2.1", "1080"],
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0, slot)
        for slot in (-1, 256):
            with self.assertRaises(ValueError):
                impl.slot_network_addrs(slot)

    def test_different_proxies_coexist_and_release_independently(self):
        with tempfile.TemporaryDirectory() as temp:
            host = impl.Host.__new__(impl.Host)
            host.directory = Path(temp)
            host.uid_base, host.egress_uid = 29000, 29008
            host.egress = Path("/unused/kin-egress")
            host.spawn = lambda fn: fn()
            workers, processes = [], []

            def process(*args, **kwargs):
                proc = Mock()
                proc.poll.return_value = None
                processes.append(proc)
                return proc

            def start(worker, proxy, size):
                worker._network_lease = host.acquire_slot_network(
                    worker.slot, worker.directory.parent, worker.network,
                    f"px-{worker.slot}", proxy, worker.proxy_hash, lambda uid: ["unused"],
                )

            with (
                patch.object(impl.Agy, "start", start),
                patch.object(host, "start_network", side_effect=lambda *args: os.open(os.devnull, os.O_RDONLY)) as setup,
                patch.object(host, "stop_network") as teardown,
                patch.object(host, "_start_egress_relay", side_effect=process),
                patch.object(host, "_probe_egress_target"),
                patch.object(impl.os, "chown"),
                patch.object(impl.subprocess, "Popen", side_effect=process),
                patch.object(impl.subprocess, "run", return_value=SimpleNamespace(returncode=0)),
            ):
                for slot, address in ((0, 1), (8, 2), (64, 3), (255, 4)):
                    env = environment(slot)
                    (host.directory / env["id"]).mkdir()
                    workers.append(impl.Agy(host, env, f"socks5h://192.0.2.{address}:1080"))
                self.assertEqual(set(host._slot_networks), {0, 8, 64, 255})
                self.assertEqual(setup.call_count, 4)
                self.assertEqual(
                    [call.args[1][2] for call in setup.call_args_list],
                    ["198.18.252.1", "198.18.252.33", "198.18.253.1", "198.18.255.253"],
                )
                worker = workers[0]
                shared = impl.Agy(host, worker.environment, "socks5h://192.0.2.1:1080")
                self.assertIs(shared._network_lease, worker._network_lease)
                self.assertEqual(shared._network_lease["refcount"], 2)
                # A proxy change within the SAME live environment still fails closed.
                with self.assertRaises(impl.Failure) as failure:
                    host.acquire_slot_network(
                        0, worker.directory.parent, worker.network, "other",
                        "socks5h://192.0.2.5:1080", hashlib.sha256(b"other").digest(), lambda uid: [],
                    )
                self.assertEqual(failure.exception.reason, "network_slot_busy")
                host.release_slot_network(8, workers[1]._network_lease)
                self.assertEqual(teardown.call_count, 1)
                self.assertEqual(set(host._slot_networks), {0, 64, 255})
                for proc in processes[:2]:
                    proc.kill.assert_not_called()
                host.release_slot_network(0, shared._network_lease)
                self.assertEqual(teardown.call_count, 1)
                for worker in (workers[0], workers[2], workers[3]):
                    host.release_slot_network(worker.slot, worker._network_lease)
                self.assertEqual(host._slot_networks, {})
                for proc in processes:
                    proc.kill.assert_called_once()

    def test_startup_recovers_legacy_network_only_for_its_owner(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            records = {env["id"]: env for env in (environment(0), environment(8))}
            (root / "environments.json").write_text(json.dumps(records))
            for identifier in records:
                (root / identifier).mkdir()
            old_dir = root / environment(8)["id"] / (".net-" + "a" * 16)
            old_dir.mkdir()
            journal = root / "network-0.json"
            journal.write_text(json.dumps({"directory": str(old_dir), "uid": 29008, "namespace": [5, 123]}))
            args = SimpleNamespace(
                state=root, uid_base=29000, payload=root / "payload", payload_source=None,
                public_key=None, default_public_key=None, default_release_verifier=None,
                release_verifier=None, egress=None,
            )
            with (
                patch.object(impl, "check_root_owned"),
                patch.object(impl, "NATIVE_RUNTIME_ROOT", root / "native"),
                patch.object(impl.Host, "inspect_payload"),
                patch.object(impl.Host, "_heal_env_dir_perms"),
                patch.object(impl.Host, "network_paths", side_effect=lambda slot: (root / f"network-{slot}.lock", root / f"network-{slot}.json")),
                patch.object(impl.Host, "namespace_identity", return_value=[5, 123]),
                patch.object(impl.Host, "network") as network,
            ):
                host = impl.Host(args)
                self.assertEqual(host.egress_uid, 29008)
                network.assert_called_once()
                self.assertEqual(network.call_args.args[:2], ("stop", ["0", "29008", "192.0.2.1", "1080"]))
                self.assertFalse(journal.exists())

    def test_recovery_never_takes_a_live_or_foreign_legacy_network(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            host = impl.Host.__new__(impl.Host)
            host.egress_uid = 29008
            journal, lock_path = root / "net.json", root / "net.lock"
            owner, other = root / "owner", root / "other"
            journal.write_text(json.dumps({"directory": str(owner / ".net-fixture"), "uid": 29008, "namespace": [5, 123]}))
            with (
                patch.object(host, "network_paths", return_value=(lock_path, journal)),
                patch.object(host, "network") as network,
                lock_path.open("w") as held,
            ):
                fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
                host.recover_network(other, 0)
                with self.assertRaises(BlockingIOError):
                    host.recover_network(owner, 0)
                network.assert_not_called()
                self.assertTrue(journal.exists())


class OfflineRecoveryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.state = self.root / "state"
        self.state.mkdir()
        self.env = environment(8)
        self.env_dir = self.state / self.env["id"]
        self.env_dir.mkdir()
        self.profile = self.env_dir / "existing-profile"
        self.profile.write_bytes(b"existing credential fixture")
        self.state_file = self.state / "environments.json"
        self.state_file.write_text(json.dumps({self.env["id"]: self.env}))
        self.journal = self.root / "net-8.json"
        self.record = {"directory": str(self.env_dir / ".net-fixture"), "uid": 29008, "namespace": [5, 123]}
        self.journal.write_text(json.dumps(self.record))
        stack = self.enterContext(ExitStack())
        stack.enter_context(patch.object(impl, "check_root_owned"))
        stack.enter_context(patch.object(impl, "read_root_file", side_effect=lambda path, limit: path.read_bytes()))
        stack.enter_context(patch.object(impl.Host, "network_paths", side_effect=lambda slot: (self.root / f"net-{slot}.lock", self.root / f"net-{slot}.json")))
        stack.enter_context(patch.object(impl.Host, "namespace_identity", return_value=[5, 123]))
        self.network = stack.enter_context(patch.object(impl.Host, "network"))

    def recover(self):
        impl.recover_environment_networks(self.state, 29000)

    def test_removes_high_slot_journal_before_old_helper_can_see_it(self):
        original_state = self.state_file.read_bytes()
        self.recover()
        self.assertEqual(self.network.call_args.args[:2], ("stop", ["8", "29008", "192.0.2.1", "1080"]))
        self.assertFalse(self.journal.exists())
        self.assertEqual(self.profile.read_bytes(), b"existing credential fixture")
        self.assertEqual(self.state_file.read_bytes(), original_state)
        self.recover()
        self.network.assert_called_once()

    def test_recovers_owned_legacy_slot_and_ignores_foreign_journal(self):
        legacy = self.root / "net-0.json"
        foreign = {**self.record, "directory": str(self.state / environment(0)["id"] / ".net-foreign")}
        legacy.write_text(json.dumps(foreign))
        self.recover()
        self.assertEqual(json.loads(legacy.read_bytes()), foreign)
        self.network.assert_called_once()
        legacy.write_text(json.dumps(self.record))
        self.recover()
        self.assertFalse(legacy.exists())
        self.assertEqual(self.network.call_args.args[1][0], "0")

    def test_live_service_and_network_locks_preserve_journals(self):
        for lock in (self.state / "service.lock", self.root / "net-8.lock"):
            with self.subTest(lock=lock.name), lock.open("w") as held:
                fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
                with self.assertRaises(BlockingIOError):
                    self.recover()
                self.assertTrue(self.journal.exists())
                self.network.assert_not_called()

    def test_changed_owner_or_namespace_fails_without_deleting_journal(self):
        for change in ({"uid": 29009}, {"namespace": [5, 456]}):
            with self.subTest(change=change):
                record = {**self.record, **change}
                self.journal.write_text(json.dumps(record))
                with self.assertRaises(RuntimeError):
                    self.recover()
                self.assertEqual(json.loads(self.journal.read_bytes()), record)
                self.network.assert_not_called()

    def test_failed_cleanup_retains_journal_and_can_be_retried(self):
        self.network.side_effect = subprocess.CalledProcessError(1, ["helper"])
        with self.assertRaises(subprocess.CalledProcessError):
            self.recover()
        self.assertTrue(self.journal.exists())
        self.network.side_effect = None
        self.recover()
        self.assertFalse(self.journal.exists())

    def test_invalid_state_is_rejected_before_any_cleanup(self):
        other = {**environment(9), "slot": 8}
        self.state_file.write_text(json.dumps({self.env["id"]: self.env, other["id"]: other}))
        with self.assertRaises(RuntimeError):
            self.recover()
        self.network.assert_not_called()
        self.assertTrue(self.journal.exists())


class MaintenanceRecoveryTests(unittest.TestCase):
    def test_cleanup_uses_bundle_not_old_runtime_and_propagates_failure(self):
        broker = maintenance.Maintenance.__new__(maintenance.Maintenance)
        broker.state = Path("/fixture/state")
        broker.bundle = Path("/fixture/new-bundle")
        broker.runtime = Path("/fixture/old-runtime")
        with (
            patch.object(broker, "unit_args", return_value={"--uid-base": "29000"}),
            patch.object(maintenance, "exists", return_value=True),
            patch.object(maintenance, "require_root"),
            patch.object(maintenance, "command") as command,
        ):
            broker.recover_runtime_networks(b"unit")
            self.assertEqual(command.call_args.args[0], [
                "/usr/bin/python3", "-I", "/fixture/new-bundle/scripts/gemini-host.py",
                "--recover-networks-only", "--state", "/fixture/state", "--uid-base", "29000",
            ])
            command.side_effect = maintenance.fail("network_recovery_failed")
            with self.assertRaises(maintenance.Failure):
                broker.recover_runtime_networks(b"unit")

    def test_interrupted_transaction_stops_and_cleans_before_restoring_inputs(self):
        for active in (False, True):
            for cleanup_fails in (False, True):
                with self.subTest(active=active, cleanup_fails=cleanup_fails), tempfile.TemporaryDirectory() as temp:
                    root = Path(temp)
                    broker = maintenance.Maintenance.__new__(maintenance.Maintenance)
                    broker.transaction = root / "transaction"
                    broker.transaction.mkdir()
                    broker.current = root / "current"
                    broker.current.mkdir()
                    broker.unit = root / "unit"
                    broker.unit.write_bytes(b"new-unit")
                    broker.pending = root / "pending"
                    broker.pending.write_bytes(b"pending")
                    events = []
                    broker.service = SimpleNamespace(
                        stop=lambda: events.append("stop"), reload=lambda: events.append("reload"),
                        start=lambda: events.append("start"),
                    )
                    value = {
                        "directory": [1, 1], "previous": [1, 2], "candidate": None,
                        "active": active, "new_unit": False, "known_good": False, "committed": False,
                    }

                    def cleanup(unit):
                        self.assertEqual(unit, b"new-unit")
                        events.append("cleanup")
                        if cleanup_fails:
                            raise maintenance.fail("network_recovery_failed")

                    with (
                        patch.object(maintenance, "read_root", return_value=json.dumps(value).encode()),
                        patch.object(maintenance, "identity", side_effect=lambda path, kind: [1, 1] if path == broker.transaction else [1, 2]),
                        patch.object(broker, "unit_bytes", return_value=b"new-unit"),
                        patch.object(broker, "recover_runtime_networks", side_effect=cleanup),
                        patch.object(broker, "apply_inputs", side_effect=lambda tree: events.append("restore")),
                        patch.object(maintenance, "atomic_file", side_effect=lambda path, value: path.unlink()),
                    ):
                        if cleanup_fails:
                            with self.assertRaises(maintenance.Failure):
                                broker.finish_transaction()
                            self.assertEqual(events, ["stop", "cleanup"])
                            self.assertTrue(broker.pending.exists())
                            self.assertTrue(broker.transaction.exists())
                        else:
                            broker.finish_transaction()
                            self.assertEqual(events, ["stop", "cleanup", "restore", "reload"] + (["start"] if active else []))
                            self.assertFalse(broker.pending.exists())


class InstallerRecoveryTests(unittest.TestCase):
    def run_installer(self, failure="", *, active=True, enabled=False, payload=False, patch_agy=False,
                      recovery_failure="", candidate_recovery=True, unit_layout="local"):
        temp = tempfile.TemporaryDirectory(prefix="gemini-installer-")
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        for relative in ("host/scripts", "state", "install/share/gemini/current", "tmp"):
            (root / relative).mkdir(parents=True)
        (root / "host").chmod(0o755)
        originals = {
            "host/scripts/gemini-host.py": b"--recover-networks-only\nold-host\n",
            "host/scripts/gemini-host-egress.sh": b"old-egress\n",
            "host/scripts/gemini_host_apparmor.py": b"old-apparmor\n",
            "host/scripts/gemini_agy_patch.py": b"old-patch\n",
            "unit": b"old-unit\n",
            "install/share/gemini/current/agy": b"old-agy\n",
            "install/share/gemini/current/manifest.json": b"old-manifest\n",
        }
        if unit_layout != "local":
            del originals["unit"]
        if unit_layout == "vendor":
            originals["vendor.service"] = b"old-vendor-unit\n"
        elif unit_layout == "fresh":
            originals = {}
            (root / "install/share/gemini/current").rmdir()
            active = enabled = False
        for relative, data in originals.items():
            (root / relative).write_bytes(data)
        (root / "service-state").write_text("active" if active else "inactive")
        (root / "enabled").write_text(enabled if isinstance(enabled, str) else "enabled" if enabled else "disabled")
        (root / "events").write_text("")
        (root / "descriptor").write_text(json.dumps({
            "geminiDefaultLinuxAmd64": {
                "assets": {"manifest.json": {"sha256": "a" * 64}, "crag-license-public.pem": {"sha256": "b" * 64}},
            },
            "files": [{"path": "bin/kin-egress", "asset": "kin-egress", "sha256": "c" * 64}],
        }))
        if failure == "pending":
            (root / "state/maintenance.pending").write_text("pending")
        source = (ROOT / "deploy/install.sh").read_text()
        start = source.index("stop_gemini_before_runtime_replace() {")
        source = source[start:source.index("\n# 从 COMPOSE_FILE", start)]
        for old, relative in (
            ("/usr/local/lib/vm2api-gemini", "host"),
            ("/etc/systemd/system/vm2api-gemini.service", "unit"),
            ("/var/lib/vm2api-gemini", "state"),
        ):
            source = source.replace(old, str(root / relative))
        # Execute the real preparation/rollback bodies and real file operations.
        # Mock only system services, root trust, dependency/fetch/payload tools,
        # and the selected failure. No root or network operations are performed.
        harness = r'''
err() { echo "error:$*" >> "$ROOT/events"; }
warn() { echo "warning:$*" >> "$ROOT/events"; }
info() { :; }; ok() { :; }; env_get() { :; }; env_set() { :; }
prepare_gemini_maintenance() { :; }
prepare_gemini_dependencies() { :; }
gemini_node_supported() { return 0; }
gemini_apparmor_userns_restricted() { return 1; }
getent() { return 0; }
stat() {
  if [[ $2 == %u:%a:%h ]]; then echo 0:600:1;
  else command stat "$@"; fi
}
systemctl() {
  case "$1" in
    show)
      case "$2" in
        --property=ExecStart)
          [[ $FAILURE != exec-read ]] || return 1
          [[ $FAILURE != exec-empty ]] || return 0
          if [[ -f "$ROOT/unit" ]] && grep -Fq new-unit "$ROOT/unit"; then
            echo "{ path=/usr/bin/python3 ; argv[]=/usr/bin/python3 --state $ROOT/candidate-state --uid-base 31000 ; }"
          elif [[ $UNIT_LAYOUT != fresh ]]; then
            echo "{ path=/usr/bin/python3 ; argv[]=/usr/bin/python3 --state $ROOT/state --uid-base 29000 --public-key $ROOT/host/defaults/old/crag-license-public.pem ; }"
          fi ;;
        --property=LoadState)
          [[ $FAILURE != state-read ]] || return 1
          if [[ $UNIT_LAYOUT == fresh && ! -f "$ROOT/unit" ]]; then echo not-found; else echo loaded; fi ;;
        --property=ActiveState) cat "$ROOT/service-state" ;;
        --property=FragmentPath)
          if [[ $UNIT_LAYOUT == vendor ]]; then echo "$ROOT/vendor.service"; else echo "$ROOT/unit"; fi ;;
        *) echo 255 ;;
      esac ;;
    is-active)
      [[ ${@: -1} == vm2api-gemini.service && $(cat "$ROOT/service-state") == active ]] ;;
    is-enabled)
      [[ ${2:-} == --quiet ]] || cat "$ROOT/enabled"
      [[ $(cat "$ROOT/enabled") == enabled* ]] ;;
    stop)
      echo stop >> "$ROOT/events"
      [[ $FAILURE != stop ]] || return 1
      # Real systemd may unload a stopped disabled unit after a partial write.
      if [[ -f "$ROOT/unit" ]] && grep -Fxq partial-unit "$ROOT/unit"; then return 5; fi
      if [[ $RECOVERY_FAILURE == stop && $(grep -c '^stop$' "$ROOT/events") != 1 ]]; then return 1; fi
      echo inactive > "$ROOT/service-state" ;;
    start)
      echo start >> "$ROOT/events"
      [[ $RECOVERY_FAILURE != start ]] || return 1
      [[ -f "$ROOT/unit" || -f "$ROOT/vendor.service" ]] || return 5
      [[ ! -e "$ROOT/candidate-network" ]] || return 99
      echo active > "$ROOT/service-state" ;;
    restart)
      echo restart >> "$ROOT/events"
      echo active > "$ROOT/service-state"
      mkdir -p "$ROOT/candidate-state"
      echo lease > "$ROOT/candidate-network"
      [[ $FAILURE != restart ]] ;;
    daemon-reload)
      echo reload >> "$ROOT/events"
      [[ $RECOVERY_FAILURE != reload ]] ;;
    enable)
      if [[ ${2:-} == --runtime ]]; then echo enabled-runtime > "$ROOT/enabled";
      else echo enabled > "$ROOT/enabled"; fi ;;
    disable) echo disabled > "$ROOT/enabled" ;;
    *) echo "unexpected-systemctl:$*" >&2; return 97 ;;
  esac
}
python3() {
  if [[ $1 == -I ]]; then
    case "$2" in
      */gemini-host.py)
        echo cleanup >> "$ROOT/events"
        echo "cleanup-target:$5:$7:$2" >> "$ROOT/events"
        if [[ $UNIT_LAYOUT != fresh ]] && flock -s -n "$ROOT/state/maintenance.lock" true; then return 98; fi
        [[ $FAILURE != cleanup ]] || return 1
        if [[ $FAILURE == cleanup-transient && $(grep -c '^cleanup$' "$ROOT/events") == 1 ]]; then return 1; fi
        if [[ $RECOVERY_FAILURE == cleanup && $(grep -c '^cleanup$' "$ROOT/events") != 1 ]]; then return 1; fi
        rm -f -- "$ROOT/candidate-network" ;;
      */fetch-default-gemini.py)
        mkdir -p -- "$6"
        echo new-manifest > "$6/manifest.json"
        echo new-agy > "$6/agy"
        echo key > "$6/crag-license-public.pem" ;;
      */gemini_agy_patch.py)
        if [[ $3 == status ]]; then
          [[ $PATCH_AGY != 1 ]] || ! grep -Fxq old-agy "${@: -1}"
        else
          echo patched-agy > "${@: -1}"
          [[ $FAILURE != agy-patch ]]
        fi ;;
      *) echo "unexpected-python:$*" >&2; return 97 ;;
    esac
  else
    local code
    code=$(cat)
    if [[ $code == *'Gemini recovery paths'* || $code == *'Gemini recovery code'* ]]; then
      return 0
    fi
    if [[ $code == *'Gemini payload exchange failed'* && $FAILURE == exchange-uncertain ]]; then
      code=$'import ctypes, errno, os\nfrom types import SimpleNamespace\nctypes.CDLL = lambda *a, **k: SimpleNamespace(renameat2=lambda *a: -1)\nctypes.get_errno = lambda: errno.ENOSYS\noriginal_rename = os.rename\ncalls = 0\ndef rename(src, dst):\n    global calls\n    calls += 1\n    if calls in (2, 3): raise OSError("injected rename failure")\n    original_rename(src, dst)\nos.rename = rename\n'"$code"
    fi
    command python3 "$@" <<< "$code"
  fi
}
fetch_gemini_host_file() {
  mkdir -p "$(dirname "$4")"
  if [[ $3 == deploy/payload.json ]]; then cp "$ROOT/descriptor" "$4";
  elif [[ $3 == deploy/gemini-host.service.example ]]; then echo '@DEFAULT_PAYLOAD_ARGS@ new-unit' > "$4";
  else
    echo "new-$3" > "$4"
    if [[ $3 == scripts/gemini-host.py && $CANDIDATE_RECOVERY == 1 ]]; then echo --recover-networks-only >> "$4"; fi
  fi
}
install() {
  local target=${@: -1} count
  [[ $target == "$ROOT/"* ]] || return 99
  if [[ $1 == -D ]]; then
    [[ $(cat "$ROOT/service-state") != active ]] || echo runtime-copy-active >> "$ROOT/events"
    echo install-runtime >> "$ROOT/events"
    count=$(grep -c '^install-runtime$' "$ROOT/events")
    if [[ $FAILURE == first-copy && $count == 1 ]]; then return 1; fi
    if [[ $FAILURE == partial-copy && $count == 5 ]]; then
      mkdir -p "$(dirname "$target")"
      echo partial > "$target"
      return 1
    fi
  elif [[ $target == "$ROOT/unit" ]]; then
    echo install-unit >> "$ROOT/events"
    if [[ $FAILURE == unit ]]; then echo partial-unit > "$target"; return 1; fi
  fi
  command install "$@"
}
cp() {
  local target=${@: -1} source=${@: -2:1}
  if [[ $FAILURE == backup && $target == *'/.prepare-backup.'* ]]; then return 1; fi
  if [[ $RECOVERY_FAILURE == file && $source == *'/.prepare-backup.'* && $target == *'.restore.'* ]]; then return 1; fi
  command cp "$@"
}
node() {
  if [[ $1 == */install-gemini-payload.mjs ]]; then
    echo stage-payload >> "$ROOT/events"
    command cp -a "$3" "${@: -1}"
    [[ $FAILURE != payload-verify ]]
  else command node "$@"; fi
}
curl() {
  flock -s -n "$ROOT/state/maintenance.lock" true || return 98
  echo initialize >> "$ROOT/events"
  echo '{"version":"fixture"}'
}
'''
        env = {
            **os.environ, "ROOT": str(root), "TMPDIR": str(root / "tmp"),
            "INSTALL_DIR": str(root / "install"), "HOST_ARCH": "amd64", "NO_START": "0",
            "GEMINI_PAYLOAD_SOURCE": "" if payload else "/manual/source", "VM2API_GEMINI_PAYLOAD_SOURCE": "",
            "FAILURE": failure, "RECOVERY_FAILURE": recovery_failure, "PATCH_AGY": str(int(patch_agy)),
            "CANDIDATE_RECOVERY": str(int(candidate_recovery)),
            "UNIT_LAYOUT": unit_layout,
        }
        with ExitStack() as stack:
            if failure == "lock":
                held = stack.enter_context((root / "state/maintenance.lock").open("w"))
                fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = subprocess.run(
                ["bash", "-c", "set -euo pipefail\n" + harness + source +
                 "\nstatus=0\nprepare_gemini_host fixture source || status=$?\nexit \"$status\"\n"],
                text=True, capture_output=True, env=env, timeout=10,
            )
        events = (root / "events").read_text().splitlines()
        self.assertFalse(any(event.startswith("unexpected-") for event in events), events)
        return root, originals, events, result

    def assert_originals(self, root, originals):
        for relative, data in originals.items():
            self.assertEqual((root / relative).read_bytes(), data, relative)
        expected = {root / relative for relative in originals if relative.startswith("host/")}
        actual = {path for path in (root / "host").rglob("*") if path.is_file() and ".prepare-backup." not in str(path)}
        # Default payload downloads are harmless cache entries, not runtime files.
        actual = {path for path in actual if "defaults" not in path.parts}
        self.assertEqual(actual, expected)

    def test_copy_failures_restore_old_runtime_and_original_activity(self):
        for failure in ("first-copy", "partial-copy"):
            for active in (False, True):
                with self.subTest(failure=failure, active=active):
                    root, originals, events, result = self.run_installer(failure, active=active)
                    self.assertNotEqual(result.returncode, 0, result.stderr)
                    self.assert_originals(root, originals)
                    self.assertEqual((root / "service-state").read_text().strip(), "active" if active else "inactive")
                    self.assertEqual(events.count("start"), int(active), events)
                    self.assertEqual(events.count("cleanup"), 1, "never execute a partially replaced runtime")
                    self.assertFalse(list((root / "host").glob(".prepare-backup.*")))

    def test_loaded_vendor_unit_is_stopped_and_restored_without_an_etc_unit(self):
        for failure in ("first-copy", "partial-copy", "unit", "restart"):
            for active in (False, True):
                with self.subTest(failure=failure, active=active):
                    root, originals, events, result = self.run_installer(
                        failure, active=active, unit_layout="vendor",
                    )
                    self.assertNotEqual(result.returncode, 0, result.stderr)
                    self.assert_originals(root, originals)
                    self.assertFalse((root / "unit").exists())
                    self.assertTrue((root / "state/maintenance.lock").exists())
                    self.assertNotIn("runtime-copy-active", events)
                    self.assertLess(events.index("stop"), events.index("install-runtime"))
                    self.assertEqual((root / "service-state").read_text().strip(), "active" if active else "inactive")
                    self.assertEqual(events.count("start"), int(active))
                    self.assertFalse(list((root / "host").glob(".prepare-backup.*")))

    def test_vendor_upgrade_can_commit_and_release_admission(self):
        root, originals, events, result = self.run_installer(unit_layout="vendor")
        self.assertEqual(result.returncode, 0, result.stderr + str(events))
        self.assertEqual((root / "vendor.service").read_bytes(), originals["vendor.service"])
        self.assertIn("new-unit", (root / "unit").read_text())
        self.assertNotIn("runtime-copy-active", events)
        self.assertEqual(events.count("stop"), 1)
        self.assertIn("initialize", events)

    def test_unrecoverable_loaded_unit_and_unreadable_state_fail_before_stopping(self):
        for failure, layout in (("", "deleted"), ("exec-read", "vendor"),
                                ("exec-empty", "vendor"), ("state-read", "vendor")):
            with self.subTest(failure=failure, layout=layout):
                root, originals, events, result = self.run_installer(failure, unit_layout=layout)
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assert_originals(root, originals)
                self.assertEqual((root / "service-state").read_text().strip(), "active")
                self.assertNotIn("stop", events)
                self.assertNotIn("install-runtime", events)
                self.assertFalse((root / "unit").exists())

    def test_vendor_stop_failures_do_not_restore_code_under_a_running_service(self):
        root, originals, events, result = self.run_installer("stop", unit_layout="vendor")
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assert_originals(root, originals)
        self.assertNotIn("install-runtime", events)
        self.assertEqual((root / "service-state").read_text().strip(), "active")

        root, originals, events, result = self.run_installer(
            "restart", unit_layout="vendor", recovery_failure="stop",
        )
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertEqual((root / "service-state").read_text().strip(), "active")
        self.assertIn("new-scripts/gemini-host.py", (root / "host/scripts/gemini-host.py").read_text())
        backups = list((root / "host").glob(".prepare-backup.*"))
        self.assertEqual(len(backups), 1)
        self.assertEqual((backups[0] / "runtime/scripts/gemini-host.py").read_bytes(), originals["host/scripts/gemini-host.py"])
        self.assertTrue(list((root / "tmp").iterdir()))
        self.assertNotIn("start", events)

    def test_fresh_install_does_not_stop_an_absent_service_and_restores_absence_on_failure(self):
        for failure in ("first-copy", "unit", "restart"):
            with self.subTest(failure=failure):
                root, originals, events, result = self.run_installer(failure, unit_layout="fresh")
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assert_originals(root, originals)
                self.assertFalse((root / "unit").exists())
                self.assertEqual((root / "service-state").read_text().strip(), "inactive")
                self.assertEqual(events.count("stop"), int(failure == "restart"))
                self.assertFalse(list((root / "host").glob(".prepare-backup.*")))

        root, _, events, result = self.run_installer(unit_layout="fresh")
        self.assertEqual(result.returncode, 0, result.stderr + str(events))
        self.assertNotIn("stop", events)
        self.assertNotIn("runtime-copy-active", events)
        self.assertEqual((root / "service-state").read_text().strip(), "active")
        self.assertIn("initialize", events)

    def test_preflight_refusals_do_not_start_or_replace_runtime(self):
        for failure in ("backup", "lock", "pending", "stop"):
            with self.subTest(failure=failure):
                root, originals, events, result = self.run_installer(failure)
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assert_originals(root, originals)
                self.assertNotIn("install-runtime", events)
                self.assertNotIn("start", events)
                self.assertEqual(events.count("stop"), int(failure == "stop"))
                self.assertEqual((root / "service-state").read_text().strip(), "active")

    def test_initial_cleanup_retries_strictly_before_restoring_service(self):
        for layout in ("local", "vendor"):
            for active in (False, True):
                for failure in ("cleanup-transient", "cleanup"):
                    with self.subTest(layout=layout, active=active, failure=failure):
                        root, originals, events, result = self.run_installer(
                            failure, active=active, enabled=not active, unit_layout=layout,
                        )
                        self.assertNotEqual(result.returncode, 0, result.stderr)
                        self.assert_originals(root, originals)
                        self.assertNotIn("install-runtime", events)
                        self.assertEqual(events.count("stop"), 1)
                        self.assertEqual(events.count("cleanup"), 2)
                        targets = [event for event in events if event.startswith("cleanup-target:")]
                        self.assertEqual(targets[0], targets[1])
                        restored_active = active and failure == "cleanup-transient"
                        self.assertEqual(events.count("start"), int(restored_active))
                        self.assertEqual((root / "service-state").read_text().strip(), "active" if restored_active else "inactive")
                        self.assertEqual((root / "enabled").read_text().strip(), "disabled" if active else "enabled")
                        backups = list((root / "host").glob(".prepare-backup.*"))
                        self.assertEqual(bool(backups), failure == "cleanup")
                        self.assertEqual(bool(list((root / "tmp").iterdir())), failure == "cleanup")
                        if backups:
                            self.assertEqual((backups[0] / "runtime/scripts/gemini-host.py").read_bytes(), originals["host/scripts/gemini-host.py"])
                            self.assertTrue(any("严格网络清理重试仍失败" in event for event in events))

    def test_untouched_originals_can_restart_without_rewriting_files(self):
        root, originals, events, result = self.run_installer("first-copy", recovery_failure="file")
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assert_originals(root, originals)
        self.assertEqual((root / "service-state").read_text().strip(), "active")
        self.assertEqual(events.count("start"), 1)
        self.assertFalse(list((root / "host").glob(".prepare-backup.*")))

    def test_payload_unit_and_restart_failures_restore_matching_old_files(self):
        for failure, payload, patch_agy in (
            ("payload-verify", True, False), ("unit", True, False),
            ("restart", True, False), ("agy-patch", False, True),
            ("unit", False, True), ("restart", False, True),
        ):
            with self.subTest(failure=failure, payload=payload, patch=patch_agy):
                root, originals, events, result = self.run_installer(failure, payload=payload, patch_agy=patch_agy)
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assert_originals(root, originals)
                self.assertEqual((root / "service-state").read_text().strip(), "active")
                self.assertEqual((root / "enabled").read_text().strip(), "disabled")
                self.assertEqual(events.count("start"), 1)
                self.assertFalse(list((root / "host").glob(".prepare-backup.*")))
                self.assertFalse(list((root / "install/share/gemini").glob(".prepare-payload.*")))

    def test_failed_restore_preserves_backup_and_staging_without_starting(self):
        for recovery_failure in ("file", "reload", "start"):
            with self.subTest(recovery_failure=recovery_failure):
                root, originals, events, result = self.run_installer("unit", payload=True, recovery_failure=recovery_failure)
                self.assertNotEqual(result.returncode, 0, result.stderr)
                backups = list((root / "host").glob(".prepare-backup.*"))
                self.assertEqual(len(backups), 1, events)
                self.assertEqual((backups[0] / "runtime/scripts/gemini-host.py").read_bytes(), originals["host/scripts/gemini-host.py"])
                self.assertTrue(list((root / "tmp").iterdir()))
                self.assertEqual((root / "service-state").read_text().strip(), "inactive")
                self.assertEqual(events.count("start"), int(recovery_failure == "start"))
                self.assertTrue(any("失败的新载荷" in event and "自动恢复未完成" in event for event in events))
                self.assertEqual((root / "install/share/gemini/current/agy").read_bytes(), originals["install/share/gemini/current/agy"])

    def test_restart_failure_keeps_previously_inactive_enabled_service_inactive(self):
        root, originals, events, result = self.run_installer("restart", active=False, enabled=True, payload=True)
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assert_originals(root, originals)
        self.assertEqual((root / "service-state").read_text().strip(), "inactive")
        self.assertEqual((root / "enabled").read_text().strip(), "enabled")
        self.assertNotIn("start", events)

    def test_rollback_preserves_runtime_only_enablement(self):
        for active in (False, True):
            for failure in ("partial-copy", "unit", "restart"):
                with self.subTest(active=active, failure=failure):
                    root, originals, events, result = self.run_installer(
                        failure, active=active, enabled="enabled-runtime", payload=True,
                    )
                    self.assertNotEqual(result.returncode, 0, result.stderr)
                    self.assert_originals(root, originals)
                    self.assertEqual((root / "enabled").read_text().strip(), "enabled-runtime")
                    self.assertEqual((root / "service-state").read_text().strip(), "active" if active else "inactive")

    def test_failed_rollback_stop_keeps_candidate_and_all_recovery_artifacts(self):
        root, _, events, result = self.run_installer("restart", payload=True, recovery_failure="stop")
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertTrue(list((root / "host").glob(".prepare-backup.*")))
        self.assertTrue(list((root / "tmp").iterdir()))
        self.assertTrue(list((root / "install/share/gemini").glob(".prepare-payload.*")))
        self.assertEqual((root / "install/share/gemini/current/agy").read_text(), "new-agy\n")
        self.assertEqual((root / "host/scripts/gemini-host.py").read_text(), "new-scripts/gemini-host.py\n--recover-networks-only\n")
        self.assertEqual((root / "service-state").read_text().strip(), "active")
        self.assertNotIn("start", events)

    def test_failed_restart_cleans_new_networks_using_the_effective_candidate_unit(self):
        for candidate_recovery in (False, True):
            with self.subTest(candidate_recovery=candidate_recovery):
                root, originals, events, result = self.run_installer(
                    "restart", payload=True, candidate_recovery=candidate_recovery,
                )
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assert_originals(root, originals)
                self.assertFalse((root / "candidate-network").exists())
                targets = [event for event in events if event.startswith("cleanup-target:")]
                self.assertEqual(len(targets), 2)
                self.assertIn(f":{root}/candidate-state:31000:", targets[1])
                self.assertEqual(".prepare-backup." in targets[1], not candidate_recovery)
                self.assertEqual((root / "service-state").read_text().strip(), "active")

    def test_failed_candidate_cleanup_keeps_new_runtime_and_recovery_artifacts(self):
        root, _, events, result = self.run_installer("restart", payload=True, recovery_failure="cleanup")
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertTrue((root / "candidate-network").exists())
        self.assertTrue(list((root / "host").glob(".prepare-backup.*")))
        self.assertTrue(list((root / "tmp").iterdir()))
        self.assertEqual((root / "install/share/gemini/current/agy").read_text(), "new-agy\n")
        self.assertIn("new-scripts/gemini-host.py", (root / "host/scripts/gemini-host.py").read_text())
        self.assertEqual((root / "service-state").read_text().strip(), "inactive")
        self.assertNotIn("start", events)

    def test_payload_exchange_fallback_rolls_back_rename_failures(self):
        source = (ROOT / "deploy/install.sh").read_text()
        helper = source[source.index("exchange_gemini_payload() {"):source.index("\nrestore_gemini_prepare_file() {")]
        body = helper.split("<<'PY' || result=$?\n", 1)[1].split("\nPY\n", 1)[0]
        for failed_calls in ([], [1], [2], [3], [2, 3], [3, 4], [3, 5]):
            with self.subTest(failed_calls=failed_calls), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                new, current = root / "staged", root / "current"
                new.mkdir()
                current.mkdir()
                (new / "version").write_text("new")
                (current / "version").write_text("old")
                harness = f'''
import ctypes, errno, os
from types import SimpleNamespace
ctypes.CDLL = lambda *a, **kw: SimpleNamespace(renameat2=lambda *a: -1)
ctypes.get_errno = lambda: errno.ENOSYS
original_rename = os.rename
calls = 0
def rename(src, dst):
    global calls
    calls += 1
    if calls in {failed_calls!r}:
        raise OSError("injected rename failure")
    return original_rename(src, dst)
os.rename = rename
'''
                result = subprocess.run(
                    ["python3", "-c", harness + body, str(new), str(current)],
                    capture_output=True, text=True, timeout=5,
                )
                if not failed_calls:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual((new / "version").read_text(), "old")
                    self.assertEqual((current / "version").read_text(), "new")
                elif len(failed_calls) == 1:
                    self.assertEqual(result.returncode, 1)
                    self.assertEqual((new / "version").read_text(), "new")
                    self.assertEqual((current / "version").read_text(), "old")
                else:
                    self.assertEqual(result.returncode, 75, result.stderr)
                    self.assertTrue((root / "staged.exchange-backup/version").exists())
                    self.assertIn("preserve", result.stderr)
                self.assertEqual(sorted(path.read_text() for path in root.glob("*/version")), ["new", "old"])

    def test_uncertain_payload_exchange_preserves_both_trees_and_stays_stopped(self):
        root, _, events, result = self.run_installer("exchange-uncertain", payload=True)
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertTrue(list((root / "host").glob(".prepare-backup.*")))
        self.assertTrue(list((root / "tmp").iterdir()))
        payloads = root / "install/share/gemini"
        self.assertEqual(sorted(path.read_text() for path in payloads.glob(".prepare-payload.*/agy")), ["new-agy\n", "old-agy\n"])
        self.assertEqual((root / "service-state").read_text().strip(), "inactive")
        self.assertNotIn("start", events)
        self.assertTrue(any("自动恢复未完成" in event for event in events))

    def test_success_releases_admission_before_initialization(self):
        root, _, events, result = self.run_installer(payload=True)
        self.assertEqual(result.returncode, 0, result.stderr + str(events))
        self.assertIn("initialize", events)
        self.assertEqual(events.count("stop"), 1)
        self.assertEqual((root / "service-state").read_text().strip(), "active")
        self.assertEqual((root / "install/share/gemini/current/agy").read_text(), "new-agy\n")
        self.assertFalse(list((root / "host").glob(".prepare-backup.*")))


if __name__ == "__main__":
    unittest.main()
