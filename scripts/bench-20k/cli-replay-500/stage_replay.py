"""Stage a fresh P15 functional replay from the Q or S offline template. No service access."""
import argparse
import ast
from hashlib import sha256
import json
from pathlib import Path
import re
import subprocess


def stage(template, dest, tag, gateway, *, windows=False):
    tools = Path(__file__).resolve().parent
    plan = json.loads((template / "harness/joint/scripts/plan.json").read_text())["mode"]
    old, count = {"burst": ("q1727", 600), "sustain": ("s1727", 7500)}[plan]
    if windows:
        if plan != "burst":
            raise ValueError("--windows requires the short Q template")
        plan, count = "windows", 5100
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
    extra = {"scripts/" + name: tools / name for name in (
        "verify_p15.py", "verify_burst.py", "replay_stages.py", "native_grants.py", "pg_windows.py")}
    required = {"joint/scripts/plan.json", "joint/scripts/window-run.sh", "scripts/warm-start.sh"} if windows else set()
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
        elif name in extra:
            raw = extra.pop(name).read_bytes()
        elif name.endswith((".py", ".sh")):
            raw = raw.replace(old.encode(), tag.encode()).replace(b"p15-gateway", gateway.encode())
        if name in required:
            required.remove(name)
            if name.endswith("plan.json"):
                raw = (json.dumps({**json.loads(raw), "mode": plan}) + "\n").encode()
            elif name == "scripts/warm-start.sh":
                if gateway.encode() not in raw or f"p14pg{tag} ".encode() not in raw:
                    raise ValueError("unexpected Q gateway or database prefix")
            else:
                command = b"run.cjs joint 13970 600 "
                if raw.count(command) != 1 or f"p14node{tag} ".encode() not in raw or f"/p14{tag}/".encode() not in raw:
                    raise ValueError("unexpected Q sender command")
                raw = raw.replace(command, b"run.cjs joint 13970 5100 ")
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
    if required:
        raise ValueError(f"missing window inputs: {sorted(required)}")
    for name, path in extra.items():
        raw = path.read_bytes()
        ast.parse(raw)
        with (root / name).open("xb") as stream:
            stream.write(raw)
        manifest.append(f"{sha256(raw).hexdigest()}  {name}\n")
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
    parser.add_argument("--windows", action="store_true")
    args = parser.parse_args()
    stage(args.template, args.dest, args.tag, args.gateway, windows=args.windows)
