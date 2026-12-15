"""Check the actual blue/green Compose mounts without starting services."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import unittest


ROOT = Path(__file__).resolve().parents[2]
VMS = "/opt/vm2api/vms"


def mounts(color):
    result = subprocess.run(
        ["docker", "compose", "-p", f"vm2api-{color}", "-f", "docker-compose.yml",
         "-f", "deploy/bluegreen/compose.bluegreen.yml", "config",
         "--no-env-resolution", "--format", "json"],
        cwd=ROOT, check=True, capture_output=True, text=True, timeout=20,
        env={**os.environ, "BG_COLOR": color, "BG_PORT": "8787",
             "BG_NODE_INTERNAL_PORT": "18787", "POSTGRES_PASSWORD": "dummy",
             "REDIS_PASSWORD": "dummy"},
    )
    config = json.loads(result.stdout)
    sources = {}
    for mount in config["services"]["vm2api"]["volumes"]:
        target = mount["target"]
        if target not in (VMS, VMS + "/run"):
            continue
        source = mount["source"]
        if mount["type"] == "volume":
            source = config["volumes"][source]["name"]
        sources[target] = source
    return sources


@unittest.skipUnless(shutil.which("docker"), "Docker Compose required")
class CodexHandoverTests(unittest.TestCase):
    def test_share_slot_data_but_not_shared_kernel_runtime(self):
        blue, green = mounts("blue"), mounts("green")
        self.assertEqual(blue[VMS], green[VMS])
        for color in (blue, green):
            self.assertIn(VMS + "/run", color)
        self.assertNotEqual(blue[VMS + "/run"], green[VMS + "/run"])
