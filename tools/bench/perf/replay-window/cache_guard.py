"""Cooperative Cargo locks for the Linux replay host. Never create a Cargo cache."""
import fcntl
import json
import os
from pathlib import Path
import stat


LOCK = ".package-cache-mutate"


def identity(s):
    return f"{os.major(s.st_dev):02x}:{os.minor(s.st_dev):02x}:{s.st_ino}"


def observe(cargo, proc=Path("/proc")):
    """Only inspect this user's Cargo cache descriptors, never arbitrary environment data."""
    found = set()
    for item in cargo:
        process = proc / str(item["pid"])
        try:
            if process.stat().st_uid != os.getuid():
                continue
            for fd in (process / "fd").iterdir():
                try:
                    path = Path(os.readlink(fd))
                    if path.name == LOCK and path.is_absolute() and path.samefile(fd):
                        found.add(path)
                except FileNotFoundError:
                    continue
        except (FileNotFoundError, ProcessLookupError):
            continue
    return found


def paths(observed, home=Path.home()):
    baseline = home / ".cargo" / LOCK
    # The verification runner creates a private home per checkout. Re-scan at
    # admission because a checkout can appear after the initial idle probe.
    candidates = set(observed) | set((home / "build").glob("*/.git/verify-cargo/" + LOCK))
    return [baseline] + sorted(p for p in candidates if p != baseline and p.exists())


def acquire(candidates):
    """All or nothing. Retain the exact inodes until the controller has drained."""
    held = {}
    try:
        for path in candidates:
            if path in held:
                continue
            if path.name != LOCK or not path.is_absolute() or path.resolve(strict=True) != path:
                raise ValueError("unexpected Cargo cache path")
            fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW | os.O_NONBLOCK)
            try:
                s = os.fstat(fd)
                if (not stat.S_ISREG(s.st_mode) or s.st_uid != os.getuid()
                        or s.st_nlink != 1 or s.st_size != 0):
                    raise ValueError("unexpected Cargo lock file")
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                if not os.path.samestat(s, path.stat()):
                    raise RuntimeError("Cargo cache changed during reservation")
                held[path] = (fd, identity(s))
            except BaseException:
                os.close(fd)
                raise
    except BaseException:
        release(held)
        raise
    return held


def release(held):
    while held:
        _, (fd, _) = held.popitem()
        os.close(fd)


def check(keys, owner, raw):
    """Match actual FLOCK owners and waiters. A matching filename is insufficient."""
    if not keys:
        return False, []
    found = {}
    waiting = set()
    for line in raw.splitlines():
        parts = line.split()
        if (len(parts) == 8 and parts[1:5] == ["FLOCK", "ADVISORY", "WRITE", str(owner)]
                and parts[5] in keys):
            found[parts[0]] = parts[5]
        elif (len(parts) == 9 and parts[1:5] == ["->", "FLOCK", "ADVISORY", "READ"]
              and found.get(parts[0]) == parts[6]):
            waiting.add(int(parts[5]))
    return set(found.values()) == set(keys), sorted(waiting)


def probe(meta):
    records = meta["locks"]
    try:
        for entry in records:
            if identity(Path(entry["path"]).lstat()) != entry["key"]:
                return False, []
    except FileNotFoundError:
        return False, []
    return check({entry["key"] for entry in records}, meta["pid"], Path("/proc/locks").read_text())


def guard_sample(row, meta):
    held, waiters = probe(meta)
    row.update(cache_held=held, cache_waiters=waiters, cache_count=len(meta["locks"]))
    if not held:
        row["blocked"].append("cache_lock_missing")
    known = {Path(entry["path"]) for entry in meta["locks"]}
    running = [{"pid": pid} for pid, name, *_ in row["procs"] if name == "cargo"]
    if observe(running) - known:
        row["blocked"].append("unreserved_cargo_cache")


def stop_if_contaminated(row, root):
    """Stop local issuance only. Retain all accepted requests and the first cause."""
    if not row["armed"] or not row["blocked"]:
        return
    output = root / "joint/out"
    for target in (root / "unclean.json", output / "halt-issuance"):
        if target.parent == output and (output / "client-ended").exists():
            break
        try:
            with target.open("x") as f:
                json.dump(row, f)
        except FileExistsError:
            # The memory guard may already have stopped the same sender.
            continue
