import type { ClusterApiNode } from '@/types/panel-cluster'
import { describe, expect, it } from 'vitest'
import { ApiError } from '@/lib/api'
import {
  checkSshKeyId,
  connectionDraft,
  connectionNodePatch,
  joinNodeInput,
  NodeEditRequests,
  nodeEditError,
  renameNodePatch,
  SSH_KEY_ID_PATTERN,
  type JoinNodeForm,
} from './node-edit'

const node: ClusterApiNode = {
  id: 'node-a',
  label: 'Node A',
  host: '192.0.2.10',
  port: 22,
  username: 'ubuntu',
  auth_type: 'key',
  host_key_alg: 'ssh-ed25519',
  host_key_sha256: 'SHA256:original',
  jump_node_id: 'node-jump',
  created_at: '2026-10-18T00:00:00Z',
  updated_at: '2026-10-18T01:00:00Z',
  link: { state: 'error' },
  health: null,
  bridge: null,
  install: null,
}
const counts = { vmCount: 0, dependentCount: 0 }

describe('node edit payloads', () => {
  it('renames an offline node without sending connection or credential fields', () => {
    expect(renameNodePatch(node, '  New name  ')).toEqual({
      expected_updated_at: node.updated_at,
      label: 'New name',
    })
    expect(() => renameNodePatch(node, '  ')).toThrow('1–64')
    expect(() => renameNodePatch(node, 'x'.repeat(65))).toThrow('1–64')
  })

  it('keeps saved credentials and sends only changed connection fields', () => {
    const draft = connectionDraft(node)
    expect(draft).toMatchObject({
      replaceCredentials: false,
      password: '',
      sshKeyId: '',
    })
    expect(draft).not.toHaveProperty('privateKey')
    expect(draft).not.toHaveProperty('passphrase')
    draft.host = ' new.example.net '
    draft.port = '2222'
    expect(connectionNodePatch(node, draft, { ...counts, vmCount: 2 })).toEqual(
      {
        expected_updated_at: node.updated_at,
        host: 'new.example.net',
        port: 2222,
      }
    )
  })

  it('does not reset a captured draft or version when a new poll arrives', () => {
    const draft = connectionDraft(node)
    draft.host = 'edited.example.net'
    const polled = {
      ...node,
      host: 'other.example.net',
      updated_at: '2026-10-18T02:00:00Z',
    }
    expect(connectionDraft(polled).host).toBe('other.example.net')
    expect(connectionNodePatch(node, draft, counts)).toEqual({
      expected_updated_at: node.updated_at,
      host: 'edited.example.net',
    })
  })

  it('requires new credentials on auth switch and never submits the old auth secrets', () => {
    const draft = { ...connectionDraft(node), authType: 'password' as const }
    expect(() => connectionNodePatch(node, draft, counts)).toThrow('新的密码')
    expect(
      connectionNodePatch(
        node,
        { ...draft, password: ' new password ', sshKeyId: 'unused' },
        counts
      )
    ).toEqual({
      expected_updated_at: node.updated_at,
      auth_type: 'password',
      password: ' new password ',
    })
    const passwordNode = { ...node, auth_type: 'password' as const }
    const keyDraft = {
      ...connectionDraft(passwordNode),
      authType: 'key' as const,
      password: 'unused',
    }
    expect(() => connectionNodePatch(passwordNode, keyDraft, counts)).toThrow(
      'SSH 密钥 ID'
    )
    expect(
      connectionNodePatch(
        passwordNode,
        { ...keyDraft, sshKeyId: ' vps-east_1 ' },
        counts
      )
    ).toEqual({
      expected_updated_at: passwordNode.updated_at,
      auth_type: 'key',
      ssh_key_id: 'vps-east_1',
    })
  })

  it('blank key id keeps the stored agent id and a new id rebinds it', () => {
    const blank = { ...connectionDraft(node), sshKeyId: '   ', port: '2200' }
    const kept = connectionNodePatch(node, blank, counts)
    expect(kept).toEqual({ expected_updated_at: node.updated_at, port: 2200 })
    expect(kept).not.toHaveProperty('ssh_key_id')
    expect(() =>
      connectionNodePatch(node, { ...connectionDraft(node) }, counts)
    ).toThrow('未修改')
    expect(
      connectionNodePatch(
        node,
        { ...connectionDraft(node), sshKeyId: 'Rebound-Key' },
        counts
      )
    ).toEqual({ expected_updated_at: node.updated_at, ssh_key_id: 'Rebound-Key' })
  })

  it('rejects key ids outside the agent alias pattern and never emits key material', () => {
    for (const bad of [
      '-leading',
      '_leading',
      'has space',
      'dot.name',
      'slash/x',
      '../escape',
      'x'.repeat(49),
      '-----BEGIN OPENSSH PRIVATE KEY-----',
    ]) {
      expect(SSH_KEY_ID_PATTERN.test(bad)).toBe(false)
      expect(() =>
        connectionNodePatch(
          node,
          { ...connectionDraft(node), sshKeyId: bad },
          counts
        )
      ).toThrow('SSH 密钥 ID')
    }
    for (const good of ['a', 'A1', 'node_01-key', 'Z'.repeat(48)]) {
      expect(checkSshKeyId(good)).toBe(good)
    }
    const patch = connectionNodePatch(
      node,
      { ...connectionDraft(node), sshKeyId: 'Key1' },
      counts
    )
    expect(patch).not.toHaveProperty('private_key')
    expect(patch).not.toHaveProperty('passphrase')
    expect(patch.ssh_key_id).toBe('Key1')
    expect(patch.ssh_key_id).not.toBe('key1')
  })

  it('builds join input with only a key id or a password', () => {
    const form: JoinNodeForm = {
      label: ' edge ',
      host: ' vps.example.net ',
      port: '22',
      username: ' root ',
      authType: 'key',
      sshKeyId: ' edge-key ',
      password: 'ignored',
      jumpNodeId: null,
    }
    const keyInput = joinNodeInput(form)
    expect(keyInput).toEqual({
      label: 'edge',
      host: 'vps.example.net',
      port: 22,
      username: 'root',
      auth_type: 'key',
      ssh_key_id: 'edge-key',
      jump_node_id: null,
    })
    expect(keyInput).not.toHaveProperty('private_key')
    expect(keyInput).not.toHaveProperty('passphrase')
    expect(keyInput).not.toHaveProperty('password')
    expect(() => joinNodeInput({ ...form, sshKeyId: '' })).toThrow(
      'SSH 密钥 ID'
    )
    expect(() => joinNodeInput({ ...form, sshKeyId: 'bad id' })).toThrow(
      'SSH 密钥 ID'
    )
    const pwInput = joinNodeInput({
      ...form,
      authType: 'password',
      password: 'secret',
    })
    expect(pwInput).toMatchObject({ auth_type: 'password', password: 'secret' })
    expect(pwInput).not.toHaveProperty('ssh_key_id')
    expect(() =>
      joinNodeInput({ ...form, authType: 'password', password: '' })
    ).toThrow('密码')
  })

  it('prevents username changes with VMs or unknown inventory and blocks jump dependents', () => {
    const draft = { ...connectionDraft(node), username: 'new-user' }
    for (const vmCount of [1, null]) {
      expect(() =>
        connectionNodePatch(node, draft, { ...counts, vmCount })
      ).toThrow('不能修改 SSH 用户名')
    }
    expect(connectionNodePatch(node, draft, counts).username).toBe('new-user')
    expect(() =>
      connectionNodePatch(
        node,
        { ...connectionDraft(node), port: '2222' },
        { ...counts, dependentCount: 1 }
      )
    ).toThrow('经由此节点')
    expect(renameNodePatch(node, 'Renamed').label).toBe('Renamed')
  })

  it('does not turn invalid or blank ports into the default SSH port', () => {
    for (const port of ['', '0', '-1', '65536', '22.5', 'abc']) {
      expect(() =>
        connectionNodePatch(node, { ...connectionDraft(node), port }, counts)
      ).toThrow('端口')
    }
    expect(() =>
      connectionNodePatch(node, connectionDraft(node), counts)
    ).toThrow('未修改')
  })
})

