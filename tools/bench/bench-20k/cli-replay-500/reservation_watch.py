"""Linux lab only. Extend the existing mbx reservation without interrupting a build."""
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import stat
import subprocess
import time


@contextmanager
def go_window(path=None):
    """Go build launchers use flock -s on the same file for the whole build.

    A running build wins. The replay holder never waits while holding Cargo
    and mbx. Direct invocations remain visible to the original compiler guard.
    """
    path = path or Path.home() / ".cache/vm2api-replay/go-window.lock"
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    fd = os.open(path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
    try:
        info = os.fstat(fd)
        if (info.st_uid != os.getuid() or not stat.S_ISREG(info.st_mode)
                or info.st_nlink != 1 or info.st_size or path.resolve(strict=True) != path):
            raise ValueError("unsafe Go coordination lock")
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            yield None
            return
        if not os.path.samestat(info, path.lstat()):
            raise ValueError("Go coordination lock changed")
        yield info.st_ino
    finally:
        os.close(fd)


def guard_go(raw):
    """Patch the existing isolated controller only at the guarded launch site."""
    old = b"        return launch(stamp, owner, held)\n"
    if raw.count(old) != 1:
        raise ValueError("unknown Go reservation contract")
    return guard_panel(raw).replace(old, b"""        from reservation_watch import go_window
        with go_window() as inode:
            if inode is None:
                log("go_busy")
                return 75
            log("go_locked", inode=inode)
            return launch(stamp, owner, held)
""")


def rustc_version_probe(proc, home=Path.home()):
    """Accept only a known executable with exactly one version argument.

    Never infer a probe from duration, CPU ticks or a waiting parent. Keep
    argv and environment out of the capture. A disappearing process remains
    a compiler observation when its identity cannot be verified.
    """
    try:
        exe = (proc / "exe").resolve(strict=True)
        args = (proc / "cmdline").read_bytes().split(b"\0")
        if len(args) != 3 or args[1:] != [b"-vV", b""] or args[0].split(b"/")[-1] != b"rustc":
            return False
        if exe == home / ".local/bin/mise" and (proc / "exe").samefile(exe):
            return True
        suffix = exe.relative_to(home / ".rustup/toolchains").parts
        return len(suffix) == 3 and suffix[1:] == ("bin", "rustc") and (proc / "exe").samefile(exe)
    except (OSError, ValueError, RuntimeError):
        return False


def private_locks(home=Path.home(), temp=Path("/tmp")):
    # Only existing locks in known worktree and isolated release caches.
    for root, pattern in ((home / "build", "*/.git/verify-cargo"),
                          (home / "build", "gwpg-*-cache"), (home / "build", "vm2*-cargo"),
                          (home / "build", "img-json-cargo-*.*"),
                          (temp, "kin-vendor-*/cargo"), (temp, "vm2-*"), (temp, "ops-listen.*"),
                          (temp, "crag-*-release.*/*")):
        for path in root.glob(pattern + "/.package-cache-mutate"):
            try:
                s = path.lstat()
                if (s.st_uid == os.getuid() and stat.S_ISREG(s.st_mode) and s.st_size == 0
                        and s.st_nlink == 1 and path.resolve(strict=True) == path):
                    yield path
            except FileNotFoundError:
                continue


def active_panel_tests(proc=Path("/proc")):
    """A direct test executable can outlive Cargo and consume the entire host."""
    found = []
    for path in proc.glob("[0-9]*/stat"):
        try:
            raw = path.read_text()
        except (FileNotFoundError, ProcessLookupError):
            continue
        name = raw.split("(", 1)[1].rsplit(")", 1)[0]
        if name.startswith("vm2_panel-") and raw.rsplit(")", 1)[1].split()[0] != "Z":
            found.append(int(path.parent.name))
    return sorted(found)


def pending_waiters(directory, proc=Path("/proc")):
    """Count live or uncertain mbx tickets. Never remove a ticket or grant a lease."""
    tickets = list(directory.glob("*"))
    if not tickets:
        return 0
    try:
        locked = {field for line in (proc / "locks").read_text().splitlines()
                  for field in line.split() if field.count(":") == 2}
        stale = 0
        for path in tickets:
            pid, sep, _ = path.name.partition("-")
            info = path.lstat()
            if (not sep or not pid.isdecimal() or int(pid) <= 0
                    or not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid()
                    or info.st_nlink != 1 or not 0 < info.st_size <= 16384
                    or time.time() - info.st_mtime < 30):
                continue
            identity = f"{os.major(info.st_dev):02x}:{os.minor(info.st_dev):02x}:{info.st_ino}"
            if identity in locked:
                continue
            with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as f:
                if not os.path.samestat(info, os.fstat(f.fileno())):
                    continue
                data = json.loads(f.read(16385))
            if not isinstance(data, dict) or data.get("pid") != int(pid):
                continue
            try:
                (proc / pid).stat()
            except FileNotFoundError:
                after = path.lstat()
                if os.path.samestat(info, after) and info.st_ctime_ns == after.st_ctime_ns:
                    stale += 1
        return len(tickets) - stale
    except (OSError, ValueError, RecursionError):
        return len(tickets)


def guard_waiters(raw):
    old = b'        waiters = len(list((POOL / "waiters").glob("*")))\n'
    if raw.count(old) != 1:
        raise ValueError("unknown mbx waiters contract")
    return raw.replace(old, b'        from reservation_watch import pending_waiters\n'
                            b'        waiters = pending_waiters(POOL / "waiters")\n')


def guard_panel(raw):
    # Keep the original pre-reservation deadline. Allow for gaps between
    # consecutive direct test binaries without holding anyone else's locks.
    start = b"    while time.monotonic() < until:\n"
    probe = b"        busy = bool(cargo or work or leases or waiters)\n"
    if raw.count(start) != 1 or raw.count(probe) != 1:
        raise ValueError("unknown direct-test preflight contract")
    return raw.replace(start, b"    from reservation_watch import active_panel_tests\n"
                       b"    last_panel = None\n" + start).replace(probe, probe + b"""
        panels = active_panel_tests()
        if panels:
            last_panel = time.monotonic()
            log("direct_panel_test", pids=panels)
        if last_panel is not None and time.monotonic() - last_panel < 30:
            busy = True
""")


def wait_reserved(driver, deadline, held, meta, registry, cache, log):
    """Keep the original deadline. Never wait on a new cache or take a lock by force."""
    busy = set()
    switched = False
    while True:
        # The paired controller may transition once, only after the short
        # capture drains. An overdue or future marker cannot extend the lock.
        if not switched and (flag := Path("long.begin")).is_file():
            transition = float(flag.read_text())
            if not 0 < transition <= min(deadline, time.monotonic()):
                raise subprocess.TimeoutExpired(driver.args, 0)
            switched = True
            deadline = transition + 1490
            log("long_group", stamp=transition, deadline=deadline)
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise subprocess.TimeoutExpired(driver.args, 0)
        try:
            return driver.wait(timeout=min(remaining, .25))
        except subprocess.TimeoutExpired:
            pass
        for path in private_locks():
            if path in held:
                continue
            try:
                extra = cache.acquire([path])
            except (BlockingIOError, FileNotFoundError):
                if path not in busy:
                    log("cache_busy", name=path.parent.name)
                    busy.add(path)
                continue
            held.update(extra)
            record = {"path": str(path), "key": extra[path][1]}
            meta["locks"].append(record)
            # Readers always see a complete registry. The holder closes all
            # extra descriptors via the same finally block as the initial set.
            tmp = registry.with_suffix(".next")
            with tmp.open("x") as stream:
                json.dump(meta, stream)
            tmp.replace(registry)
            log("additional_cache", key=record["key"])


def instrument(name, raw):
    """Adapt an isolated harness copy. Fail closed if its lock contract changes."""
    if name == "window.py":
        from docker_guard import instrument as docker_checks
        return docker_checks(name, raw)
    if name == "guard.py":
        check = b'if name=="rustc" and (proc/"cmdline").read_bytes()==b"rustc\\x00-vV\\x00" and (proc/"exe").samefile(Path.home()/".local/bin/mise"):'
        if raw.count(check) != 1:
            raise ValueError("unknown compiler probe contract")
        return (b"from reservation_watch import rustc_version_probe\n" +
                raw.replace(check, b'if name=="rustc" and rustc_version_probe(proc):')
                .replace(b'name="mise-version"', b'name="rustc-version"'))
    if name == "cache_guard.py":
        pattern = b"    return [baseline] + sorted"
        insert = b"    from reservation_watch import private_locks\n    candidates.update(private_locks())\n"
        if raw.count(pattern) != 1:
            raise ValueError("unknown Cargo discovery contract")
        return raw.replace(pattern, insert + pattern)
    if name == "reserve_window.py":
        old = b"        return driver.wait(timeout=LIMIT - (time.monotonic() - stamp))"
        if raw.count(old) != 1:
            raise ValueError("unknown reservation deadline contract")
        wrapped = raw.replace(old, b"        from reservation_watch import wait_reserved\n"
                                   b"        return wait_reserved(driver, stamp + LIMIT, held, meta, REGISTRY, cache, log)")
        from docker_guard import instrument as docker_checks
        return docker_checks(name, guard_waiters(guard_go(wrapped)))
    return raw
