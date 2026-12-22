/**
 * Gemini 客户 Key 绑定（`PUT /api/panel/gv/bindings`）的前端校验。
 *
 * 后端 `normalize_bindings` 会静默丢掉不合约的项（值不是数组、Key ID 不合规），
 * 再整表覆盖保存；所以提交前在这里严格拦下，保存后再核对服务端实际收下的内容。
 */
export type Bindings = Record<string, string[]>

/** 与后端 `KEY_ID_RE` 一致。 */
export const KEY_ID_RE = /^[A-Za-z0-9_\-:.]{1,128}$/

/**
 * 后端 `gv_bindings_put` 读请求体的上限（`read_json_body(body, 64 * 1024)`）。
 * 超过时后端读取失败，必须在发 PUT 之前拦下。
 */
export const MAX_BINDINGS_BODY_BYTES = 64 * 1024

/** PUT 的请求体；提交与体积校验共用，保证量的就是发出去的。 */
export function bindingsRequestBody(bindings: Bindings): string {
  return JSON.stringify({ bindings })
}

/** 请求体的 UTF-8 字节数（不是字符数：中文用户名一个字占 3 字节）。 */
export function bindingsBodyBytes(bindings: Bindings): number {
  return new TextEncoder().encode(bindingsRequestBody(bindings)).length
}

/**
 * 在原始 JSON 文本里找顶层对象的重复字段（`JSON.parse` 会让后一项静默覆盖前一项）。
 * 只认顶层对象的键：跳过字符串内容（含转义），嵌套的对象 / 数组只计深度。
 * 键按 JSON 字符串解码后比较，`"a\u006cice"` 与 `"alice"` 算同一个。
 * 文本不完整或不是对象时返回 null，交给 `JSON.parse` 报语法错误。
 */
export function findDuplicateTopLevelKey(text: string): string | null {
  const seen = new Set<string>()
  let depth = 0
  let topIsObject = false
  let expectKey = false
  let i = 0
  while (i < text.length) {
    const c = text[i]
    if (c === '"') {
      let j = i + 1
      while (j < text.length && text[j] !== '"') j += text[j] === '\\' ? 2 : 1
      if (j >= text.length) return null
      if (depth === 1 && topIsObject && expectKey) {
        let key: unknown
        try {
          key = JSON.parse(text.slice(i, j + 1))
        } catch {
          return null
        }
        if (typeof key !== 'string') return null
        if (seen.has(key)) return key
        seen.add(key)
        expectKey = false
      }
      i = j + 1
      continue
    }
    if (c === '{' || c === '[') {
      if (depth === 0) {
        topIsObject = c === '{'
        expectKey = topIsObject
      }
      depth += 1
    } else if (c === '}' || c === ']') {
      depth -= 1
      // 顶层值已结束（或括号不配对）：后面的内容交给 JSON.parse 判断。
      if (depth <= 0) return null
    } else if (c === ',' && depth === 1) {
      expectKey = topIsObject
    }
    i += 1
  }
  return null
}

export type BindingsDraftResult =
  { ok: true; bindings: Bindings } | { ok: false; error: string }

function isPlainObject(v: unknown): v is Record<string, unknown> {
  return (
    typeof v === 'object' &&
    v !== null &&
    !Array.isArray(v) &&
    Object.getPrototypeOf(v) === Object.prototype
  )
}

