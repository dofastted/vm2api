"""Stream append-only run files over stdin/stdout. Sender and receiver on separate hosts."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import sys
import time

BLOCK = 1024 * 1024


def send(root, end, seconds):
    files = {}
    hashes = {}
    deadline = time.monotonic() + seconds
    stream = sys.stdout.buffer
    while True:
        done = (root / end).exists()
        for path in sorted(root.rglob("*")):
            if path.is_file() and not path.is_symlink() and (done or path.suffix != ".aof"):
                name = str(path.relative_to(root))
                if name not in files:
                    files[name] = path.open("rb")
                    hashes[name] = hashlib.sha256()
        for name, f in files.items():
            if os.fstat(f.fileno()).st_size < f.tell():
                raise ValueError(f"source truncated: {name}")
            while True:
                data = f.read(BLOCK)
                if not data:
                    break
                hashes[name].update(data)
                stream.write(json.dumps([name, f.tell() - len(data), len(data)]).encode() + b"\n")
                stream.write(data)
        stream.flush()
        if done:
            stream.write(json.dumps({k: v.hexdigest() for k, v in hashes.items()}).encode() + b"\n")
            return
        if time.monotonic() >= deadline:
            raise TimeoutError("no close marker")
        time.sleep(2)


def receive(root):
    root.mkdir(parents=True)
    stream = sys.stdin.buffer
    files = {}
    while True:
        header = json.loads(stream.readline(65536))
        if isinstance(header, dict):
            for name, digest in header.items():
                if name not in files:
                    create(root, name).close()
                if hashlib.sha256((root / name).read_bytes()).hexdigest() != digest:
                    raise ValueError(f"checksum mismatch: {name}")
            if not files or set(files) - set(header):
                raise ValueError("incomplete mirror")
            print(json.dumps(header, sort_keys=True))
            return
        name, offset, n = header
        if not 0 < n <= BLOCK:
            raise ValueError("invalid frame length")
        if name not in files:
            files[name] = create(root, name)
        f = files[name]
        data = stream.read(n)
        if offset != f.tell() or len(data) != n:
            raise ValueError(f"incomplete frame: {name}")
        f.write(data)
        f.flush()
        os.fsync(f.fileno())


def create(root, name):
    if Path(name).is_absolute() or ".." in Path(name).parts:
        raise ValueError("invalid path")
    path = root / name
    path.parent.mkdir(parents=True, exist_ok=True)
    return path.open("xb")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=["send", "receive"])
    parser.add_argument("root", type=Path)
    parser.add_argument("--end", default="capture-ended")
    parser.add_argument("--seconds", type=int, default=1860)
    args = parser.parse_args()
    if args.mode == "send":
        send(args.root, args.end, args.seconds)
    else:
        receive(args.root)
