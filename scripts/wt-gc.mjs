#!/usr/bin/env node
/**
 * wt-gc.mjs — 工作树回收（报告默认，--apply 才动手）。
 *
 * 只回收同时满足：PR 已合并（或 HEAD 已在 origin/dev 里）+ 工作区干净 + 没有未推送提交 + 闲置超过阈值。
 * 删除用 `git worktree remove`（不加 --force），**永不 prune**；对侧登记的工作树交给对侧 git
 * （WSL 里用 git.exe 处理 X:/ 登记，Windows 里用 wsl.exe git 处理 /mnt/x 登记）。
 * 脏树 / 未推送 / 目录缺失 / afo / 锁定 一律只报告，不删。
 *
 * 用法：node scripts/wt-gc.mjs [--apply] [--delete-remote] [--include-closed]
 *        [--min-idle-hours N=6] [--distro Debian] [--jobs 6] [--json]
 * 推荐在 WSL 跑（WSL 侧 gh 已登录，能拿到 PR 状态）。
 */
import { spawn, spawnSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const IS_WIN = process.platform === 'win32'
const PROTECT_RE = /afo/i
const KEEP_BRANCHES = new Set(['main', 'master', 'dev'])
const ORPHAN_DIR_RE = /^(vm2api-wt-|_wt-rescue$|worktrees$)/

export function toLocal(p, isWin = IS_WIN) {
  const s = p.replace(/\\/g, '/')
  if (isWin) {
    const m = s.match(/^\/mnt\/([a-z])(\/.*)?$/i)
    return m ? `${m[1].toUpperCase()}:${m[2] || '/'}` : s
  }
  const m = s.match(/^([a-z]):(\/.*)?$/i)
  return m ? `/mnt/${m[1].toLowerCase()}${m[2] || '/'}` : s
}
export const sideOf = (p) => (/^[a-z]:[\\/]/i.test(p) ? 'win' : 'wsl')
const key = (p) => toLocal(p, false).replace(/\/+$/, '').toLowerCase()

export function parsePorcelain(text) {
  const out = []
  for (const block of text.split(/\r?\n\r?\n/)) {
    const e = {}
    for (const line of block.split(/\r?\n/)) {
      const [k, ...rest] = line.split(' ')
      if (!k) continue
      const v = rest.join(' ')
      if (k === 'worktree') e.path = v
      else if (k === 'HEAD') e.head = v
      else if (k === 'branch') e.branch = v.replace(/^refs\/heads\//, '')
      else if (k === 'locked') e.locked = v || true
      else if (k === 'detached' || k === 'bare') e[k] = true
    }
    if (e.path) out.push(e)
  }
  return out
}

/** PR 状态：同名分支任一 OPEN → open；否则任一 MERGED → merged；否则 closed。 */
export function prStateFor(prs, branch) {
  const hits = (prs || []).filter((p) => p.headRefName === branch)
  if (!hits.length) return null
  if (hits.some((p) => p.state === 'OPEN')) return 'open'
  if (hits.some((p) => p.state === 'MERGED')) return 'merged'
  return 'closed'
}

/** 纯函数：给出状态与是否可删。 */
export function classify(f, opts = { includeClosed: false, minIdleHours: 6 }) {
  const keep = (status, reason) => ({ status, reason, removable: false })
  if (f.isMain) return keep('main', '主工作区')
  if (PROTECT_RE.test(f.path) || PROTECT_RE.test(f.branch || '')) return keep('protected', 'AFO 长期保留')
  if (f.locked) return keep('locked', `已锁定 ${f.locked === true ? '' : f.locked}`.trim())
  if (!f.exists) return keep('missing', '登记在但目录不在：禁止 prune，需人工确认后在登记侧处理')
  if (f.pr === 'open') return keep('open', 'PR 未合并')
  const done = f.pr === 'merged' || (f.pr === null && f.inDev) || (f.pr === 'closed' && opts.includeClosed)
  if (!done) {
    const why = f.pr === 'closed' ? 'PR 已关闭未合并（加 --include-closed 才回收）' : '无 PR 且 HEAD 不在 origin/dev'
    return keep(f.pr === 'closed' ? 'closed' : 'no-pr', why)
  }
  if (f.dirty > 0)
    return keep(
      'ask-dirty',
      f.statusErr ? `读不到工作区状态（${f.statusErr}）：先问` : `已合并但有 ${f.dirty} 处未提交改动：先问`,
    )
  if (f.unpushed > 0) return keep('ask-unpushed', `已合并但有 ${f.unpushed} 个提交不在 origin：先问`)
  if (f.idleHours < opts.minIdleHours) return keep('recent', `闲置 ${f.idleHours.toFixed(1)}h < ${opts.minIdleHours}h`)
  return { status: 'remove', reason: f.pr ? `PR ${f.pr}` : 'HEAD 已在 origin/dev', removable: true }
}

function sh(cmd, args, cwd) {
  const r = spawnSync(cmd, args, { cwd, encoding: 'utf8', maxBuffer: 64 << 20 })
  return { ok: r.status === 0, out: (r.stdout || '').trim(), err: (r.stderr || r.error?.message || '').trim() }
}

/** 用登记侧的 git 跑命令：WSL 登记（/mnt/x）与 Windows 登记（X:/）互相读不懂对方写进 .git 的 gitdir。 */
export function registrarGit(regPath, args, { cwd = regPath, isWin = IS_WIN, distro = 'Debian' } = {}) {
  const same = sideOf(regPath) === (isWin ? 'win' : 'wsl')
  if (same) return ['git', ['-C', toLocal(cwd, isWin), ...args]]
  return isWin
    ? ['wsl.exe', ['-d', distro, '--', 'git', '-C', toLocal(cwd, false), ...args]]
    : ['git.exe', ['-C', toLocal(cwd, true), ...args]]
}

/** 异步执行，供并行探测（drvfs 上逐个 git status 很慢）。 */
function shAsync(cmd, args, cwd) {
  return new Promise((resolve) => {
    const p = spawn(cmd, args, { cwd })
    let out = ''
    let err = ''
    p.stdout.on('data', (d) => (out += d))
    p.stderr.on('data', (d) => (err += d))
    p.on('error', (e) => resolve({ ok: false, out: '', err: e.message }))
    p.on('close', (code) => resolve({ ok: code === 0, out: out.trim(), err: err.trim() }))
  })
}

async function pool(items, limit, fn) {
  let i = 0
  const run = async () => {
    while (i < items.length) await fn(items[i++])
  }
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, run))
}

