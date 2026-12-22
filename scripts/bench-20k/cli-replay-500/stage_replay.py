"""Stage a fresh P15 functional replay from the Q or S offline template. No service access."""
import argparse
import ast
from hashlib import sha256
import json
from pathlib import Path
import re
import subprocess


def stage(template, dest, tag, gateway):
    tools = Path(__file__).resolve().parent
    plan = json.loads((template / "harness/joint/scripts/plan.json").read_text())["mode"]
    old, count = {"burst": ("q1727", 600), "sustain": ("s1727", 7500)}[plan]
    if not re.fullmatch("[a-z][0-9]{4}", tag) or tag in {"s1727", "q1727"}:
        raise ValueError("use a fresh lab tag")
    if not re.fullmatch(r"[a-z][a-z0-9-]{1,30}", gateway):
        raise ValueError("invalid gateway binary name")
    paths = {"joint/scripts/" + name: tools / name for name in (
        "paced.cjs", "sender.cjs", "replay-plan.cjs", "replay-plan.test.cjs", "hold.cjs")}
    paths["joint/scripts/run.cjs"] = tools / "sender.cjs"
    for name in ("verify.py", "verify_match.py", "verify_p13.py", "flow_windows.py",
                 "admission_report.py", "resource_samples.py"):
        paths["scripts/" + name] = tools / name
    dest.mkdir()
    root = dest / "harness"
    (root / "joint/out/gw").mkdir(parents=True)
    manifest = []
    for row in (template / "harness.sha256").read_text().splitlines():
        key, name = row.split("  ", 1)
        if Path(name).is_absolute() or ".." in Path(name).parts or name.startswith("joint/out/"):
            raise ValueError("invalid template path")
        raw = (template / "harness" / name).read_bytes()
        if sha256(raw).hexdigest() != key:
            raise ValueError(f"template mismatch in {name}")
        if name in paths:
            raw = paths.pop(name).read_bytes()
        elif name.endswith((".py", ".sh")):
            raw = raw.replace(old.encode(), tag.encode()).replace(b"p15-gateway", gateway.encode())
        if name.endswith(".py"):
            ast.parse(raw)
        if name.endswith(".sh"):
            subprocess.run(["bash", "-n"], input=raw, check=True)
        if name == "joint/scripts/window-run.sh" and f"run.cjs joint 13970 {count} ".encode() not in raw:
            raise ValueError("sender count inconsistent with template")
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("xb") as f:
            f.write(raw)
        manifest.append(f"{sha256(raw).hexdigest()}  {name}\n")
    if paths:
        raise ValueError(f"missing template files: {list(paths)}")
    # The container's postgres UID must traverse the bind mount even if the
    # operator stages the template with umask 077. Only the runtime gateway
    # config is shared. Raw captures and fixture files keep their own modes.
    for directory in (root, root / "joint", root / "joint/out", root / "joint/config"):
        directory.chmod(directory.stat().st_mode | 0o011)
    with (dest / "harness.sha256").open("x") as out:
        out.writelines(manifest)
    print(plan, count, "p14" + tag, gateway, len(manifest))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("template", type=Path)
    parser.add_argument("dest", type=Path)
    parser.add_argument("tag")
    parser.add_argument("gateway")
    args = parser.parse_args()
    stage(args.template, args.dest, args.tag, args.gateway)
