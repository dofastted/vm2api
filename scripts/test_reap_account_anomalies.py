#!/usr/bin/env python3
"""Unit tests for scripts/reap-account-anomalies.py and scripts/gemini-host.py orphan RPCs."""

from __future__ import annotations

import importlib.util
import json
import os
import sys
import tempfile
import types
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Dict, List

SCRIPTS_DIR = Path(__file__).resolve().parent


def _load_module(name: str, path: Path) -> types.ModuleType:
    spec = importlib.util.spec_from_file_location(name, str(path))
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


reaper = _load_module("reap_account_anomalies", SCRIPTS_DIR / "reap-account-anomalies.py")
gemini_host = _load_module("gemini_host_module", SCRIPTS_DIR / "gemini-host.py")


class FakePgClient:
    """In-memory mock for PgClient supporting the reaper's SQL queries and transactions."""

    def __init__(
        self,
        *,
        ok_24h_rows: List[Dict[str, Any]] | None = None,
        dead_gemini_health_rows: List[Dict[str, Any]] | None = None,
        undrained_claude_rows: List[Dict[str, Any]] | None = None,
        orphan_account_health_rows: List[Dict[str, Any]] | None = None,
        gemini_health_rows: List[Dict[str, Any]] | None = None,
    ) -> None:
        self.ok_24h_rows = ok_24h_rows or []
        self.dead_gemini_health_rows = dead_gemini_health_rows or []
        self.undrained_claude_rows = undrained_claude_rows or []
        self.orphan_account_health_rows = orphan_account_health_rows or []
        self.gemini_health_rows = gemini_health_rows or []
        self.executed_sql: List[str] = []

    def table_exists(self, table_name: str) -> bool:
        return table_name in {
            "accounts",
            "scheduler_credential_health_states",
            "usage_logs",
            "request_attempts",
        }

    def query_json(self, sql: str) -> List[Dict[str, Any]]:
        if "FROM usage_logs" in sql and "GROUP BY 1" in sql:
            return list(self.ok_24h_rows)
        if "FROM request_attempts" in sql and "GROUP BY 1" in sql:
            return []
        if "FROM usage_logs" in sql and "TOS_VIOLATION" in sql:
            return []
        if "FROM accounts a" in sql and "account_banned" in sql:
            return list(self.undrained_claude_rows)
        if "LEFT JOIN accounts a" in sql and "a.id IS NULL" in sql:
            return list(self.orphan_account_health_rows)
        if "WHERE node_type = 'gemini_env'" in sql and "TOS_VIOLATION" in sql:
            return list(self.dead_gemini_health_rows)
        if "WHERE node_type = 'gemini_env'" in sql:
            return list(self.gemini_health_rows)
        return []

    def execute_sql(self, sql: str) -> str:
        self.executed_sql.append(sql)
        return "COMMIT\n"


class FakeRpcClient:
    def __init__(self, *, available: bool = False) -> None:
        self._available = available
        self.calls: List[tuple[str, Dict[str, Any]]] = []

    def available(self) -> bool:
        return self._available

    def call(self, operation: str, body: Dict[str, Any]):
        self.calls.append((operation, body))
        return 200, {}


def _make_dir_with_file(parent: Path, name: str, content: bytes = b"x" * 128) -> Path:
    d = parent / name
    d.mkdir(parents=True, exist_ok=True)
    (d / "data.bin").write_bytes(content)
    return d