describe('node edit request lifetime', () => {
  it('rejects a late successful probe after the draft changes and accepts only the next probe', async () => {
    const requests = new NodeEditRequests()
    const first = requests.begin()
    let finish!: () => void
    const result = new Promise<void>((resolve) => {
      finish = resolve
    })
    const accepted = result.then(() => requests.accepts(first))
    requests.cancel()
    const second = requests.begin()
    finish()
    expect(await accepted).toBe(false)
    expect(first.signal.aborted).toBe(true)
    expect(requests.accepts(second)).toBe(true)
  })

  it('cancelling or switching nodes invalidates an in-flight save as well as a completed probe', () => {
    const requests = new NodeEditRequests()
    const probe = requests.begin()
    expect(requests.accepts(probe)).toBe(true)
    const save = requests.begin()
    expect(requests.accepts(probe)).toBe(false)
    requests.cancel()
    expect(save.signal.aborted).toBe(true)
    expect(requests.accepts(save)).toBe(false)
    expect(new NodeEditRequests().accepts(save)).toBe(false)
  })
})

describe('node edit errors', () => {
  it('explains conflicts, deleted nodes and pinned-host mismatches without retrying stale edits', () => {
    expect(
      nodeEditError(new ApiError('conflict', 409, 'node_edit_conflict'))
    ).toContain('取消后重新编辑')
    expect(
      nodeEditError(new ApiError('missing', 404, 'node_not_found'))
    ).toContain('已被移除')
    expect(
      nodeEditError(new ApiError('mismatch', 409, 'host_key_mismatch'))
    ).toContain('同一台主机')
    expect(
      nodeEditError(new ApiError('bad credentials', 403, 'auth_failed'))
    ).toBe('bad credentials')
  })
})
