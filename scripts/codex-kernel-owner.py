#!/usr/bin/env python3
"""Stop a legacy Codex UDS owner using a verified pidfd, never an untrusted PID."""
import json
import os
import select
import signal
import sys


def result(ok, reason):
    print(json.dumps({"ok": ok, "reason": reason}))


def socket_inodes(socket_path):
    with open('/proc/net/unix', encoding='utf8') as table:
        return {row[6] for line in table if len(row := line.split(maxsplit=7)) == 8
                and row[7].rstrip('\n') == socket_path and row[3] == '00010000'}


def identity(pid):
    with open(f'/proc/{pid}/stat', encoding='utf8') as stat:
        # comm can contain spaces and parentheses; field 22 follows the final ).
        return stat.read().rsplit(')', 1)[1].split()[19]


def owns(pid, inodes, config_path):
    base = f'/proc/{pid}'
    if os.stat(base).st_uid != os.getuid():
        return False
    with open(base + '/cmdline', 'rb') as cmd:
        args = cmd.read().split(b'\0')
    if os.fsencode(config_path) not in args:
        return False
    for fd in os.listdir(base + '/fd'):
        try:
            target = os.readlink(base + '/fd/' + fd)
            if target in {f'socket:[{inode}]' for inode in inodes}:
                return True
        except FileNotFoundError:
            pass
    return False


def main():
    socket_path, config_path, term_ms, kill_ms = sys.argv[1:]
    if not hasattr(os, 'pidfd_open') or not hasattr(signal, 'pidfd_send_signal'):
        return result(False, 'pidfd_unavailable')
    inodes = socket_inodes(socket_path)
    owners = []
    try:
        for pid in os.listdir('/proc'):
            if not pid.isdigit():
                continue
            handle = None
            try:
                before = identity(pid)
                if not owns(pid, inodes, config_path):
                    continue
                handle = os.pidfd_open(int(pid))
                if identity(pid) != before or not owns(pid, inodes, config_path):
                    continue
                owners.append(handle)
                handle = None
            except (FileNotFoundError, ProcessLookupError, PermissionError):
                continue
            finally:
                if handle is not None:
                    os.close(handle)
        if len(owners) != 1:
            return result(False, 'unverified_kernel_owner')
        handle = owners[0]
        poller = select.poll()
        poller.register(handle, select.POLLIN)
        for sig, timeout in ((signal.SIGTERM, int(term_ms)), (signal.SIGKILL, int(kill_ms))):
            if timeout <= 0:
                continue
            try:
                signal.pidfd_send_signal(handle, sig)
            except ProcessLookupError:
                return result(True, 'exited')
            if poller.poll(timeout):
                return result(True, 'exited')
        result(False, 'recycle_timeout')
    finally:
        for handle in owners:
            os.close(handle)


if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        result(False, type(error).__name__)
