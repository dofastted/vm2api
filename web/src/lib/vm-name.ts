export type ParsedSlotCode = {
  prefix: 'vm-a' | 'vm-c' | 'g' | 'vm'
  providerRank: number
  seq: number
  code: string
}

function pad2(n: number): string {
  return String(n).padStart(2, '0')
}

/** 解析槽位编号：`vm-a-01` / `vm-c-01` / `g-01` / 旧 `vm-01` / `vm-codex-01` / `gemini-01`。 */
export function parseSlotCode(
  s: string | null | undefined
): ParsedSlotCode | null {
  const x = String(s || '').trim()
  if (!x) return null
  const ma = x.match(/^vm-a-0*(\d+)$/i)
  if (ma) {
    const seq = Number(ma[1])
    return seq > 0
      ? { prefix: 'vm-a', providerRank: 0, seq, code: `vm-a-${pad2(seq)}` }
      : null
  }
  const mc = x.match(/^vm-(?:c|codex)-0*(\d+)$/i)
  if (mc) {
    const seq = Number(mc[1])
    return seq > 0
      ? { prefix: 'vm-c', providerRank: 1, seq, code: `vm-c-${pad2(seq)}` }
      : null
  }
  const mg = x.match(/^(?:gemini:)?(?:g|gemini)-0*(\d+)$/i)
  if (mg) {
    const seq = Number(mg[1])
    return seq > 0
      ? { prefix: 'g', providerRank: 2, seq, code: `g-${pad2(seq)}` }
      : null
  }
  const mv = x.match(/^vm-0*(\d+)$/i)
  if (mv) {
    const seq = Number(mv[1])
    return seq > 0
      ? { prefix: 'vm', providerRank: 3, seq, code: `vm-${pad2(seq)}` }
      : null
  }
  return null
}

/** 从 `vm-a-07` / `vm-c-07` / `g-07` / `vm-07` / `07` / `7` 里解析出序号，解析不出返回 null。 */
export function parseVmNum(s: string | null | undefined): number | null {
  const parsed = parseSlotCode(s)
  if (parsed) return parsed.seq
  const x = String(s || '').trim()
  const m = x.match(/^0*(\d+)$/)
  return m ? Number(m[1]) : null
}

/**
 * 由名称派生槽位 id：纯数字名或旧 `vm-NN` 走 `vm-NN`，
 * 规范编号 `vm-a-NN` / `vm-c-NN` / `g-NN` 保持原样，其余清洗掉非法字符。
 * 清洗后开头的 `-`/`_` 去掉（`张三-1` 以前会变成 `-1`，这种 id 的 CRAG 槽删不掉）；
 * 只剩数字或什么都不剩时返回空串，交给后端自动编号。
 */
export function vmIdOf(name: string): string {
  const x = String(name || '').trim()
  const legacy = x.match(/^vm-0*(\d+)$/i) || x.match(/^0*(\d+)$/)
  if (legacy) {
    const n = Number(legacy[1])
    if (n > 0) return `vm-${pad2(n)}`
  }
  const id = x.replace(/[^a-zA-Z0-9_-]/g, '').replace(/^[^a-zA-Z0-9]+/, '')
  return /^\d*$/.test(id) ? '' : id
}
