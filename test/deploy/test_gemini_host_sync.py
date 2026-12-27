"""`sync_host`: which requests the maintenance daemon accepts and how it replaces the scripts
of the runtime service.

Replacing the daemon itself needs systemd: gemini-host-sync-systemd-smoke.py. Root-owned paths
are required, so CI runs this file with sudo.
"""

import importlib.util
import os
from pathlib import Path
import shutil
import time
import unittest

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("gemini_restore", HERE / "test_gemini_maintenance_restore.py")
assert spec and spec.loader
restore = importlib.util.module_from_spec(spec)
spec.loader.exec_module(restore)
smoke = restore.smoke

VERSION = "2.0.300"
HOST_SCRIPT = "scripts/gemini-host.py"


@unittest.skipIf(os.geteuid() != 0, "root-owned path trust checks need sudo")
class HostSyncTests(unittest.TestCase):
    setUp = restore.RestoreEgressTests.setUp

    def bundle(self, name, change=b""):
        parent = self.root / name
        parent.mkdir()
        bundle, release = smoke.make_bundle(parent, self.source, self.broker)
        (bundle / "VERSION").write_text(VERSION + "\n")
        with (bundle / HOST_SCRIPT).open("ab") as script:
            script.write(change)
        return bundle, release

    def host(self):
        """A host whose maintenance bundle is one release ahead of the runtime scripts."""
        fixture = smoke.Fixture(self.root, self.broker)
        fixture.service._probe_runtime_busy = lambda: fixture.service.busy
        old, release = self.bundle("old")
        with fixture.serve(fixture.daemon(old)):
            fixture.job("install", release)
        fixture.redeemed(self.source)
        new, _ = self.bundle("new", b"# next release\n")
        # An installed daemon runs from the bundle its configuration names.
        patcher = restore.patch.object(self.broker, "_SCRIPT_DIR", new / "scripts")
        patcher.start()
        self.addCleanup(patcher.stop)
        return fixture, new

    def sync(self, fixture, version=VERSION, **extra):
        status, answer = fixture.http(
            "/jobs", {"action": "sync_host", "version": version, **extra}
        )
        return status, answer.get("code")

    def settled(self, fixture):
        def last():
            sync = fixture.status()["host_sync"]
            return sync if not sync["last"] or sync["last"]["status"] != "running" else None

        return smoke.await_condition(last)

    def test_scripts_wait_for_an_idle_host_and_keep_the_kernel(self):
        fixture, bundle = self.host()
        script, before = fixture.runtime / HOST_SCRIPT, fixture.manifest()
        old = script.read_bytes()
        service = fixture.service
        stops = []
        service.stop = lambda: stops.append(1) or setattr(service, "active", False)
        with fixture.serve(fixture.daemon(bundle)):
            self.assertEqual(fixture.status()["host_sync"]["runtime"], "pending")
            service.busy = True
            self.assertEqual(self.sync(fixture), (409, "gemini_maintenance_busy"))
            # A request that arrives after the first look must win as well.
            service._probe_runtime_busy = lambda: False
            self.assertEqual(self.sync(fixture)[0], 202)
            waiting = smoke.await_condition(
                lambda: (s := fixture.status()["host_sync"])["last"] is None and s
            )
            self.assertEqual(waiting["runtime"], "pending")
            self.assertEqual((script.read_bytes(), stops, service.active), (old, [], True))

            service.busy = False
            service.fail_next_start = True
            self.assertEqual(self.sync(fixture)[0], 202)
            failed = self.settled(fixture)
            self.assertEqual(
                (failed["runtime"], failed["last"]["error_code"]),
                ("pending", "gemini_maintenance_service_start_failed"),
            )
            self.assertEqual((script.read_bytes(), service.active), (old, True))

            self.assertEqual(self.sync(fixture)[0], 202)
            done = self.settled(fixture)
            self.assertEqual((done["runtime"], done["last"]["status"]), ("current", "completed"))
            self.assertEqual(done["last"]["attempts"], 2)
            # Control planes before this action reject a job they do not know.
            self.assertIsNone(fixture.status()["job"])
        self.assertEqual(script.read_bytes(), (bundle / HOST_SCRIPT).read_bytes())
        self.assertEqual(fixture.manifest(), before)

    def test_replaced_files_count_only_once_the_service_runs_them(self):
        fixture, bundle = self.host()
        daemon = fixture.daemon(bundle)
        shutil.copyfile(bundle / HOST_SCRIPT, fixture.runtime / HOST_SCRIPT)
        info = {"ActiveState": "active", "ExecMainStartTimestampMonotonic": "1"}
        self.assertEqual(daemon.runtime_state(info), "pending")
        started = str(int(time.monotonic() * 1e6) + 10**6)
        self.assertEqual(
            daemon.runtime_state({**info, "ExecMainStartTimestampMonotonic": started}), "current"
        )

    def test_a_swap_cut_short_is_undone_by_the_next_daemon(self):
        fixture, bundle = self.host()
        script = fixture.runtime / HOST_SCRIPT
        old = script.read_bytes()
        child = os.fork()
        if child == 0:
            try:
                daemon = fixture.daemon(bundle)
                daemon.job = {"phase": "checking"}
                daemon.write_sync_record(
                    {"version": VERSION, "stage": "runtime", "status": "running"}
                    | {"error_code": None, "attempts": 1, "at": 1}
                )
                fixture.service.start = lambda: os._exit(71)
                daemon.operate_force("sync_host", None, interrupt=False)
            finally:
                os._exit(1)
        self.assertEqual(os.waitstatus_to_exitcode(os.waitpid(child, 0)[1]), 71)
        self.assertTrue(fixture.pending.exists())
        self.assertNotEqual(script.read_bytes(), old)
        daemon = fixture.daemon(bundle)
        daemon.recover_interrupted_sync()
        self.assertFalse(fixture.pending.exists())
        self.assertEqual((script.read_bytes(), fixture.service.active), (old, True))
        last = daemon.snapshot()["host_sync"]["last"]
        self.assertEqual(
            (last["status"], last["error_code"]), ("failed", "gemini_maintenance_sync_interrupted")
        )

    def test_a_newer_release_comes_from_the_official_repository_only(self):
        fixture, bundle = self.host()
        commands, runs, real = [], [], self.broker.command

        def command(argv, *args, **kwargs):
            commands.append(argv)
            if not argv[0].endswith("curl"):
                return real(argv, *args, **kwargs)
            Path(argv[argv.index("--output") + 1]).write_text("sync-gemini-maintenance\n")

        fixture.service.start_host_sync = lambda *args: runs.append(args)
        fixture.service.host_sync_state = lambda: (False, 12)
        with (
            restore.patch.object(self.broker, "MAINTENANCE_ROOT", self.root),
            restore.patch.object(self.broker, "command", command),
            restore.patch.dict(os.environ, {"VM2API_GITHUB_REPO": "someone/fork"}),
            fixture.serve(fixture.daemon(bundle)),
        ):
            for attempt in (1, 2):
                self.assertEqual(self.sync(fixture, "2.0.301")[0], 202)
                last = self.settled(fixture)["last"]
                self.assertEqual(
                    (last["error_code"], last["attempts"]),
                    ("gemini_maintenance_sync_apply_failed", attempt),
                )
        urls = {word for argv in commands for word in argv if "://" in word}
        self.assertEqual(
            urls, {"https://raw.githubusercontent.com/dofastted/vm2api/v2.0.301/deploy/install.sh"}
        )
        self.assertEqual({run[1:] for run in runs}, {("2.0.301", fixture.install)})

    def test_refusals(self):
        fixture, bundle = self.host()
        invalid = (400, "gemini_maintenance_invalid_request")
        with fixture.serve(fixture.daemon(bundle)):
            for version in ("2.0.301-rc.1", "v2.0.301", "../x", "https://example.org", "2.0.301\n", 2, None):
                self.assertEqual(self.sync(fixture, version), invalid, version)
            for extra in ({"force": True}, {"url": "https://example.org"}, {"release_id": "x"}):
                self.assertEqual(self.sync(fixture, "2.0.301", **extra), invalid, extra)
            self.assertEqual(
                self.sync(fixture, "2.0.299"), (409, "gemini_maintenance_sync_downgrade_blocked")
            )
            (bundle / "REPOSITORY").write_text("someone/fork\n")
            self.assertEqual(
                self.sync(fixture, "2.0.301"), (409, "gemini_maintenance_sync_fork_install")
            )
            (bundle / "REPOSITORY").unlink()
            (fixture.install / ".git").mkdir()
            self.assertEqual(
                self.sync(fixture, "2.0.301"), (409, "gemini_maintenance_sync_source_install")
            )
            (fixture.install / ".git").rmdir()
            # Started from a copy that is not the bundle's code: nobody knows what is newer.
            self.broker._SCRIPT_DIR = smoke.REPO / "scripts"
            self.assertEqual(
                self.sync(fixture, "2.0.301"), (409, "gemini_maintenance_sync_version_unknown")
            )
            self.assertNotIn("host_bundle_version", fixture.status())
        self.assertFalse((fixture.state / "host-sync.json").exists())


if __name__ == "__main__":
    unittest.main()
