import io
import unittest
from datetime import datetime, timedelta
from pathlib import Path
from unittest.mock import patch

from native_grants import reconcile
from pg_windows import STEPS, split


class NativeGrantTests(unittest.TestCase):
    def setUp(self):
        self.rid = "00000000-0000-0000-0000-000000000001"
        sid = "00000000-0000-0000-0000-000000000002"
        self.claim = f"gateway_execution: outcome=1 request_id={sid} node=api_endpoint:a"
        self.logs = [
            f"gateway_dispatch::identity: request_id={self.rid} scheduler_id={sid}",
            self.claim,
            f"gateway_dispatch::scheduler_end: request_id={self.rid} node=api_endpoint:a lease=z",
            f"gateway_dispatch::handoff: request_id={self.rid} node=api_endpoint:a lease=z",
        ]
        self.owner = sid.replace("-", "") + "a" * 32
        self.ledger = [dict(cmd=cmd, ep="a", owner=self.owner) for cmd in ("HSET", "HDEL")]
        self.joined = dict(rid=self.rid, lease="z", endpoint="a")
        self.source = dict(rid=self.rid, lease="z", handoff="1", matched="0",
                           owners="", endpoints="", grants="0", bound="0")

    def check(self):
        with patch("native_grants.rows", side_effect=[[self.source], [self.joined], self.ledger]), \
                patch.object(Path, "glob", return_value=[Path("gw-1.log")]), \
                patch.object(Path, "open", return_value=io.StringIO("\n".join(self.logs))):
            return reconcile(Path("out"), Path("source.csv"))

    def test_scheduler_alias_and_busy_probe(self):
        self.logs.insert(1, self.claim.replace("outcome=1", "outcome=0"))
        verified, = self.check()
        self.assertEqual(verified["owners"], self.owner)
        self.assertEqual(verified["grants"], 1)
        self.assertEqual(self.source["grants"], "0")

    def test_duplicate_claim(self):
        self.logs.append(self.claim)
        with self.assertRaises(ValueError):
            self.check()

    def test_missing_mapping(self):
        self.logs.pop(0)
        with self.assertRaises(ValueError):
            self.check()

    def test_different_board_target(self):
        self.ledger[0]["ep"] = "b"
        with self.assertRaises(ValueError):
            self.check()

    def test_different_handoff(self):
        self.logs[-1] = self.logs[-1].replace("lease=z", "lease=w")
        with self.assertRaises(ValueError):
            self.check()

    def test_no_release(self):
        self.ledger.pop()
        with self.assertRaises(ValueError):
            self.check()

    def test_reordered_release(self):
        self.ledger.reverse()
        with self.assertRaises(ValueError):
            self.check()

    def test_existing_partial_trace(self):
        self.source["grants"] = "1"
        with self.assertRaises(ValueError):
            self.check()


class PgWindowTests(unittest.TestCase):
    def test_lane_is_not_pool_wait(self):
        stamps = dict(zip(STEPS, [datetime(2026, 1, 1) + timedelta(milliseconds=ms)
                                  for ms in (0, 200, 230, 231, 232, 233, 234, 235)], strict=True))
        self.assertEqual(split(stamps)["lane"], 200)
        self.assertEqual(split(stamps)["pool"], 30)
        self.assertEqual(split(stamps)["total"], 235)
        stamps["pg_committed"] = stamps["pg_start"]
        with self.assertRaises(ValueError):
            split(stamps)
