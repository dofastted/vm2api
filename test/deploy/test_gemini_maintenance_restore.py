"""A failed maintenance job must give the host back the egress program it had.

The pinned egress changes between releases, so the running host copy no longer
matches the new daemon's pin. Root-owned paths are required, so CI runs this file
with sudo. Offline: inert egress bytes, no service manager, network or real CLI.
"""

import importlib.util
import json
import os
from pathlib import Path
import stat
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("gemini_smoke", HERE / "gemini-maintenance-smoke.py")
assert spec and spec.loader
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)

# Different lengths, so restoring also covers "larger than the new pin" and back.
GO = b"previous Go egress fixture, never executed, and the longer of the two\n"
RUST = b"Rust egress fixture, never executed\n"


@unittest.skipIf(os.geteuid() != 0, "root-owned path trust checks need sudo")
class RestoreEgressTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="gemini-restore-", dir="/root")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.addCleanup(os.umask, os.umask(0o077))
        self.broker = smoke.load_broker()
        tools = self.root / "fixture-tools"
        tools.mkdir()
        for name in ("ip", "nft", "setpriv", "bwrap", "curl", "openvt"):
            (tools / name).write_text("#!/bin/sh\nexit 99\n")
            (tools / name).chmod(0o755)
        path = str(tools) + ":" + self.broker.SYSTEM_ENV["PATH"]
        # The CI runner's own AppArmor policy is not part of this fixture.
        for patcher in (
            patch.dict(self.broker.SYSTEM_ENV, {"PATH": path}),
            patch.object(self.broker.Maintenance, "apparmor_userns_restricted", lambda _: False),
        ):
            patcher.start()
            self.addCleanup(patcher.stop)
        self.source = smoke.make_source(
            self.root, "payload", smoke.PINNED, "1.5.9", b"native ABI"
        )

    def bundle(self, name, egress, source=None):
        parent = self.root / name
        parent.mkdir()
        bundle, release = smoke.make_bundle(parent, source or self.source, self.broker)
        manifest = bundle / "deploy/payload.json"
        value = json.loads(manifest.read_bytes())
        value["files"][0].update(size=len(egress), sha256=smoke.sha(egress))
        smoke.write_json(manifest, value)
        return bundle, release

    def installed(self, old, new):
        """A working host on the old pin, then the panel moves the app to the new one."""
        fixture = smoke.Fixture(self.root, self.broker, direct=True)
        old_bundle, release = self.bundle("old", old)
        fixture.egress.write_bytes(old)
        daemon = fixture.daemon(old_bundle)
        with fixture.serve(daemon):
            fixture.job("install", release)
        fixture.redeemed(self.source)
        fixture.egress.write_bytes(new)
        new_bundle, _ = self.bundle("new", new)
        return fixture, new_bundle

    def host_state(self, fixture):
        egress = fixture.runtime / "bin/kin-egress"
        return (
            egress.read_bytes() if egress.exists() else None,
            stat.S_IMODE(egress.stat().st_mode) if egress.exists() else None,
            fixture.unit.read_bytes(),
            fixture.activation.read_bytes() if fixture.activation.exists() else None,
        )

    def crash_after_apply(self, fixture, bundle):
        """Kill the daemon once the new inputs are applied and before they commit."""
        child = os.fork()
        if child == 0:
            try:
                daemon = fixture.daemon(bundle)
                daemon.job = {"phase": "checking"}
                fixture.service.start = lambda: os._exit(71)
                with daemon.maintenance_lock():
                    daemon.operate("recover", None, fixture.service.info())
            finally:
                os._exit(1)
        _, result = os.waitpid(child, 0)
        self.assertEqual(os.waitstatus_to_exitcode(result), 71)
        self.assertTrue(fixture.pending.is_file())

    def failed_job_restores(self, old, new):
        fixture, _ = self.installed(old, new)
        newer = smoke.make_source(self.root, "newer", smoke.NEWER, "1.6.0", b"newer ABI")
        bundle, release = self.bundle("upgrade", new, newer)
        before = (self.host_state(fixture), fixture.manifest())
        self.assertEqual(before[0][0], old)
        daemon = fixture.daemon(bundle)
        with fixture.serve(daemon):
            fixture.service.fail_next_start = True
            fixture.job("update_native", release, "service_start_failed")
            self.assertEqual((self.host_state(fixture), fixture.manifest()), before)
            self.assertTrue(fixture.service.active)
            self.assertFalse(fixture.pending.exists())

            fixture.job("update_native", release)
            self.assertEqual(self.host_state(fixture)[0], new)
            # The rollback backup keeps no copy of the replaced program.
            self.assertTrue((daemon.backup / "good.json").is_file())
            for name in ("runtime/bin/kin-egress", "egress-previous", "egress.json"):
                self.assertFalse((daemon.backup / "before" / name).exists(), name)
            fixture.redeemed(newer)
            fixture.job("rollback")
        self.assertEqual(self.host_state(fixture)[0], new)
        self.assertEqual(fixture.manifest(), before[1])

    def test_failed_go_to_rust_upgrade_keeps_go(self):
        self.failed_job_restores(GO, RUST)

    def test_failed_rust_to_go_change_keeps_rust(self):
        self.failed_job_restores(RUST, GO)

    def test_restarted_daemon_restores_the_old_binary(self):
        fixture, bundle = self.installed(GO, RUST)
        before = self.host_state(fixture)
        self.crash_after_apply(fixture, bundle)
        self.assertEqual(self.host_state(fixture)[0], RUST)
        daemon = fixture.daemon(bundle)
        # Older daemons pin-check this path while restoring and would never finish.
        self.assertFalse((daemon.transaction / "before/runtime/bin/kin-egress").exists())
        daemon.finish_transaction()
        self.assertEqual(self.host_state(fixture), before)
        self.assertFalse(fixture.pending.exists())

    def test_upgraded_daemon_finishes_a_job_cut_short_on_the_old_pin(self):
        fixture, bundle = self.installed(GO, GO)
        before = self.host_state(fixture)
        self.crash_after_apply(fixture, bundle)
        upgraded, _ = self.bundle("upgraded", RUST)
        fixture.egress.write_bytes(RUST)
        fixture.daemon(upgraded).finish_transaction()
        self.assertEqual(self.host_state(fixture), before)
        self.assertFalse(fixture.pending.exists())

    def test_altered_backup_is_not_installed(self):
        fixture, bundle = self.installed(GO, RUST)
        self.crash_after_apply(fixture, bundle)
        daemon = fixture.daemon(bundle)
        saved = daemon.transaction / "before/egress-previous"
        saved.write_bytes(b"X" * len(GO))
        with self.assertRaises(ValueError):
            daemon.finish_transaction()
        self.assertEqual(self.host_state(fixture)[0], RUST)
        self.assertTrue(fixture.pending.is_file())

    def test_unchanged_pin_keeps_the_copy_older_daemons_expect(self):
        fixture, bundle = self.installed(RUST, RUST)
        before = self.host_state(fixture)
        self.crash_after_apply(fixture, bundle)
        daemon = fixture.daemon(bundle)
        self.assertTrue((daemon.transaction / "before/runtime/bin/kin-egress").is_file())
        daemon.finish_transaction()
        self.assertEqual(self.host_state(fixture), before)

    def test_new_binary_is_still_pin_checked(self):
        fixture, bundle = self.installed(GO, RUST)
        fixture.egress.write_bytes(b"not the pinned program\n")
        before = self.host_state(fixture)
        with fixture.serve(fixture.daemon(bundle)):
            fixture.job("recover", error="egress_pin_mismatch")
        self.assertEqual(self.host_state(fixture), before)


if __name__ == "__main__":
    unittest.main()
