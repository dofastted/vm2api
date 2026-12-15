import json
import os
from pathlib import Path

health = json.loads(Path("/tmp/kin-health.json").read_text())
print("health_ok", health.get("ok"), "status", health.get("status") or health.get("runtime"))

root = Path(
    os.environ.get("KIN_PROJECT_ROOT")
    or (
        "/opt/vm2api"
        if Path("/opt/vm2api/legacy/node/src/server.mjs").exists()
        or Path("/opt/vm2api/src/server.mjs").exists()
        else "/opt/kin-gateway"
    )
)
src_root = root / "legacy/node/src" if (root / "legacy/node/src").exists() else root / "src"
needles = {
    src_root / "lib/admin/pricing.mjs": "export function normalizeUsage",
    src_root / "lib/transport/go-worker-client.mjs": "export function usageFromSseEvent",
    src_root / "lib/admin/vm-test-chat.mjs": "function beginTestLog",
    src_root / "server.mjs": "requestLog,",
}
for path, needle in needles.items():
    text = path.read_text()
    print(str(path), "OK" if needle in text else "MISSING")
