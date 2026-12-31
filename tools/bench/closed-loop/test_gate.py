from contextlib import redirect_stderr
import io
import json
import runpy
import subprocess
import sys
import unittest
from unittest.mock import Mock, patch

import cases
import faults
import gate
import impact
import lab
import run
from gate import check_state, client_checks, compare, decode


class GateTests(unittest.TestCase):
    def test_ci_requires_the_complete_local_quick_set_and_the_transferred_binary(self):
        import ci_report

        rows = [dict(case=case, errors=[], state={"board": "local"}) for case in cases.QUICK]
        data = dict(board="local", tier="quick", identity="sha256:abc", seconds=42.5, passed=40, results=rows)
        self.assertEqual(ci_report.project(data, 0, "sha256:abc")["outcome"], "passed")
        for change in (
            {"board": "redis"},
            {"tier": "full"},
            {"identity": "sha256:def"},
            {"passed": 39},
            {"results": rows[1:]},
            {"results": rows[1:] + [rows[1]]},
            {"results": [{**rows[0], "state": {"board": "redis"}}, *rows[1:]]},
        ):
            with self.subTest(fields=list(change)), self.assertRaises(ValueError):
                ci_report.project({**data, **change}, 0, "sha256:abc")
        for code in (1, 2):
            with self.assertRaises(ValueError):
                ci_report.project(data, code, "sha256:abc")

    def test_ci_publishes_case_and_numeric_difference_without_freeform_payloads(self):
        import ci_report

        secret = "Authorization: Bearer fake-private-value\n::warning::injected"
        rows = [dict(case=case, errors=[], state={"board": "local"}) for case in cases.QUICK]
        difference = "PG.api_keys.cost expected 4710000, received 6960000"
        row = next(row for row in rows if row["case"] == "claude-short")
        row.update(
            errors=[difference, f"client.text expected 'ok', received {secret}", secret],
            client=secret,
            replay=secret,
            logs=secret,
            debit={"cost": 6960000, "env": secret},
        )
        data = dict(
            board="local", tier="quick", identity="sha256:abc", seconds=42.5, passed=39, results=rows, env=secret
        )
        report = ci_report.project(data, 1, "sha256:abc")
        self.assertEqual(report["outcome"], "failed")
        summary = ci_report.summary(report)
        self.assertIn("39/40", summary)
        self.assertIn("claude-short", summary)
        self.assertIn(difference, summary)
        self.assertIn("client.text", summary)
        self.assertNotIn("fake-private-value", json.dumps(report) + summary)
        self.assertNotIn("::warning::", json.dumps(report) + summary)
        with self.assertRaises(ValueError):
            ci_report.project(data, 0, "sha256:abc")

    def test_lease_observations_are_ordered_by_redis_time_across_boards(self):
        delayed = [
            (mode, {"case": "lease", "clock": {"now": start, "oldest": start, "key_ms": 359000}})
            for mode, start in (("local", 1000), ("redis", 1005))
        ]
        plan = impact.ttl_schedule(delayed)
        self.assertEqual(
            [(mode, phase) for _, mode, _, phase in plan],
            [("local", "before-lease"), ("redis", "before-lease"), ("local", "after-lease"), ("redis", "after-lease")],
        )
        self.assertTrue(
            all(at + 4 < row["clock"]["oldest"] + 300 for at, _, row, phase in plan if phase == "before-lease")
        )

    def test_background_wal_sync_alone_does_not_prove_gateway_wait(self):
        background = "75|walwriter|WalSync"
        client = "111|client backend|WALWrite"
        runner = Mock()
        runner.pg_cmd.side_effect = ["", "75 1000", "", "75 1000 4010 0"]
        runner.sql.side_effect = [background, background + "\n" + client]
        runner.ask.side_effect = [{"sent": True}, {"pending": True, "calls": 0}, {"arrived": True}]
        evidence = {}
        with patch.object(faults.time, "sleep"):
            faults.send_while_blocked(runner, "slow-disk", None, evidence)
        self.assertEqual(evidence["wal_waiters"], [background, client])
        self.assertEqual(evidence["wal_samples"], [[background], [background, client]])
        self.assertEqual(runner.ask.call_count, 3)

    def test_multiarch_tag_keeps_runnable_index_id(self):
        with patch.object(run, "docker", side_effect=["index", "child amd64"]) as inspect:
            self.assertEqual(run.resolve_image("image:tag", "amd64"), ("index", "child", "amd64"))
            self.assertEqual(inspect.call_args.args[-1], "index")
        with patch.object(run, "docker", side_effect=["index", "child arm64"]), self.assertRaises(RuntimeError):
            run.resolve_image("image:tag", "amd64")

    def test_board_defaults_and_explicit_replays(self):
        self.assertEqual(run.boards_for("quick", None), ("local",))
        for tier in ("full", "image"):
            self.assertEqual(run.boards_for(tier, None), ("local", "redis"))
            self.assertEqual(run.boards_for(tier, "redis"), ("redis",))
        self.assertNotIn("KIN_EXECUTION_BOARD", lab.board_env("local", "slot-queue"))
        self.assertEqual(lab.board_env("redis", "slot-queue")["KIN_EXECUTION_MATCH"], "queue")

    def test_local_release_requires_live_scheduler_observations(self):
        state = dict(board="local", epochs=None, holds=[], reservations=0, releases=0)
        state.update({"6379": {}, "6380": {}})
        with self.assertRaises((KeyError, RuntimeError)):
            check_state(state)
        state["scheduler"] = dict(
            active_leases=0, active_session_gates=0, global_queue_depth=0, inflight=0, session_waiters=0
        )
        self.assertEqual(check_state(state), [])
        for k in state["scheduler"]:
            self.assertTrue(check_state({**state, "scheduler": {**state["scheduler"], k: 1}}))
        self.assertTrue(check_state({**state, "6380": {"loop::{execution}:v1:owners": ["hash", 1]}}))
        self.assertTrue(check_state({**state, "board": "redis"}))

    def test_cli_observation_errors_are_environment_failures(self):
        for exc in (KeyError, IndexError, TypeError):
            with (
                self.subTest(exc=exc),
                patch.object(sys, "argv", ["run.py", "--image", "fixture"]),
                patch.object(subprocess, "run", side_effect=exc("missing observation")),
                redirect_stderr(io.StringIO()),
            ):
                with self.assertRaises(SystemExit) as exit_code:
                    runpy.run_path(run.__file__, run_name="__main__")
                self.assertEqual(exit_code.exception.code, 2)

    def test_termination_during_container_creation_still_removes_volume(self):
        script = """
import os, runpy, signal, subprocess, sys
from unittest.mock import patch
def fake(command, **kwargs):
    if command[1] == 'image':
        return subprocess.CompletedProcess(command, 0, 'image-id amd64')
    if command[1] == 'run':
        os.kill(os.getpid(), signal.SIGTERM)
        return subprocess.CompletedProcess(command, 0, 'created')
    if command[1:]==['rm','-fv','created']:
        print('removed')
        return subprocess.CompletedProcess(command, 0, 'created')
    raise AssertionError(command[1])
sys.argv = ['run.py','--image','fixture']
with patch.object(subprocess,'run',fake):
    runpy.run_path('run.py',run_name='__main__')
"""
        proc = subprocess.run(
            [sys.executable, "-B", "-c", script], cwd=run.HERE, text=True, capture_output=True, timeout=5
        )
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn("removed", proc.stdout)

    def test_idle_counters_do_not_prove_live_batch_persisted(self):
        stats = {**dict.fromkeys(lab.BUSY, 0), **dict.fromkeys(lab.CONNECTED, True)}
        pending = {
            "usage": [{"request_id": "expired"}, {"request_id": "current"}],
            "6379": {"loop:live:req:current": ["string", "present"]},
            "6380": {"loop:live:sess:conc:current": ["string", "1"]},
            "unresolved": [],
        }
        cache = {"loop:live:recent:req:current": {"request_id": "current", "in_flight": False}}
        published = {**pending, "6379": cache}
        complete = {**published, "6380": {}}
        runner = Mock()
        runner.snapshot.side_effect = [pending, published, complete]
        with patch.object(run, "ask", return_value={"stats": stats, "old": None}), patch.object(run.time, "sleep"):
            after, final = run.Lab.drain(runner, {"usage": [{"request_id": "expired"}]})
        self.assertEqual(after, complete)
        self.assertEqual(final["live_pending"], [["current"], ["state:session"]])

    def test_protocol_pairs(self):
        for provider in ("openai", "codex", "gemini", "claude"):
            for mode in ("sse", "json"):
                for step in ("tool", "resume", "windows"):
                    name = f"{provider}-{step}-{mode}"
                    self.assertIn(name, cases.CASES)
                    self.assertEqual(cases.CASES[name][1], mode == "sse")

    def test_wire_boundaries(self):
        self.assertTrue(hasattr(lab, "fragments"), "SSE is still a single write")
        wire = 'data: {"text":"中文🌱\\\\files"}\n\n'.encode()
        pieces, cuts = lab.fragments(wire)
        self.assertEqual(b"".join(pieces), wire)
        self.assertEqual(set(cuts), {"cjk", "emoji", "escape"})
        for key, token in [("cjk", "中"), ("emoji", "🌱"), ("escape", "\\\\")]:
            at = wire.index(token.encode())
            self.assertTrue(at < cuts[key] < at + len(token.encode()))

    def test_unproven_fault_never_passes(self):
        self.assertTrue(hasattr(lab, "require_injection"))
        with self.assertRaises(RuntimeError):
            lab.require_injection(False, "PG was not paused")

    def test_probe_uses_its_own_hold_even_with_crash_residue(self):
        old = ["crash", "k", "old-op", True]
        new = ["probe", "k", "new-op", True]
        for holds in ([old, new], [new, old]):
            self.assertEqual(gate.added_holds([old], holds), [new])
        self.assertEqual(gate.added_holds([old], [old]), [])

    def test_rejection_during_proven_wal_delay_is_a_difference(self):
        active = {"arrived": False, "active": {"active_leases": 0}}
        self.assertTrue(faults.check_dispatch("slow-disk", active, {"holds": []}))
        with self.assertRaises(RuntimeError):
            faults.check_dispatch("kill-gateway", active, {"holds": []})

    def test_equal_totals_do_not_hide_misattributed_operations(self):
        expected = {"one": {"amount": 12, "calls": 1}, "two": {"amount": 18, "calls": 1}}
        observed = {"one": {"amount": 30, "calls": 2}, "two": {"amount": 0, "calls": 0}}
        self.assertEqual(len(compare(expected, observed)), 4)

    def test_missing_observation_is_not_zero(self):
        self.assertTrue(compare({"locks": 0}, {}))

    def test_sse_requires_terminal_frame(self):
        with self.assertRaises(ValueError):
            decode("openai", True, 'data: {"type":"response.output_text.delta","delta":"ok"}\n\n')

    def test_out_of_order_and_missing_text_are_rejected_even_with_stop(self):
        first = 'data: {"candidates":[{"content":{"parts":[{"text":"第一块🌱"}]}}]}\n\n'
        second = first.replace("第一块🌱", "第二块🍎")
        last = 'data: {"candidates":[{"content":{"parts":[{"text":"第三块🌙"}]},"finishReason":"STOP"}]}\n\n'
        for raw in (second + first + last, first + last, first + first + second + last):
            result = {"response": {"status": 200, "media": "text/event-stream", "raw": raw}, "calls": []}
            _, errors = client_checks("gemini-sse", result)
            self.assertTrue(any("client.text" in error for error in errors))

    def test_drain_rejects_each_residual_and_epoch_drift(self):
        state = {
            "board": "redis",
            "epochs": {"board": "one"},
            "holds": [],
            "releases": 0,
            "reservations": 0,
            "6379": {},
            "6380": {"board:epoch": ["string", "one"]},
        }
        self.assertEqual(check_state(state), [])
        for key, value in [
            ("holds", ["stale"]),
            ("releases", 1),
            ("reservations", 1),
            ("epochs", {"board": "two"}),
            ("6379", {"loop:live:inflight": ["zset", 1]}),
        ]:
            self.assertTrue(check_state({**state, key: value}), key)
        for key in ("queue:n:slot", "owners", "loop:conc:slot", "loop:live:sess:owners"):
            self.assertTrue(check_state({**state, "6380": {**state["6380"], key: ["hash", 1]}}), key)
