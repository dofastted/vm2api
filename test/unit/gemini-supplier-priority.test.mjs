import assert from 'node:assert/strict'
import test from 'node:test'
import {
  applySupplierDefaultScheduleLevel,
  isSupplierOwnedTag,
  SUPPLIER_DEFAULT_SCHEDULE_LEVEL,
} from '../../src/lib/afo/supplier-priority.mjs'
import { SupplierTagStore } from '../../src/lib/afo/supplier-tags.mjs'
import { createGeminiPanelHandler } from '../../src/lib/gemini/routes.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'

const SUPPLIER = 'supplier-1'
const supplierTag = { supplier_id: SUPPLIER, external_source: 'afo' }

test('supplier-owned tag requires an AFO tag whose supplier owns the account', () => {
  assert.equal(isSupplierOwnedTag(supplierTag, SUPPLIER), true)
  assert.equal(isSupplierOwnedTag(supplierTag, null), false)
  assert.equal(isSupplierOwnedTag(supplierTag, 'someone-else'), false)
  assert.equal(isSupplierOwnedTag({ supplier_id: SUPPLIER, external_source: 'manual' }, SUPPLIER), false)
  assert.equal(isSupplierOwnedTag(null, SUPPLIER), false)
})

test('helper sets the top level once, only while the level is automatic', () => {
  const prefs = createGeminiSlotPrefs()
  const args = { slotPrefs: prefs, envId: 'e1', nextTag: supplierTag, nextOwner: SUPPLIER }
  assert.equal(applySupplierDefaultScheduleLevel(args), true)
  assert.equal(prefs.get('e1').schedule_level, SUPPLIER_DEFAULT_SCHEDULE_LEVEL)

  prefs.patch('e2', { schedule_level: 3 })
  assert.equal(applySupplierDefaultScheduleLevel({ ...args, envId: 'e2' }), false)
  assert.equal(prefs.get('e2').schedule_level, 3)

  // already a supplier account: a later tag edit keeps an operator's return to auto
  assert.equal(
    applySupplierDefaultScheduleLevel({ ...args, envId: 'e3', previousTag: supplierTag, previousOwner: SUPPLIER }),
    false,
  )
  assert.equal(prefs.get('e3').schedule_level, null)

  // an explicit level in the same request wins
  assert.equal(applySupplierDefaultScheduleLevel({ ...args, envId: 'e4', body: { schedule_level: null } }), false)
  assert.equal(prefs.get('e4').schedule_level, null)

  // platform account tagged for AFO routing (no owner) stays automatic
  assert.equal(applySupplierDefaultScheduleLevel({ ...args, envId: 'e5', nextOwner: null }), false)
  assert.equal(prefs.get('e5').schedule_level, null)
})

function fixture() {
  const id = 'gemini-old'
  const owners = new Map()
  const prefs = createGeminiSlotPrefs()
  const tags = new SupplierTagStore()
  const original = {
    id,
    name: 'old',
    proxy_id: 'proxy-supplier',
    max_concurrency: 1,
    auth_method: 'api_key',
    auth_state: 'authorized',
    models: ['gemini-3-pro'],
    models_discovered: true,
  }
  const envs = new Map([[id, original]])
  const responses = []
  const panel = createGeminiPanelHandler({
    json: (_, status, body) => {
      responses.push({ status, body })
      return { status, body }
    },
    readBody: async (req) => req.body,
    proxyPool: () => ({
      snapshot: () => ({
        proxies: [
          { id: 'proxy-supplier', enabled: true, status: 'ok', owner_user_id: SUPPLIER },
          { id: 'proxy-platform', enabled: true, status: 'ok', owner_user_id: null },
        ],
      }),
      getProxyByIdWithAuth: () => ({ url: 'socks5h://192.0.2.1:1080' }),
    }),
    getAfoConfig: () => ({ enabled: true, allow_external_owner_ids: true }),
    geminiSlotPrefs: prefs,
    supplierTagStore: tags,
    geminiOwnersRepo: {
      getOwner: (envId) => owners.get(envId),
      setOwner: (envId, owner) => owners.set(envId, owner),
      remove: (envId) => owners.delete(envId),
    },
    geminiScheduler: { clearRestriction() {}, invalidateCatalogCache() {} },
    callHost: async (op, payload) => {
      if (op === 'get') return envs.get(payload.id)
      if (op === 'create') {
        const created = { ...original, ...payload, id: 'gemini-new' }
        envs.set(created.id, created)
        return created
      }
      if (op === 'proxy-bind' || op === 'concurrency-set') {
        const changed = { ...envs.get(payload.id), ...payload }
        envs.set(payload.id, changed)
        return changed
      }
      throw new Error(op)
    },
  })
  return {
    id,
    prefs,
    tags,
    owners,
    responses,
    request: (body, path, method) => panel({ method, body }, { setHeader() {} }, path),
  }
}

