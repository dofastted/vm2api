/**
 * kin-slot-agent RPC for a KVM slot on a cluster node. The agent socket
 * (`/slot/kvm/agent.sock`, a QEMU virtio-serial chardev) and its token live on
 * the node, so a small relay runs inside the slot container through the node's
 * docker: it reads the token there (the token never leaves the node), sends one
 * request line and returns the reply carrying the same id. virtio-serial is one
 * stream shared by every connection, so a reply to an earlier, abandoned request
 * can arrive first; matching by id skips it.
 */
import crypto from 'node:crypto'
import { execFile } from 'node:child_process'
import { slotExecContainer } from './slot-exec.mjs'
import { slotHost } from './slot-host.mjs'
import { createKvmSlotAgentClient } from './kvm-slot-agent-client.mjs'

const REMOTE_AGENT_RELAY = `
import json, os, socket, sys, time
req = json.loads(sys.stdin.read())
with open('/slot/kvm/.agent-token') as f:
    token = f.read().strip().lower()
deadline = time.time() + float(req['timeout'])
line = json.dumps({'id': req['id'], 'token': token, 'op': req['op'], 'params': req['params']}) + '\\n'
s = socket.socket(socket.AF_UNIX)
s.settimeout(max(0.1, deadline - time.time()))
s.connect(os.environ.get('KIN_KVM_AGENT_SOCK') or '/slot/kvm/agent.sock')
s.sendall(line.encode())
buf = b''
while time.time() < deadline:
    s.settimeout(max(0.1, deadline - time.time()))
    chunk = s.recv(65536)
    if not chunk:
        break
    buf += chunk
    while b'\\n' in buf:
        raw, buf = buf.split(b'\\n', 1)
        try:
            reply = json.loads(raw)
        except ValueError:
            continue
        if isinstance(reply, dict) and reply.get('id') == req['id']:
            sys.stdout.write(json.dumps(reply))
            sys.exit(0)
sys.exit(3)
`

/** Same contract as callAgentRpc: resolves { ok, ... } and never rejects. */
export function createRemoteKvmAgentRpc(vm, { run = execFile, dockerEnv = () => slotHost(vm).dockerEnv() } = {}) {
  return ({ op, params = {}, id = crypto.randomUUID(), timeoutMs = 10_000 }) =>
    new Promise((resolve) => {
      const reqId = String(id || '').trim()
      let env
      try {
        env = dockerEnv()
      } catch (error) {
        resolve({ ok: false, id: reqId, error: 'agent_unreachable', message: String(error?.message || error) })
        return
      }
      const argv = ['exec', '-i', '-u', '0', slotExecContainer(vm), 'python3', '-c', REMOTE_AGENT_RELAY]
      const child = run(
        process.env.KIN_DOCKER_BIN || 'docker',
        argv,
        { env, timeout: timeoutMs + 5000, maxBuffer: 4 * 1024 * 1024 },
        (error, stdout = '') => {
          if (error) {
            const timedOut = error.killed || error.code === 3
            resolve({
              ok: false,
              id: reqId,
              error: timedOut ? 'agent_timeout' : 'agent_unreachable',
              message: `remote kin-slot-agent RPC '${op}' failed`,
            })
            return
          }
          try {
            resolve(JSON.parse(String(stdout)))
          } catch {
            resolve({ ok: false, id: reqId, error: 'agent_eof', message: 'remote kin-slot-agent reply was not JSON' })
          }
        },
      )
      child.stdin?.on('error', () => {})
      child.stdin?.end(JSON.stringify({ id: reqId, op, params, timeout: timeoutMs / 1000 }))
    })
}

export function createRemoteKvmSlotAgentClient(vm, { run, timeoutMs } = {}) {
  return createKvmSlotAgentClient({
    socketPath: 'remote',
    token: '',
    ...(timeoutMs ? { timeoutMs } : {}),
    rpc: createRemoteKvmAgentRpc(vm, run ? { run } : {}),
  })
}
