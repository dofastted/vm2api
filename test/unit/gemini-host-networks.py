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
    def test_installer_fences_replacement_and_releases_before_initialization(self):
        source = (ROOT / "deploy/install.sh").read_text()
        helper = source[source.index("stop_gemini_before_runtime_replace() {"):source.index("\nprepare_gemini_host() (")]
        # Run the actual tail that releases admission after successful restart.
        init = source.index('  if [ -n "$source" ] || [ "$installed" = 1 ]; then')
        release = source[source.rindex('  if [ -n "$swapped_old" ] && [ -d "$swapped_old" ]; then', 0, init):init]
        for stop_fails, cleanup_fails in ((False, False), (True, False), (False, True)):
            with self.subTest(stop=stop_fails, cleanup=cleanup_fails), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                (root / "state").mkdir()
                (root / "host/scripts").mkdir(parents=True)
                (root / "host/scripts/gemini-host.py").write_text("--recover-networks-only\n")
                (root / "unit").write_text("fixture unit")
                # Root/code trust and systemd are mocked; flock is real. The
                # root-owned CLI and real netfilter path have a separate smoke.
                harness = r'''
err() { :; }
stat() { if [[ $1 == -c ]]; then echo 0:600:1; else command stat "$@"; fi; }
systemctl() { echo stop; return "$STOP_FAILS"; }
python3() {
  if [[ $1 == -I ]]; then echo cleanup; return "$CLEANUP_FAILS"; fi
  cat >/dev/null
}
stop_gemini_before_runtime_replace "$ROOT/host" "$ROOT/unit" "python3 --state $ROOT/state --uid-base 29000" || exit 1
echo replace
if flock -s -n "$ROOT/state/maintenance.lock" true; then exit 2; fi
swapped_old=""
'''
                harness += release
                harness += '\nflock -s -n "$ROOT/state/maintenance.lock" true || exit 3\necho initialize\n'
                result = subprocess.run(
                    ["bash", "-c", helper + harness], text=True, capture_output=True,
                    env={**os.environ, "ROOT": str(root), "STOP_FAILS": str(int(stop_fails)), "CLEANUP_FAILS": str(int(cleanup_fails))},
                )
                if stop_fails:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(result.stdout.splitlines(), ["stop"])
                elif cleanup_fails:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(result.stdout.splitlines(), ["stop", "cleanup"])
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(result.stdout.splitlines(), ["stop", "cleanup", "replace", "initialize"])


if __name__ == "__main__":
    unittest.main()