const supplierBody = { owner_user_id: SUPPLIER, supplier_id: SUPPLIER, external_source: 'afo' }

test('supplier action on an untagged account gives it the top level', async () => {
  const f = fixture()
  const result = await f.request(supplierBody, `/api/panel/gemini/environments/${f.id}/supplier`, 'PATCH')
  assert.equal(result.status, 200)
  assert.equal(f.prefs.get(f.id).schedule_level, SUPPLIER_DEFAULT_SCHEDULE_LEVEL)
})

test('supplier action keeps a manual level', async () => {
  const f = fixture()
  f.prefs.patch(f.id, { schedule_level: 4 })
  const result = await f.request(supplierBody, `/api/panel/gemini/environments/${f.id}/supplier`, 'PATCH')
  assert.equal(result.status, 200)
  assert.equal(f.prefs.get(f.id).schedule_level, 4)
})

test('PATCH that makes the account a supplier account gives it the top level', async () => {
  const f = fixture()
  const result = await f.request(supplierBody, `/api/panel/gemini/environments/${f.id}`, 'PATCH')
  assert.equal(result.status, 200)
  assert.equal(f.prefs.get(f.id).schedule_level, SUPPLIER_DEFAULT_SCHEDULE_LEVEL)
})

test('PATCH on an existing supplier account does not undo a return to auto', async () => {
  const f = fixture()
  f.owners.set(f.id, SUPPLIER)
  f.tags.set('gemini', f.id, supplierTag)
  const result = await f.request(
    { ...supplierBody, name: 'renamed' },
    `/api/panel/gemini/environments/${f.id}`,
    'PATCH',
  )
  assert.equal(result.status, 200)
  assert.equal(f.prefs.get(f.id).schedule_level, null)
})

test('creating a supplier account starts it at the top level', async () => {
  const f = fixture()
  await f.request(
    {
      name: 'supplier env',
      proxy_id: 'proxy-supplier',
      auth_method: 'api_key',
      api_key: 'AIzaSyTestKeyValue1234567890',
      ...supplierBody,
    },
    '/api/panel/gemini/environments',
    'POST',
  )
  const created = f.responses.at(-1)
  assert.equal(created.status, 200, JSON.stringify(created.body))
  assert.equal(f.prefs.get('gemini-new').schedule_level, SUPPLIER_DEFAULT_SCHEDULE_LEVEL)
})

test('creating a platform account leaves the level automatic', async () => {
  const f = fixture()
  await f.request(
    {
      name: 'platform env',
      proxy_id: 'proxy-platform',
      auth_method: 'api_key',
      api_key: 'AIzaSyTestKeyValue1234567890',
      supplier_id: 'platform-self',
      external_source: 'afo',
    },
    '/api/panel/gemini/environments',
    'POST',
  )
  const created = f.responses.at(-1)
  assert.equal(created.status, 200, JSON.stringify(created.body))
  assert.equal(f.prefs.get('gemini-new').schedule_level, null)
})