function idleHours(local) {
  let gitdir = null
  try {
    const m = fs.readFileSync(path.join(local, '.git'), 'utf8').match(/^gitdir:\s*(.+)$/m)
    if (m) gitdir = toLocal(m[1].trim())
  } catch {}
  const probes = gitdir ? ['HEAD', 'logs/HEAD'].map((f) => path.join(gitdir, f)) : [local]
  let latest = 0
  for (const p of probes) {
    try {
      latest = Math.max(latest, fs.statSync(p).mtimeMs)
    } catch {}
  }
  return latest ? (Date.now() - latest) / 3.6e6 : Number.POSITIVE_INFINITY
}

function parseArgs(argv) {
  const o = {
    apply: false,
    deleteRemote: false,
    includeClosed: false,
    minIdleHours: 6,
    distro: 'Debian',
    json: false,
    jobs: 6,
  }
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    if (a === '--apply') o.apply = true
    else if (a === '--delete-remote') o.deleteRemote = true
    else if (a === '--include-closed') o.includeClosed = true
    else if (a === '--json') o.json = true
    else if (a === '--min-idle-hours') o.minIdleHours = Number(argv[++i])
    else if (a === '--distro') o.distro = argv[++i]
    else if (a === '--jobs') o.jobs = Math.max(1, Number(argv[++i]) || 1)
    else if (a === '-h' || a === '--help') {
      console.log(fs.readFileSync(fileURLToPath(import.meta.url), 'utf8').split('*/')[0])
      process.exit(0)
    } else throw new Error(`未知参数 ${a}`)
  }
  return o
}

