/**
 * Gemini 客户 Key 绑定（`PUT /api/panel/gv/bindings`）的前端校验。
 *
 * 后端 `normalize_bindings` 会静默丢掉不合约的项（值不是数组、Key ID 不合规），
 * 再整表覆盖保存；所以提交前在这里严格拦下，保存后再核对服务端实际收下的内容。
 */
export type Bindings = Record<string, string[]>

/** 与后端 `KEY_ID_RE` 一致。 */
export const KEY_ID_RE = /^[A-Za-z0-9_\-:.]{1,128}$/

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
  return { ok: true, bindings: Object.fromEntries(out) }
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