export function parseBindingsDraft(text: string): BindingsDraftResult {
  // 必须在 JSON.parse 之前查：解析后前一项已经被覆盖，回包比对也发现不了。
  const dup = findDuplicateTopLevelKey(text)
  if (dup != null) {
    return {
      ok: false,
      error: `客户用户名「${dup}」出现了不止一次，后一项会覆盖前一项；请合并成一项`,
    }
  }
  let raw: unknown
  try {
    raw = JSON.parse(text)
  } catch {
    return { ok: false, error: 'JSON 格式不对' }
  }
  if (!isPlainObject(raw)) {
    return {
      ok: false,
      error: '顶层必须是对象，例如 {"客户用户名": ["key_xxx"]}',
    }
  }
  const out = new Map<string, string[]>()
  for (const [user, value] of Object.entries(raw)) {
    const name = user.trim()
    if (!name) return { ok: false, error: '客户用户名不能为空' }
    if (out.has(name)) {
      return { ok: false, error: `客户用户名「${name}」重复（去掉首尾空格后）` }
    }
    if (!Array.isArray(value)) {
      return {
        ok: false,
        error: `「${name}」的值必须是 Key ID 数组，例如 ["key_xxx"]`,
      }
    }
    const ids: string[] = []
    for (const item of value) {
      if (typeof item !== 'string') {
        return {
          ok: false,
          error: `「${name}」里只能放字符串 Key ID，发现 ${JSON.stringify(item)}`,
        }
      }
      const id = item.trim()
      if (!id) return { ok: false, error: `「${name}」里有空的 Key ID` }
      if (!KEY_ID_RE.test(id)) {
        return {
          ok: false,
          error: `「${name}」的 Key ID「${id}」不合规（只允许字母、数字和 _-:.，最长 128 位）`,
        }
      }
      if (!ids.includes(id)) ids.push(id)
    }
    out.set(name, ids)
  }
  const bindings: Bindings = Object.fromEntries(out)
  const bytes = bindingsBodyBytes(bindings)
  if (bytes > MAX_BINDINGS_BODY_BYTES) {
    return {
      ok: false,
      error: `提交内容 ${bytes} 字节，超过服务端上限 ${MAX_BINDINGS_BODY_BYTES} 字节；请精简后再保存（未提交）`,
    }
  }
  return { ok: true, bindings }
}

/**
 * 服务端 PUT 回包里的 `bindings`：只有「普通对象、每个值都是字符串数组」才认作服务端
 * 实际保存的整表，可以直接写回缓存；其余形状一律返回 null（不可信，需要重新读取）。
 */
export function savedBindingsOf(saved: unknown): Bindings | null {
  if (!isPlainObject(saved)) return null
  const out: Bindings = {}
  for (const [user, keys] of Object.entries(saved)) {
    if (!Array.isArray(keys) || !keys.every((k) => typeof k === 'string')) {
      return null
    }
    out[user] = [...keys]
  }
  return out
}

/** 绑定查询的缓存状态：`useQuery` 的结果和 `qc.getQueryState()` 都满足。 */
export type BindingsQueryState =
  { status: string; fetchStatus: string; data?: unknown } | undefined

/**
 * 绑定表「可编辑、可提交」的唯一判定，渲染、输入、提交共用。满足时返回那份整表，
 * 否则 null（只能等待或重试）：
 * - 查询状态为 success，且数据是合法整表（读取时已校验，这里再校验一次）；
 * - 没有在途读取：`fetching` 与 `paused`（离线等待）都不行；
 * - 没有在途保存。
 * 「本次保存之后已读到写后数据」由保存流程在保存结束前落实：回包可信时先取消在途读取再把
 * 回包写进缓存；否则清空缓存（连同在途读取）再重新读取，能让本判定重新满足的只有写后才
 * 发出的读取。
 */
export function confirmedBindings(
  state: BindingsQueryState,
  saving: boolean
): Bindings | null {
  if (saving || state?.status !== 'success' || state.fetchStatus !== 'idle') {
    return null
  }
  const data = state.data
  return savedBindingsOf(isPlainObject(data) ? data.bindings : undefined)
}

/**
 * 比对提交的绑定与服务端返回的 `bindings`。返回差异说明，空数组表示完全一致
 * （Key 顺序不计）。
 */
export function diffSavedBindings(
  submitted: Bindings,
  saved: unknown
): string[] {
  const savedMap = isPlainObject(saved) ? saved : {}
  const issues: string[] = []
  for (const [user, keys] of Object.entries(submitted)) {
    const got = Object.prototype.hasOwnProperty.call(savedMap, user)
      ? savedMap[user]
      : undefined
    if (!Array.isArray(got)) {
      issues.push(`客户「${user}」没有被保存`)
      continue
    }
    const gotKeys = got.map(String)
    for (const k of keys) {
      if (!gotKeys.includes(k)) issues.push(`「${user}」的 Key「${k}」被丢弃`)
    }
    for (const k of gotKeys) {
      if (!keys.includes(k)) issues.push(`「${user}」多出 Key「${k}」`)
    }
  }
  for (const user of Object.keys(savedMap)) {
    if (!Object.prototype.hasOwnProperty.call(submitted, user)) {
      issues.push(`服务端多出客户「${user}」`)
    }
  }
  return issues
}
