"""Exercise normal update/rollback transactions against real temporary files."""

import hashlib
import importlib.util
import json
from pathlib import Path
import shutil
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("gemini_maintenance", ROOT / "scripts/gemini-maintenance.py")
maintenance = importlib.util.module_from_spec(spec)
spec.loader.exec_module(maintenance)


class NormalTransactionOrderTests(unittest.TestCase):
    def run_transaction(self, action, *, cleanup_fails=False):
        temporary = tempfile.TemporaryDirectory(prefix="gemini-normal-transaction-")
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        broker = maintenance.Maintenance.__new__(maintenance.Maintenance)
        for name in ("install", "bundle", "runtime", "state"):
            setattr(broker, name, root / name)
            getattr(broker, name).mkdir()
        broker.current = broker.install / "share/gemini/current"
        broker.transaction = broker.current.parent / ".maintenance-transaction"
        broker.backup = broker.current.parent / ".maintenance-rollback"
        broker.unit = root / "unit"
        broker.activation = broker.state / "activation"
        broker.pending = broker.state / "maintenance.pending"
        broker.runtime_socket = root / "control.sock"
        broker.crag_bundle = True
        broker.release = None
        broker.pins = {"manifest.json": {"sha256": "a" * 64}}
        broker.current.mkdir(parents=True)
        (broker.current / "manifest.json").write_bytes(b'{"version":"0.3.0"}')
        broker.activation.write_bytes(b"current activation")
        (broker.state / "environments.json").write_bytes(b"{}")

        def unit(uid):
            return (
                f"[Service]\nExecStart=/usr/bin/python3 -I {broker.runtime}/scripts/gemini-host.py "
                f"--state {broker.state} --payload {broker.current} --public-key {root}/key "
                f"--egress {broker.runtime}/bin/kin-egress --socket {broker.runtime_socket} "
                f"--gateway-group root --uid-base {uid}\n"
            ).encode()

        before, target_unit = unit(29000), unit(31000)
        broker.unit.write_bytes(before)
        (broker.backup / "before").mkdir(parents=True)
        (broker.backup / "before/unit").write_bytes(target_unit)
        (broker.backup / "before/activation").write_bytes(b"previous activation")
        (broker.backup / "payload").mkdir()
        (broker.backup / "payload/manifest.json").write_bytes(b'{"version":"0.2.0"}')
        previous_digest = hashlib.sha256((broker.backup / "payload/manifest.json").read_bytes()).hexdigest()
        (broker.backup / "good.json").write_text(json.dumps({"digest": previous_digest}))
        egress = b"pinned egress fixture"
        broker.egress_pin = {"size": len(egress), "sha256": hashlib.sha256(egress).hexdigest()}
        for tree, version in ((broker.runtime, "current"), (broker.bundle, "updated"),
                              (broker.backup / "before/runtime", "previous")):
            for relative in maintenance.RUNTIME_FILES:
                file = tree / relative
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes(egress if relative == "bin/kin-egress" else f"{version}:{relative}".encode())
        originals = {path: path.read_bytes() for path in broker.runtime.rglob("*") if path.is_file()}
        originals.update({broker.unit: before, broker.activation: broker.activation.read_bytes(),
                          broker.current / "manifest.json": (broker.current / "manifest.json").read_bytes()})
        events = []
        phase = ""
        stopped = False
        cleaned = False

        def stop():
            nonlocal stopped
            events.append("stop")
            stopped = True

        def start():
            self.assertTrue(cleaned)
            events.append("start")

        broker.service = SimpleNamespace(stop=stop, start=start, reload=lambda: events.append("reload"))

        def set_phase(value):
            nonlocal phase
            phase = value

        def verify_existing(payload, _unit, runtime=None):
            data = (payload / "manifest.json").read_bytes()
            return {"digest": hashlib.sha256(data).hexdigest(), "version": json.loads(data)["version"],
                    "cli_version": "1.5.9", "key": root / "key", "verifier_root": runtime or broker.bundle,
                    "members": {"craggemini": "native fixture", "libagy_bridge.so": "bridge fixture"}}

        def stage_release(_release):
            candidate = broker.transaction / "payload"
            candidate.mkdir()
            (candidate / "manifest.json").write_bytes(b'{"version":"0.4.0"}')
            info = verify_existing(candidate, None)
            return broker.bundle, info["digest"], info["members"]

        def stage_verified(payload, _key, _verifier, *, dest):
            shutil.copytree(payload, dest)

        original_cleanup = broker.recover_runtime_networks

        def cleanup(config):
            nonlocal cleaned
            self.assertEqual(config, before, "cleanup must use the running unit, not the target unit")
            self.assertTrue(stopped, "cleanup ran before service stop")
            self.assertIn(phase, ("applying", "restoring"))
            self.assertTrue(all(path.read_bytes() == value for path, value in originals.items()),
                            "cleanup ran after live files/payload were replaced")
            events.append("cleanup")
            original_cleanup(config)
            cleaned = True

        def command(argv, _timeout, code):
            self.assertEqual(code, "network_recovery_failed")
            self.assertEqual(argv, ["/usr/bin/python3", "-I", str(broker.bundle / "scripts/gemini-host.py"),
                                   "--recover-networks-only", "--state", str(broker.state), "--uid-base", "29000"])
            if cleanup_fails:
                raise maintenance.fail(code)

        original_exchange, original_copy, original_atomic = maintenance.exchange, maintenance.copy_file, maintenance.atomic_file

        def replacing(kind):
            self.assertTrue(stopped, f"{kind} replaced before service stop")
            self.assertTrue(cleaned, f"{kind} replaced before network cleanup")
            events.append(kind)

        def exchange(left, right):
            if broker.current in (left, right):
                replacing("payload")
            original_exchange(left, right)

        def copy(source, target, mode, **kwargs):
            if broker.runtime in target.parents:
                replacing("runtime")
            original_copy(source, target, mode, **kwargs)

        def atomic(target, data, mode=0o600):
            if target in (broker.unit, broker.activation):
                replacing("unit" if target == broker.unit else "activation")
            original_atomic(target, data, mode)

        # Run the real operate, prepare_runtime, apply_inputs, journal and
        # finish_transaction methods. Mock only host ownership, system service
        # calls, artifact verification/downloads and the selected cleanup error.
        # copy_file, renameat2 exchange and atomic file writes remain real.
        with (
            patch.object(maintenance, "require_root", side_effect=lambda path, _kind: path.stat()),
            patch.object(maintenance, "open_regular", side_effect=lambda path, _limit, **kw: path.open("rb")),
            patch.object(maintenance, "command", side_effect=command),
            patch.object(maintenance, "exchange", side_effect=exchange),
            patch.object(maintenance, "copy_file", side_effect=copy),
            patch.object(maintenance, "atomic_file", side_effect=atomic),
            patch.object(broker, "phase", side_effect=set_phase),
            patch.object(broker, "verify_existing", side_effect=verify_existing),
            patch.object(broker, "verify", side_effect=stage_verified),
            patch.object(broker, "resolve_release", return_value={"id": "new", "version": "0.4.0", "cli_version": "1.5.9", "pinned": False}),
            patch.object(broker, "stage_release", side_effect=stage_release),
            patch.object(broker, "prepare_apparmor", return_value=False),
            patch.object(broker, "assess_agy_patch", return_value=("pass", None)),
            patch.object(broker, "ensure_staged_agy_patched", return_value=False),
            patch.object(broker, "write_unit", side_effect=lambda data, default=None, **kw: target_unit if default else data),
            patch.object(broker, "recover_runtime_networks", side_effect=cleanup),
        ):
            if cleanup_fails:
                with self.assertRaises(maintenance.Failure) as error:
                    broker.operate(action, None, {"ActiveState": "active", "FragmentPath": str(broker.unit)})
                self.assertEqual(error.exception.code, "gemini_maintenance_network_recovery_failed")
            else:
                broker.operate(action, None, {"ActiveState": "active", "FragmentPath": str(broker.unit)})

        return broker, events, originals, target_unit

    def test_normal_update_and_rollback_clean_before_replacing_live_inputs(self):
        for action in ("update_cli", "update_native", "rollback"):
            with self.subTest(action=action):
                broker, events, _, target_unit = self.run_transaction(action)
                self.assertEqual(events, ["stop", "cleanup", "payload"] +
                                 ["runtime"] * len(maintenance.RUNTIME_FILES) + ["unit", "activation", "reload", "start"])
                version = "previous" if action == "rollback" else "updated"
                for relative in maintenance.RUNTIME_FILES:
                    if relative != "bin/kin-egress":
                        self.assertEqual((broker.runtime / relative).read_bytes(), f"{version}:{relative}".encode())
                self.assertEqual(json.loads((broker.current / "manifest.json").read_bytes())["version"],
                                 "0.2.0" if action == "rollback" else "0.4.0")
                self.assertEqual(broker.unit.read_bytes(), target_unit)
                self.assertFalse(broker.pending.exists())
                self.assertFalse(broker.transaction.exists())
                self.assertEqual(json.loads((broker.backup / "payload/manifest.json").read_bytes())["version"], "0.3.0")

    def test_normal_cleanup_failure_preserves_live_inputs_and_pending_transaction(self):
        for action in ("update_cli", "update_native", "rollback"):
            with self.subTest(action=action):
                broker, events, originals, _ = self.run_transaction(action, cleanup_fails=True)
                self.assertEqual(events, ["stop", "cleanup", "stop", "cleanup"])
                self.assertTrue(all(path.read_bytes() == value for path, value in originals.items()))
                self.assertTrue(broker.transaction.exists())
                self.assertTrue(broker.pending.exists())
                self.assertFalse(json.loads(broker.pending.read_bytes())["committed"])


if __name__ == "__main__":
    unittest.main()
