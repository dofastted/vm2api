#!/usr/bin/python3
import os
import re
import socket
import struct
import sys
import threading

ID_RE = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9_-]{0,47}")
AGENT_DIR = "/var/lib/vm2api-ssh/agents"
MAX_MSG = 256 * 1024
MAX_CONN = 32
IDLE_TIMEOUT = 60
AGENT_TIMEOUT = 30

FAILURE = 5
REQUEST_IDENTITIES = 11
IDENTITIES_ANSWER = 12
SIGN_REQUEST = 13
SIGN_RESPONSE = 14
USERAUTH_REQUEST = 50

FAILURE_FRAME = struct.pack(">IB", 1, FAILURE)

slots = threading.BoundedSemaphore(MAX_CONN)


class ProtocolError(Exception):
    pass


def recv_exact(sock, n, eof_ok=False):
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            if eof_ok and not buf:
                return None
            raise ProtocolError("short read")
        buf.extend(chunk)
    return bytes(buf)


def read_msg(sock, eof_ok=False):
    head = recv_exact(sock, 4, eof_ok)
    if head is None:
        return None
    (length,) = struct.unpack(">I", head)
    if length < 1 or length > MAX_MSG:
        raise ProtocolError("bad length")
    return recv_exact(sock, length)


def frame(body):
    return struct.pack(">I", len(body)) + body


def read_string(buf, off):
    if len(buf) < off + 4:
        return None, off
    (n,) = struct.unpack_from(">I", buf, off)
    end = off + 4 + n
    if end > len(buf):
        return None, off
    return buf[off + 4:end], end


def valid_sign_request(body):
    key_blob, off = read_string(body, 1)
    if not key_blob:
        return False
    data, off = read_string(body, off)
    if data is None or len(body) != off + 4:
        return False
    (flags,) = struct.unpack_from(">I", body, off)
    if flags not in (0, 2, 4):
        return False
    session_id, pos = read_string(data, 0)
    if not session_id or len(session_id) not in (20, 32, 48, 64):
        return False
    if pos >= len(data) or data[pos] != USERAUTH_REQUEST:
        return False
    username, pos = read_string(data, pos + 1)
    service, pos = read_string(data, pos)
    method, pos = read_string(data, pos)
    if not username or b"\0" in username or service != b"ssh-connection" or method != b"publickey":
        return False
    if pos >= len(data) or data[pos] != 1:
        return False
    algorithm, pos = read_string(data, pos + 1)
    offered_key, pos = read_string(data, pos)
    key_type, _ = read_string(key_blob, 0)
    if not key_type or offered_key != key_blob or pos != len(data):
        return False
    if key_type == b"ssh-rsa":
        return algorithm == {2: b"rsa-sha2-256", 4: b"rsa-sha2-512"}.get(flags) and flags != 0
    return flags == 0 and algorithm == key_type


def request_allowed(body):
    if body[0] == REQUEST_IDENTITIES:
        return len(body) == 1
    if body[0] == SIGN_REQUEST:
        return valid_sign_request(body)
    return False


def response_allowed(request_type, body):
    if body[0] == FAILURE:
        return len(body) == 1
    if request_type == REQUEST_IDENTITIES and body[0] == IDENTITIES_ANSWER:
        if len(body) < 5:
            return False
        (count,) = struct.unpack_from(">I", body, 1)
        return count <= 1
    return request_type == SIGN_REQUEST and body[0] == SIGN_RESPONSE


def peer_is_root(conn):
    raw = conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("iII"))
    _pid, uid, _gid = struct.unpack("iII", raw)
    return uid == 0


def handle(conn, agent_path):
    upstream = None
    try:
        if not peer_is_root(conn):
            return
        conn.settimeout(IDLE_TIMEOUT)
        while True:
            request = read_msg(conn, eof_ok=True)
            if request is None:
                return
            if not request_allowed(request):
                conn.sendall(FAILURE_FRAME)
                continue
            if upstream is None:
                upstream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                upstream.settimeout(AGENT_TIMEOUT)
                upstream.connect(agent_path)
            upstream.sendall(frame(request))
            response = read_msg(upstream)
            if not response_allowed(request[0], response):
                return
            conn.sendall(frame(response))
    except (OSError, ProtocolError, struct.error):
        return
    finally:
        if upstream is not None:
            upstream.close()
        conn.close()
        slots.release()


def main():
    if len(sys.argv) != 2 or not ID_RE.fullmatch(sys.argv[1]):
        sys.exit(2)
    if os.environ.get("LISTEN_PID") != str(os.getpid()) or os.environ.get("LISTEN_FDS") != "1":
        sys.exit(2)
    listener = socket.socket(fileno=3)
    if listener.family != socket.AF_UNIX or listener.type != socket.SOCK_STREAM:
        sys.exit(2)
    agent_path = os.path.join(AGENT_DIR, sys.argv[1] + ".sock")
    while True:
        conn, _ = listener.accept()
        if not slots.acquire(blocking=False):
            conn.close()
            continue
        try:
            threading.Thread(target=handle, args=(conn, agent_path), daemon=True).start()
        except RuntimeError:
            conn.close()
            slots.release()


if __name__ == "__main__":
    main()