class TestReapAccountAnomalies(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.gemini_dir = self.root / "vm2api-gemini"
        self.gemini_dir.mkdir(parents=True)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def _write_envs(self, envs: Dict[str, Any]) -> Path:
        path = self.gemini_dir / "environments.json"
        path.write_text(json.dumps(envs, indent=2), encoding="utf-8")
        return path

    def test_orphan_dir_detection_and_active_process_guard(self) -> None:
        valid_id = "gemini-aaaaaaaaaaaaaaaaaaaaaaaa"
        orphan_idle = "gemini-bbbbbbbbbbbbbbbbbbbbbbbb"
        orphan_busy = "gemini-cccccccccccccccccccccccc"

        _make_dir_with_file(self.gemini_dir, valid_id, b"v" * 64)
        _make_dir_with_file(self.gemini_dir, orphan_idle, b"i" * 200)
        _make_dir_with_file(self.gemini_dir, orphan_busy, b"b" * 300)
        _make_dir_with_file(self.gemini_dir, "other-dir", b"o" * 50)
        envs = {valid_id: {"id": valid_id, "auth_state": "authorized"}}

        def fake_pid_finder(identifier: str, path: Path) -> List[int]:
            return [4242] if identifier == orphan_busy else []

        eligible, skipped = reaper.scan_gemini_orphan_dirs(
            self.gemini_dir, envs, pid_finder=fake_pid_finder
        )

        self.assertEqual([e["id"] for e in eligible], [orphan_idle])
        self.assertEqual(eligible[0]["size_bytes"], 200)
        self.assertEqual([s["id"] for s in skipped], [orphan_busy])
        self.assertEqual(skipped[0]["reason"], "active_process")
        self.assertEqual(skipped[0]["active_pids"], [4242])

    def test_proc_scan_detects_cmdline_and_cwd(self) -> None:
        fake_proc = self.root / "proc"
        target_dir = _make_dir_with_file(self.gemini_dir, "gemini-111111111111111111111111")

        # Process 9001 references dir in cmdline
        p1 = fake_proc / "9001"
        p1.mkdir(parents=True)
        (p1 / "cmdline").write_bytes(f"python3\x00worker.py\x00{target_dir}\x00".encode())

        # Process 9002 has cwd inside target_dir
        p2 = fake_proc / "9002"
        p2.mkdir(parents=True)
        (p2 / "cmdline").write_bytes(b"sleep\x0060\x00")
        os.symlink(str(target_dir), p2 / "cwd")

        # Process 9003 is unrelated
        p3 = fake_proc / "9003"
        p3.mkdir(parents=True)
        (p3 / "cmdline").write_bytes(b"nginx\x00-g\x00daemon off;\x00")

        pids = reaper.find_active_pids_for_dir(
            "gemini-111111111111111111111111",
            target_dir,
            proc_root=fake_proc,
            use_lsof=False,
        )
        self.assertEqual(pids, [9001, 9002])

    def test_ok_24h_safety_guard_blocks_gemini_and_claude(self) -> None:
        dead_ok = "gemini-dead00000000000000000001"
        dead_zero = "gemini-dead00000000000000000002"
        _make_dir_with_file(self.gemini_dir, dead_ok)
        _make_dir_with_file(self.gemini_dir, dead_zero)

        old_ts = (datetime.now(timezone.utc) - timedelta(hours=100)).isoformat()
        envs = {
            dead_ok: {
                "id": dead_ok,
                "name": "still-serving",
                "auth_state": "authorized",
                "proxy_id": "proxy-1",
                "updated_at": old_ts,
                "account": {"error_code": "gemini_account_suspended"},
            },
            dead_zero: {
                "id": dead_zero,
                "name": "truly-dead",
                "auth_state": "authorized",
                "proxy_id": "proxy-2",
                "updated_at": old_ts,
                "account": {"error_code": "TOS_VIOLATION"},
            },
        }
        self._write_envs(envs)

        pg = FakePgClient(
            ok_24h_rows=[
                {"acc_id": dead_ok, "ok_cnt": 5},
                {"acc_id": "claude-active-ok", "ok_cnt": 12},
            ],
            undrained_claude_rows=[
                {
                    "id": "claude-active-ok",
                    "email": "ok@example.com",
                    "status": "active",
                    "schedulable": 1,
                    "updated_at": old_ts,
                    "health_code": "account_banned",
                },
                {
                    "id": "claude-dead-zero",
                    "email": "dead@example.com",
                    "status": "active",
                    "schedulable": 1,
                    "updated_at": old_ts,
                    "health_code": "credential_revoked",
                },
            ],
        )

        config = reaper.ReaperConfig(dry_run=False, gemini_dir=self.gemini_dir)
        report = reaper.run_reaper(
            config,
            pg=pg,
            rpc=FakeRpcClient(available=False),
            pid_finder=lambda _id, _p: [],
        )

        # Gemini safety guard: dead_ok skipped, dead_zero disabled
        cat2 = report["categories"]["dead_gemini_accounts"]
        self.assertEqual([x["id"] for x in cat2["skipped"]], [dead_ok])
        self.assertEqual(cat2["skipped"][0]["reason"], "ok_24h_nonzero")
        self.assertEqual([x["id"] for x in cat2["applied"]], [dead_zero])

        updated_envs = json.loads((self.gemini_dir / "environments.json").read_text())
        self.assertEqual(updated_envs[dead_ok]["auth_state"], "authorized")
        self.assertEqual(updated_envs[dead_ok]["proxy_id"], "proxy-1")
        self.assertEqual(updated_envs[dead_zero]["auth_state"], "disabled")
        self.assertIsNone(updated_envs[dead_zero]["proxy_id"])

        # Claude safety guard: claude-active-ok skipped, claude-dead-zero disabled
        cat3 = report["categories"]["undrained_claude_accounts"]
        self.assertEqual([x["id"] for x in cat3["skipped"]], ["claude-active-ok"])
        self.assertEqual(cat3["skipped"][0]["reason"], "ok_24h_nonzero")
        self.assertEqual([x["id"] for x in cat3["applied"]], ["claude-dead-zero"])
        self.assertEqual(len(pg.executed_sql), 1)
        self.assertIn("claude-dead-zero", pg.executed_sql[0])
        self.assertNotIn("claude-active-ok", pg.executed_sql[0])

    def test_dry_run_is_immutable_and_apply_requires_confirm(self) -> None:
        orphan_id = "gemini-dddddddddddddddddddddddd"
        orphan_path = _make_dir_with_file(self.gemini_dir, orphan_id, b"z" * 100)
        envs_path = self._write_envs({})
        before_envs = envs_path.read_text()

        # CLI refuses --apply without --confirm
        rc = reaper.main(["--apply", "--gemini-dir", str(self.gemini_dir), "--skip-pg"])
        self.assertEqual(rc, 2)
        self.assertTrue(orphan_path.exists())

        # Dry-run leaves everything untouched and writes no snapshot
        out_json = self.root / "report.json"
        out_md = self.root / "report.md"
        rc = reaper.main(
            [
                "--gemini-dir",
                str(self.gemini_dir),
                "--skip-pg",
                "--output-json",
                str(out_json),
                "--output-md",
                str(out_md),
            ]
        )
        self.assertEqual(rc, 0)
        self.assertTrue(orphan_path.exists())
        self.assertEqual(envs_path.read_text(), before_envs)
        self.assertFalse((self.gemini_dir / ".reaper-snapshots").exists())
        report = json.loads(out_json.read_text())
        self.assertTrue(report["dry_run"])
        self.assertEqual(len(report["categories"]["gemini_orphan_dirs"]["eligible"]), 1)
        self.assertEqual(len(report["categories"]["gemini_orphan_dirs"]["applied"]), 0)
        self.assertIn("DRY-RUN", out_md.read_text())

    def test_apply_writes_rollback_snapshots_and_handles_all_four_categories(self) -> None:
        orphan_idle = "gemini-000000000000000000000001"
        orphan_busy = "gemini-000000000000000000000002"
        dead_expired = "gemini-000000000000000000000003"
        dead_recent = "gemini-000000000000000000000004"

        p_idle = _make_dir_with_file(self.gemini_dir, orphan_idle, b"a" * 256)
        p_busy = _make_dir_with_file(self.gemini_dir, orphan_busy, b"b" * 256)
        p_expired = _make_dir_with_file(self.gemini_dir, dead_expired, b"c" * 512)
        p_recent = _make_dir_with_file(self.gemini_dir, dead_recent, b"d" * 512)

        old_ts = (datetime.now(timezone.utc) - timedelta(hours=120)).isoformat()
        recent_ts = (datetime.now(timezone.utc) - timedelta(hours=2)).isoformat()
        self._write_envs(
            {
                dead_expired: {
                    "id": dead_expired,
                    "name": "expired-dead",
                    "auth_state": "authorized",
                    "proxy_id": "p-1",
                    "updated_at": old_ts,
                },
                dead_recent: {
                    "id": dead_recent,
                    "name": "recent-dead",
                    "auth_state": "authorized",
                    "proxy_id": "p-2",
                    "updated_at": recent_ts,
                },
            }
        )

        pg = FakePgClient(
            dead_gemini_health_rows=[
                {"node_id": dead_expired, "code": "gemini_account_suspended", "source": "infer", "history_json": "[]"},
                {"node_id": dead_recent, "code": "TOS_VIOLATION", "source": "infer", "history_json": "[]"},
            ],
            undrained_claude_rows=[
                {
                    "id": "claude-banned-1",
                    "email": "banned@example.com",
                    "status": "active",
                    "schedulable": 1,
                    "updated_at": old_ts,
                    "health_code": "account_banned",
                }
            ],
            orphan_account_health_rows=[
                {
                    "node_type": "account",
                    "node_id": "deleted-acct-99",
                    "axis": "auth",
                    "scope_kind": "account",
                    "scope_id": "",
                    "channel": "claude",
                    "code": "account_banned",
                    "source": "gateway",
                    "observed_at_ms": 1700000000000,
                    "until_ms": 0,
                    "confirm_deadline_ms": 0,
                    "history_json": "[]",
                    "updated_at": old_ts,
                }
            ],
            gemini_health_rows=[
                {
                    "node_type": "gemini_env",
                    "node_id": "gemini-ghost000000000000000000",
                    "axis": "auth",
                    "scope_kind": "account",
                    "scope_id": "",
                    "channel": "gemini",
                    "code": "gemini_account_suspended",
                    "source": "gateway",
                    "observed_at_ms": 1700000000000,
                    "until_ms": 0,
                    "confirm_deadline_ms": 0,
                    "history_json": "[]",
                    "updated_at": old_ts,
                }
            ],
        )

        config = reaper.ReaperConfig(
            dry_run=False,
            gemini_dir=self.gemini_dir,
            grace_hours=72.0,
            delete_expired_dirs=True,
        )
        report = reaper.run_reaper(
            config,
            pg=pg,
            rpc=FakeRpcClient(available=False),
            pid_finder=lambda ident, _p: [7777] if ident == orphan_busy else [],
        )

        # Verify orphan dirs
        self.assertFalse(p_idle.exists())
        self.assertTrue(p_busy.exists())

        # Verify dead Gemini accounts: expired deleted, recent disabled but dir kept
        self.assertFalse(p_expired.exists())
        self.assertTrue(p_recent.exists())
        final_envs = json.loads((self.gemini_dir / "environments.json").read_text())
        self.assertNotIn(dead_expired, final_envs)
        self.assertEqual(final_envs[dead_recent]["auth_state"], "disabled")
        self.assertIsNone(final_envs[dead_recent]["proxy_id"])

        # Verify snapshots created
        snap_files = report["snapshot_files"]
        self.assertTrue(Path(snap_files["manifest"]).is_file())
        self.assertTrue(Path(snap_files["environments_backup"]).is_file())
        rollback_sql_path = Path(snap_files["rollback_sql"])
        self.assertTrue(rollback_sql_path.is_file())
        rollback_sql = rollback_sql_path.read_text()
        self.assertIn("UPDATE accounts SET status = 'active', schedulable = 1", rollback_sql)
        self.assertIn("claude-banned-1", rollback_sql)
        self.assertIn("deleted-acct-99", rollback_sql)
        self.assertIn("gemini-ghost000000000000000000", rollback_sql)
        self.assertIn("ON CONFLICT", rollback_sql)

        # Verify PG apply transaction
        self.assertEqual(len(pg.executed_sql), 1)
        apply_sql = pg.executed_sql[0]
        self.assertIn("BEGIN;", apply_sql)
        self.assertIn("UPDATE accounts SET status = 'disabled', schedulable = 0", apply_sql)
        self.assertIn("DELETE FROM scheduler_credential_health_states", apply_sql)
        self.assertIn("COMMIT;", apply_sql)


class TestGeminiHostOrphanRpcs(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.host = gemini_host.Host.__new__(gemini_host.Host)
        self.host.directory = self.root
        self.host.environments = {}
        self.host.runs = {}
        self.host.native_sessions = {}
        self.host.daemon_shards = {}
        self.host.terminals = {}

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def test_list_and_reap_orphan_dirs_rpc(self) -> None:
        known_id = "gemini-aaaaaaaaaaaaaaaaaaaaaaaa"
        orphan_safe = "gemini-bbbbbbbbbbbbbbbbbbbbbbbb"
        orphan_active_run = "gemini-cccccccccccccccccccccccc"
        orphan_active_shard = "gemini-dddddddddddddddddddddddd"

        _make_dir_with_file(self.root, known_id, b"1" * 100)
        p_safe = _make_dir_with_file(self.root, orphan_safe, b"2" * 250)
        p_run = _make_dir_with_file(self.root, orphan_active_run, b"3" * 350)
        p_shard = _make_dir_with_file(self.root, orphan_active_shard, b"4" * 450)

        self.host.environments[known_id] = {"id": known_id, "auth_state": "authorized"}
        self.host.runs[orphan_active_run] = {
            "process": types.SimpleNamespace(pid=5555, poll=lambda: None)
        }
        self.host.daemon_shards["shard-0"] = types.SimpleNamespace(
            members={orphan_active_shard}, pid=6666
        )

        # 1. list_orphan_dirs via dispatcher
        listing = self.host._request("list-orphan-dirs", {})
        self.assertEqual(listing["total_count"], 3)
        self.assertEqual(listing["total_bytes"], 250 + 350 + 450)
        by_id = {item["id"]: item for item in listing["orphans"]}
        self.assertFalse(by_id[orphan_safe]["has_active_process"])
        self.assertTrue(by_id[orphan_active_run]["has_active_process"])
        self.assertIn(5555, by_id[orphan_active_run]["active_pids"])
        self.assertTrue(by_id[orphan_active_shard]["has_active_process"])
        self.assertIn(6666, by_id[orphan_active_shard]["active_pids"])

        # 2. reap_orphan_dirs defaults to dry_run=True
        dry_res = self.host._request("reap-orphan-dirs", {})
        self.assertTrue(dry_res["dry_run"])
        self.assertEqual([x["id"] for x in dry_res["reaped"]], [orphan_safe])
        self.assertEqual(len(dry_res["skipped"]), 2)
        self.assertIsNone(dry_res["snapshot_path"])
        self.assertEqual(dry_res["freed_bytes"], 250)
        self.assertTrue(p_safe.exists())

        # 3. reap_orphan_dirs with dry_run=False deletes only safe orphan & writes snapshot
        real_res = self.host._request(
            "reap_orphan_dirs",
            {"dry_run": False, "ids": [known_id, orphan_safe, orphan_active_run]},
        )
        self.assertFalse(real_res["dry_run"])
        self.assertEqual([x["id"] for x in real_res["reaped"]], [orphan_safe])
        self.assertEqual(real_res["freed_bytes"], 250)
        self.assertFalse(p_safe.exists())
        self.assertTrue(p_run.exists())
        self.assertTrue(p_shard.exists())
        self.assertTrue((self.root / known_id).exists())

        skip_reasons = {x["id"]: x["reason"] for x in real_res["skipped"]}
        self.assertEqual(skip_reasons[known_id], "in_environments")
        self.assertEqual(skip_reasons[orphan_active_run], "active_process")

        snap_path = Path(real_res["snapshot_path"])
        self.assertTrue(snap_path.is_file())
        self.assertEqual(snap_path.parent, self.root / ".reaper-snapshots")
        snap_data = json.loads(snap_path.read_text())
        self.assertEqual(snap_data["action"], "reap_orphan_dirs")
        self.assertEqual([c["id"] for c in snap_data["candidates"]], [orphan_safe])

    def test_create_cleans_up_dir_on_non_oserror_before_save(self) -> None:
        req_id = "gemini-eeeeeeeeeeeeeeeeeeeeeeee"
        self.host.ensure_payload = lambda: None
        self.host._apply_env_computer_payload = lambda *_a, **_kw: None
        self.host._sync_account_meta_into_computer_profile = lambda *_a, **_kw: (_ for _ in ()).throw(
            RuntimeError("simulated non-OSError failure before save")
        )
        self.host.save = lambda: None
        self.host.runtime_policy = {}

        body = {
            "id": req_id,
            "name": "failing-env",
            "proxy_id": "proxy-1",
            "proxy_url": "http://203.0.113.10:8080",
            "auth_method": "oauth",
        }
        with self.assertRaises(RuntimeError):
            self.host._request("create", body)

        self.assertNotIn(req_id, self.host.environments)
        self.assertFalse((self.root / req_id).exists())


if __name__ == "__main__":
    unittest.main()