async function main() {
  const o = parseArgs(process.argv.slice(2))
  const list = sh('git', ['worktree', 'list', '--porcelain'])
  if (!list.ok) throw new Error(`git worktree list 失败：${list.err}`)
  const entries = parsePorcelain(list.out)
  const mainReg = entries[0].path
  const mainLocal = toLocal(mainReg)
  const prRes = sh(
    'gh',
    ['pr', 'list', '--state', 'all', '--limit', '5000', '--json', 'headRefName,state,number'],
    mainLocal,
  )
  const prs = prRes.ok ? JSON.parse(prRes.out) : null
  if (!prs) console.warn(`[warn] gh 不可用（${prRes.err.split('\n')[0]}），只按“HEAD 是否已在 origin/dev”判断合并`)

  const facts = entries.map((e, i) => {
    const local = toLocal(e.path)
    const exists = fs.existsSync(local)
    const pr = prs && e.branch ? prStateFor(prs, e.branch) : null
    const f = { ...e, isMain: i === 0, local, exists, pr, dirty: 0, unpushed: 0, idleHours: Infinity, inDev: false }
    if (!f.isMain && exists && pr !== 'open' && !PROTECT_RE.test(e.path + (e.branch || ''))) {
      // 便宜的检查先做（主仓对象库里算）；只有“已完成”的候选才去跑慢的 git status
      f.inDev = sh('git', ['merge-base', '--is-ancestor', e.head, 'origin/dev'], mainLocal).ok
      const up = sh('git', ['rev-list', '--count', e.head, '--not', '--remotes=origin'], mainLocal)
      f.unpushed = up.ok ? Number(up.out) : 1
      f.idleHours = idleHours(local)
      f.probe = classify(f, o).removable // dirty=0 时可删 → 需要确认工作区是否真的干净
    }
    return f
  })
  await pool(
    facts.filter((f) => f.probe),
    o.jobs,
    async (f) => {
      const st = await shAsync(...registrarGit(f.path, ['status', '--porcelain'], { distro: o.distro }))
      f.dirty = st.ok ? st.out.split('\n').filter(Boolean).length : 1 // 读不到状态按脏处理
      if (!st.ok) f.statusErr = st.err.split('\n')[0] || 'git status 失败'
    },
  )
  const rows = facts.map(({ probe, ...f }) => ({ ...f, dirtyChecked: !!probe, ...classify(f, o) }))

  // 未登记的同级目录（孤儿）：只报告
  const registered = new Set(entries.map((e) => key(e.path)))
  const parent = path.dirname(mainLocal)
  const orphans = fs
    .readdirSync(parent, { withFileTypes: true })
    .filter((d) => d.isDirectory() && ORPHAN_DIR_RE.test(d.name))
    .map((d) => path.join(parent, d.name).replace(/\\/g, '/'))
    .filter((p) => !registered.has(key(p)))

  const actions = []
  if (o.apply) {
    for (const r of rows.filter((x) => x.removable)) {
      // 在主仓里、用登记侧的 git 执行 remove（不加 --force；失败就留着目录交给用户）
      const rm = sh(...registrarGit(r.path, ['worktree', 'remove', r.path], { cwd: mainReg, distro: o.distro }))
      const act = { path: r.path, branch: r.branch, removed: rm.ok, note: rm.ok ? '' : rm.err.split('\n')[0] }
      if (rm.ok && r.branch && !KEEP_BRANCHES.has(r.branch) && !PROTECT_RE.test(r.branch)) {
        act.branchDeleted = sh('git', ['branch', '-D', r.branch], mainLocal).ok // 提交都已在 origin（unpushed=0）
        if (
          o.deleteRemote &&
          r.pr === 'merged' &&
          sh('git', ['rev-parse', '-q', '--verify', `refs/remotes/origin/${r.branch}`], mainLocal).ok
        ) {
          act.remoteDeleted = sh('git', ['push', 'origin', '--delete', r.branch], mainLocal).ok
        }
      }
      actions.push(act)
    }
  }

  if (o.json) {
    console.log(JSON.stringify({ rows, orphans, actions }, null, 2))
    return
  }
  const order = [
    'remove',
    'ask-dirty',
    'ask-unpushed',
    'recent',
    'missing',
    'closed',
    'no-pr',
    'open',
    'locked',
    'protected',
    'main',
  ]
  rows.sort((a, b) => order.indexOf(a.status) - order.indexOf(b.status))
  const counts = {}
  for (const r of rows) {
    counts[r.status] = (counts[r.status] || 0) + 1
    console.log(`${r.status.padEnd(13)} ${(r.branch || '(detached)').slice(0, 44).padEnd(44)} ${r.path}  — ${r.reason}`)
  }
  for (const p of orphans)
    console.log(`${'orphan-dir'.padEnd(13)} ${''.padEnd(44)} ${p}  — 未登记目录：确认无用后由用户手动删`)
  console.log(
    `\n汇总：${Object.entries(counts)
      .map(([k, v]) => `${k}=${v}`)
      .join(' ')} orphan-dir=${orphans.length}`,
  )
  for (const a of actions) {
    console.log(
      `[apply] ${a.removed ? '已回收' : '回收失败（目录保留，请手动处理）'} ${a.path}${a.note ? ` — ${a.note}` : ''}${a.branchDeleted ? '；本地分支已删' : ''}${a.remoteDeleted ? '；远端分支已删' : ''}`,
    )
  }
  if (!o.apply && counts.remove)
    console.log(
      `加 --apply 回收上面 ${counts.remove} 个 remove 项（不加 --force、不 prune）；mbx 会自动回收对应 target。`,
    )
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch((err) => {
    console.error(`[wt-gc] ${err.message}`)
    process.exit(1)
  })
}
