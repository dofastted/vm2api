#!/usr/bin/env node
/**
 * wt-gc.mjs — 工作树回收（报告默认，--apply 才动手）。
 *
 * 只回收同时满足：PR 已合并（或 HEAD 已在 origin/dev 里）+ 工作区干净 + 没有未推送提交 + 闲置超过阈值。
 * `--apply` 先复核实时状态后用 `git worktree move` + `git worktree lock` 将工作树隔离锁定到可恢复的 `.wt-gc-staging-*` 目录（**不自动执行 `git worktree remove`、不加 `--force`、永不 prune，也不自动删本地或远端分支**）；`--delete-remote` 仅做只读身份、tip 与 live PR 核对（永久删除 worktree、删本地分支与删远端分支均由人工确认后手动执行）；对侧登记的工作树交给对侧 git
 * （WSL 里用 git.exe 处理 X:/ 登记，Windows 里用 wsl.exe git 处理 /mnt/x 登记）。
 * 脏树 / 未推送 / 目录缺失 / detached HEAD / 已隔离 / afo / 锁定 一律只报告，不处理。
 *
 * 用法：node tools/dev/wt-gc.mjs [--apply] [--delete-remote] [--include-closed]
 *        [--min-idle-hours N=6] [--distro Debian] [--jobs 6] [--json]
 * 推荐在 WSL 跑（WSL 侧 gh 已登录，能拿到 PR 状态）。
 */
import { spawn, spawnSync } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const IS_WIN = process.platform === 'win32'
const PROTECT_RE = /afo/i
const KEEP_BRANCHES = new Set(['main', 'master', 'dev'])
const ORPHAN_DIR_RE = /^(vm2api-wt-|_wt-rescue$|worktrees$)/
const STAGING_DIR_RE = /(?:^|[\\/])\.wt-gc-staging-[^\\/]+$/

export function toLocal(p, isWin = IS_WIN) {
  const s = p.replace(/\\/g, '/')
  if (isWin) {
    const m = s.match(/^\/mnt\/([a-z])(\/.*)?$/i)
    return m ? `${m[1].toUpperCase()}:${m[2] || '/'}` : s
  }
  const m = s.match(/^([a-z]):(\/.*)?$/i)
  return m ? `/mnt/${m[1].toLowerCase()}${m[2] || '/'}` : s
}
function appendPathPreservingDots(base, child, isWin = IS_WIN) {
  const b = toLocal(String(base || ''), isWin)
  const c = toLocal(String(child || ''), isWin).replace(/^\/+/, '')
  if (!b) return c
  if (!c) return b
  return b.endsWith('/') ? `${b}${c}` : `${b}/${c}`
}

export function resolveWorktreeGitDir(local, rawGitdir, isWin = IS_WIN) {
  const raw = String(rawGitdir || '').trim()
  if (!raw) return null
  const converted = toLocal(raw, isWin)
  const isAbs = isWin ? /^[a-z]:\//i.test(converted) || converted.startsWith('//') : converted.startsWith('/')
  if (isAbs) return converted
  if (isWin && converted.startsWith('/')) {
    const base = toLocal(String(local || ''), isWin)
    const drive = base.match(/^([a-z]:)/i)
    return drive ? `${drive[1]}${converted}` : converted
  }
  return appendPathPreservingDots(local, converted, isWin)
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

const HEX_SHA_RE = /^[0-9a-f]{40}$/i
const REPO_SEGMENT_RE = /^[a-z0-9](?:[a-z0-9._-]*[a-z0-9])?$/i

export function normalizeRepoSlug(slug) {
  if (typeof slug !== 'string') return null
  const parts = slug
    .trim()
    .replace(/^\/+|\/+$/g, '')
    .split('/')
  if (parts.length !== 2) return null
  const [owner, repo] = parts
  if (!owner || !repo || owner === '.' || owner === '..' || repo === '.' || repo === '..') return null
  if (!REPO_SEGMENT_RE.test(owner) || !REPO_SEGMENT_RE.test(repo)) return null
  return `${owner.toLowerCase()}/${repo.toLowerCase()}`
}

/** 从 GitHub remote URL 解析规范化的 `owner/repo` slug（无法确认归属 github.com 时返回 null）。 */
export function parseGithubRepoSlug(remoteUrl) {
  if (typeof remoteUrl !== 'string') return null
  const raw = remoteUrl.trim()
  if (!raw) return null
  const scp = raw.match(/^git@github\.com:([^/]+\/[^/]+?)(?:\.git)?$/i)
  if (scp) return normalizeRepoSlug(scp[1])
  let url
  try {
    url = new URL(raw)
  } catch {
    return null
  }
  if (!['https:', 'http:', 'ssh:', 'git:'].includes(url.protocol)) return null
  if (url.hostname.toLowerCase() !== 'github.com') return null
  const cleanPath = url.pathname.replace(/^\/+|\/+$/g, '').replace(/\.git$/i, '')
  return normalizeRepoSlug(cleanPath)
}

/** 判断远端 URL 是否内嵌了凭据/userinfo（仅放行无秘钥凭据的标准 `git@github.com:...` 与无密码的 `ssh://git@...`），避免经 `ls-remote` argv 暴露给本机进程表。 */
export function hasEmbeddedUrlCredentials(rawUrl) {
  if (typeof rawUrl !== 'string') return true
  const raw = rawUrl.trim()
  if (!raw || /[\0\r\n]/.test(raw)) return true
  if (/^git@github\.com:([^/]+\/[^/]+?)(?:\.git)?$/i.test(raw)) return false
  let url
  try {
    url = new URL(raw)
  } catch {
    return true
  }
  const afterScheme = raw.replace(/^[a-z][a-z0-9+.-]*:\/\//i, '')
  const rawAuthority = afterScheme.split(/[/?#]/, 1)[0]
  if (url.protocol === 'https:' || url.protocol === 'http:' || url.protocol === 'git:') {
    return url.username !== '' || url.password !== '' || rawAuthority.includes('@')
  }
  if (url.protocol === 'ssh:') {
    if (url.password !== '') return true
    if (rawAuthority.includes('@')) {
      const rawUserInfo = rawAuthority.slice(0, rawAuthority.lastIndexOf('@'))
      return rawUserInfo !== 'git'
    }
    return false
  }
  return true
}

const GIT_SECTION_NAME_RE = /^[a-z0-9-]+$/i
const GIT_VAR_NAME_RE = /^[a-z][a-z0-9-]*$/i
const STRIPPED_CONTROLLED_GIT_ENV_KEYS = new Set([
  'GIT_DIR',
  'GIT_WORK_TREE',
  'GIT_COMMON_DIR',
  'GIT_INDEX_FILE',
  'GIT_OBJECT_DIRECTORY',
  'GIT_ALTERNATE_OBJECT_DIRECTORIES',
  'GIT_NAMESPACE',
  'GIT_SUPER_PREFIX',
  'GIT_EXEC_PATH',
  'GIT_TERMINAL_PROMPT',
])

function isValidGitConfigKey(configKey) {
  if (typeof configKey !== 'string' || !configKey || /[\0\r\n]/.test(configKey)) return false
  const firstDot = configKey.indexOf('.')
  const lastDot = configKey.lastIndexOf('.')
  if (firstDot <= 0 || lastDot >= configKey.length - 1) return false
  const section = configKey.slice(0, firstDot)
  const varName = configKey.slice(lastDot + 1)
  return GIT_SECTION_NAME_RE.test(section) && GIT_VAR_NAME_RE.test(varName)
}

/** 构造用于配置探测与只读 Git 查询的安全环境（大小写无关剥离 `GIT_CONFIG*` 与仓库级覆盖变量，固定非交互提示）。 */
export function buildProbeGitEnv(baseEnv = process.env) {
  const probeEnv = {}
  for (const [k, v] of Object.entries(baseEnv || {})) {
    if (v === undefined) continue
    const upper = k.toUpperCase()
    if (/^GIT_CONFIG(?:_|$)/.test(upper)) continue
    if (STRIPPED_CONTROLLED_GIT_ENV_KEYS.has(upper)) continue
    probeEnv[k] = v
  }
  probeEnv.GIT_TERMINAL_PROMPT = '0'
  return probeEnv
}

/** 严格解析 `git config --null` 输出：拒绝非受控失败、非空 stderr（含仅空白字符）、截断输出、缺失结尾 NUL 或非法配置键。 */
export function parseStrictNullConfigEntries(res, { allowEmptyExit1 = false, allowValueless = false } = {}) {
  const raw = typeof res?.rawOut === 'string' ? res.rawOut : typeof res?.out === 'string' ? res.out : ''
  const rawErr = typeof res?.rawErr === 'string' ? res.rawErr : typeof res?.err === 'string' ? res.err : ''
  if (!res?.ok) {
    if (allowEmptyExit1 && res?.status === 1 && rawErr === '' && raw === '') {
      return { ok: true, entries: [], reason: null }
    }
    return { ok: false, entries: [], reason: '无法校验 Git URL 重写配置，拒绝删除远端分支' }
  }
  if (rawErr !== '') {
    return { ok: false, entries: [], reason: 'Git 配置读取出现异常输出，拒绝删除远端分支' }
  }
  if (!raw || !raw.endsWith('\0')) {
    return { ok: false, entries: [], reason: 'Git --null 配置输出不完整，拒绝删除远端分支' }
  }
  const body = raw.slice(0, -1)
  if (!body) {
    return { ok: false, entries: [], reason: 'Git --null 配置记录为空，拒绝删除远端分支' }
  }
  const records = body.split('\0')
  const entries = []
  for (const rec of records) {
    if (!rec) {
      return { ok: false, entries: [], reason: 'Git --null 配置存在空记录，拒绝删除远端分支' }
    }
    const nl = rec.indexOf('\n')
    const configKey = nl < 0 ? rec : rec.slice(0, nl)
    if (!isValidGitConfigKey(configKey)) {
      return { ok: false, entries: [], reason: '存在无法解析的 Git 配置键，拒绝删除远端分支' }
    }
    if (nl < 0) {
      if (!allowValueless) {
        return { ok: false, entries: [], reason: '存在无法解析的 Git URL 重写配置，拒绝删除远端分支' }
      }
      entries.push({ key: configKey, value: null })
    } else {
      entries.push({ key: configKey, value: rec.slice(nl + 1) })
    }
  }
  return { ok: true, entries, reason: null }
}

/** 解析并校验 `origin` 的 fetch URL 与 push URL 是否指向唯一且相同的 GitHub `owner/repo` 身份（任一缺失、无法解析、多目标或不一致均 fail-closed）。 */
export function resolveOriginRepoIdentity(cwd, run = sh, baseEnv = process.env) {
  const probeEnv = buildProbeGitEnv(baseEnv)
  const fetchRes = run('git', ['remote', 'get-url', '--all', 'origin'], cwd, { env: probeEnv })
  const pushRes = run('git', ['remote', 'get-url', '--push', '--all', 'origin'], cwd, { env: probeEnv })
  const fetchUrls = fetchRes.ok
    ? fetchRes.out
        .split(/\r?\n/)
        .map((s) => s.trim())
        .filter(Boolean)
    : []
  const pushUrls = pushRes.ok
    ? pushRes.out
        .split(/\r?\n/)
        .map((s) => s.trim())
        .filter(Boolean)
    : []

  if (!fetchRes.ok || !fetchUrls.length) {
    return { ok: false, originRepo: null, pushRepo: null, pushUrl: null, reason: 'origin fetch URL 未配置或读取失败' }
  }
  const fetchSlugs = new Set()
  for (const u of fetchUrls) {
    const slug = parseGithubRepoSlug(u)
    if (!slug) {
      return {
        ok: false,
        originRepo: null,
        pushRepo: null,
        pushUrl: null,
        reason: 'origin fetch URL 无法识别为 GitHub 仓库（已省略原始 URL）',
      }
    }
    fetchSlugs.add(slug)
  }
  if (fetchSlugs.size !== 1) {
    return {
      ok: false,
      originRepo: null,
      pushRepo: null,
      pushUrl: null,
      reason: 'origin 存在多个不一致的 fetch 仓库目标',
    }
  }
  const [fetchSlug] = [...fetchSlugs]

  if (!pushRes.ok || !pushUrls.length) {
    return {
      ok: false,
      originRepo: fetchSlug,
      pushRepo: null,
      pushUrl: null,
      reason: 'origin push URL 未配置或读取失败',
    }
  }
  if (pushUrls.length !== 1) {
    return {
      ok: false,
      originRepo: fetchSlug,
      pushRepo: null,
      pushUrl: null,
      reason: 'origin 存在多个 push URL 目标（禁止歧义推送）',
    }
  }
  const [pushUrl] = pushUrls
  const pushSlug = parseGithubRepoSlug(pushUrl)
  if (!pushSlug) {
    return {
      ok: false,
      originRepo: fetchSlug,
      pushRepo: null,
      pushUrl: null,
      reason: 'origin push URL 无法识别为 GitHub 仓库（已省略原始 URL）',
    }
  }
  if (fetchSlug !== pushSlug) {
    return {
      ok: false,
      originRepo: fetchSlug,
      pushRepo: pushSlug,
      pushUrl: null,
      reason: `origin fetch 仓库 (${fetchSlug}) 与 push 仓库 (${pushSlug}) 不一致`,
    }
  }
  return { ok: true, originRepo: fetchSlug, pushRepo: pushSlug, pushUrl, reason: null }
}

/** 构造绑定到指定 `github.com/owner/repo` 的 `gh pr list` 参数（不受 GH_HOST 环境变量劫持）。 */
export function buildGhPrListArgs(originRepo) {
  const slug = normalizeRepoSlug(originRepo)
  if (!slug) return null
  return [
    'pr',
    'list',
    '--repo',
    `github.com/${slug}`,
    '--state',
    'all',
    '--limit',
    '5000',
    '--json',
    'headRefName,state,number,headRefOid,isCrossRepository',
  ]
}

/** 构造实时检查同分支是否存在 OPEN PR 的 `gh pr list` 参数（绑定到 `github.com/owner/repo`）。 */
export function buildGhOpenPrCheckArgs(repoSlug, branch) {
  const slug = normalizeRepoSlug(repoSlug)
  if (!slug || typeof branch !== 'string' || !branch.trim()) return null
  return [
    'pr',
    'list',
    '--repo',
    `github.com/${slug}`,
    '--state',
    'open',
    '--head',
    branch,
    '--json',
    'number,state,headRefOid,headRefName,url,isCrossRepository',
    '--limit',
    '100',
  ]
}

/** 构造查询仓库元信息（fork 与 parent/source 上游）的 `gh api` 参数（绑定到 `github.com`）。 */
export function buildGhRepoInfoArgs(repoSlug) {
  const slug = normalizeRepoSlug(repoSlug)
  if (!slug) return null
  return ['api', '--hostname', 'github.com', `repos/${slug}`]
}

/** 构造实时检查指定上游仓库是否存在来自 `sourceRepoSlug:branch` 的 OPEN PR 的 `gh api` 参数。 */
export function buildGhOutboundOpenPrCheckArgs(targetRepoSlug, sourceRepoSlug, branch) {
  const target = normalizeRepoSlug(targetRepoSlug)
  const source = normalizeRepoSlug(sourceRepoSlug)
  if (!target || !source || typeof branch !== 'string' || !branch.trim()) return null
  const [sourceOwner] = source.split('/')
  return [
    'api',
    '--hostname',
    'github.com',
    '-X',
    'GET',
    `repos/${target}/pulls`,
    '-f',
    'state=open',
    '-f',
    `head=${sourceOwner}:${branch}`,
    '-f',
    'per_page=100',
  ]
}

/** 从本地 `remote.upstream.url` 提取已配置的 GitHub 上游仓库 target slug（异常或非 GitHub 目标 fail-closed）。 */
export function resolveUpstreamRepoTargets(cwd, originSlug, run = sh, baseEnv = process.env) {
  const normalizedOrigin = normalizeRepoSlug(originSlug)
  const res = run('git', ['config', '--includes', '--null', '--get-regexp', '^remote\\.upstream\\.url$'], cwd, {
    env: buildProbeGitEnv(baseEnv),
  })
  const parsed = parseStrictNullConfigEntries(res, { allowEmptyExit1: true, allowValueless: false })
  if (!parsed.ok) {
    return { ok: false, targets: [], reason: '无法读取本地 upstream remote 配置，拒绝删除远端分支' }
  }
  const targets = new Set()
  for (const { value } of parsed.entries) {
    const slug = parseGithubRepoSlug(value)
    if (!slug) {
      return { ok: false, targets: [], reason: '本地 upstream remote 无法识别为 GitHub 仓库，拒绝删除远端分支' }
    }
    if (slug !== normalizedOrigin) {
      targets.add(slug)
    }
  }
  return { ok: true, targets: [...targets], reason: null }
}

/** 通过 `gh api repos/<origin>` 解析 fork 的 `parent` / `source` 上游仓库 target slug（失败或字段异常 fail-closed）。 */
export function resolveGithubForkTargets(repoSlug, cwd, run = sh, baseEnv = process.env) {
  const ghArgs = buildGhRepoInfoArgs(repoSlug)
  if (!ghArgs) {
    return { ok: false, targets: [], reason: '仓库身份无效，无法校验 fork 上游关系' }
  }
  const originSlug = normalizeRepoSlug(repoSlug)
  const res = run('gh', ghArgs, cwd, { env: buildProbeGitEnv(baseEnv) })
  if (!res?.ok) {
    return { ok: false, targets: [], reason: '实时校验仓库 fork/上游关系失败，拒绝删除远端分支' }
  }
  let info
  try {
    info = JSON.parse(typeof res.rawOut === 'string' && res.rawOut ? res.rawOut : res.out || '')
  } catch {
    return { ok: false, targets: [], reason: '实时校验仓库 fork/上游关系返回非法 JSON，拒绝删除远端分支' }
  }
  if (!info || typeof info !== 'object' || Array.isArray(info) || typeof info.fork !== 'boolean') {
    return { ok: false, targets: [], reason: '实时校验仓库 fork/上游关系返回字段异常，拒绝删除远端分支' }
  }
  const targets = new Set()
  if (info.fork === true) {
    const parentSlug =
      info.parent && typeof info.parent === 'object' && !Array.isArray(info.parent)
        ? normalizeRepoSlug(info.parent.full_name)
        : null
    if (!parentSlug || parentSlug === originSlug) {
      return { ok: false, targets: [], reason: '实时校验 fork parent 仓库字段缺失或异常，拒绝删除远端分支' }
    }
    const sourceSlug =
      info.source && typeof info.source === 'object' && !Array.isArray(info.source)
        ? normalizeRepoSlug(info.source.full_name)
        : null
    if (!sourceSlug || sourceSlug === originSlug) {
      return { ok: false, targets: [], reason: '实时校验 fork source 仓库字段缺失或异常，拒绝删除远端分支' }
    }
    targets.add(parentSlug)
    targets.add(sourceSlug)
  }
  return { ok: true, targets: [...targets], reason: null }
}

/** 查询目标上游仓库中来自精确 `originSlug` + `branch` 的 OPEN PR（失败、截断或字段缺失均 fail-closed）。 */
export function checkNoLiveOutboundOpenPrs({ originSlug, targetSlug, branch, cwd, run = sh, env = process.env } = {}) {
  const normOrigin = normalizeRepoSlug(originSlug)
  const normTarget = normalizeRepoSlug(targetSlug)
  const ghArgs = buildGhOutboundOpenPrCheckArgs(normTarget, normOrigin, branch)
  if (!ghArgs) {
    return { ok: false, reason: '上游或源仓库身份无效，无法复核跨仓 OPEN PR 状态' }
  }
  const res = run('gh', ghArgs, cwd, { env: buildProbeGitEnv(env) })
  if (!res?.ok) {
    return { ok: false, reason: `实时校验上游 ${normTarget} OPEN PR 失败，拒绝删除远端分支` }
  }
  let prs
  try {
    prs = JSON.parse(typeof res.rawOut === 'string' && res.rawOut ? res.rawOut : res.out || '')
  } catch {
    return { ok: false, reason: `实时校验上游 ${normTarget} OPEN PR 返回非法 JSON，拒绝删除远端分支` }
  }
  if (!Array.isArray(prs)) {
    return { ok: false, reason: `实时校验上游 ${normTarget} OPEN PR 返回格式异常，拒绝删除远端分支` }
  }
  if (prs.length >= 100) {
    return {
      ok: false,
      reason: `实时校验上游 ${normTarget} OPEN PR 数量达到分页上限，fail-closed 拒绝删除远端分支`,
    }
  }
  for (const p of prs) {
    if (!p || typeof p !== 'object' || Array.isArray(p)) {
      return { ok: false, reason: `实时校验上游 ${normTarget} OPEN PR 返回元素异常，拒绝删除远端分支` }
    }
    if (String(p.state || '').toLowerCase() !== 'open') {
      return { ok: false, reason: `实时校验上游 ${normTarget} OPEN PR state 字段异常，拒绝删除远端分支` }
    }
    if (typeof p.head?.ref !== 'string' || p.head.ref !== branch) {
      return { ok: false, reason: `实时校验上游 ${normTarget} OPEN PR head.ref 字段异常，拒绝删除远端分支` }
    }
    const headRepoSlug =
      p.head?.repo && typeof p.head.repo === 'object' && !Array.isArray(p.head.repo)
        ? normalizeRepoSlug(p.head.repo.full_name)
        : null
    if (!headRepoSlug) {
      return { ok: false, reason: `实时校验上游 ${normTarget} OPEN PR head.repo 字段缺失或异常，拒绝删除远端分支` }
    }
    if (headRepoSlug === normOrigin) {
      return {
        ok: false,
        reason: `实时检测到指向上游 ${normTarget} 的 OPEN PR (#${p.number ?? '?'})，拒绝删除远端分支`,
      }
    }
  }
  return { ok: true, reason: null }
}

/** 删远端前实时复核同仓及上游目标均不存在来自该分支的 OPEN PR（任一查询失败、输出异常、达到分页上限或存在 OPEN PR 均 fail-closed）。 */
export function checkNoLiveOpenPrForBranch({ repoSlug, branch, cwd, run = sh, env = process.env } = {}) {
  const slug = normalizeRepoSlug(repoSlug)
  const ghArgs = buildGhOpenPrCheckArgs(repoSlug, branch)
  if (!slug || !ghArgs) {
    return { ok: false, reason: '仓库身份或分支名无效，无法复核远端 OPEN PR 状态' }
  }
  const res = run('gh', ghArgs, cwd, { env: buildProbeGitEnv(env) })
  if (!res?.ok) {
    return { ok: false, reason: '实时校验远端 OPEN PR 失败，拒绝删除远端分支' }
  }
  let prs
  try {
    prs = JSON.parse(typeof res.rawOut === 'string' && res.rawOut ? res.rawOut : res.out || '')
  } catch {
    return { ok: false, reason: '实时校验远端 OPEN PR 返回非法 JSON，拒绝删除远端分支' }
  }
  if (!Array.isArray(prs)) {
    return { ok: false, reason: '实时校验远端 OPEN PR 返回格式异常，拒绝删除远端分支' }
  }
  if (prs.length >= 100) {
    return { ok: false, reason: '实时校验远端 OPEN PR 数量达到分页上限，fail-closed 拒绝删除远端分支' }
  }
  for (const p of prs) {
    if (
      !p ||
      typeof p !== 'object' ||
      Array.isArray(p) ||
      typeof p.headRefName !== 'string' ||
      p.headRefName.trim().length === 0 ||
      p.headRefName !== branch ||
      p.state !== 'OPEN' ||
      typeof p.isCrossRepository !== 'boolean'
    ) {
      return { ok: false, reason: '实时校验远端 OPEN PR 返回字段异常，拒绝删除远端分支' }
    }
  }
  const openPr = prs.find((p) => !p.isCrossRepository && p.headRefName === branch && p.state === 'OPEN')
  if (openPr) {
    return {
      ok: false,
      reason: `实时检测到同分支 OPEN PR (#${openPr.number ?? '?'})，拒绝删除远端分支`,
    }
  }

  const upstreamRes = resolveUpstreamRepoTargets(cwd, slug, run, env)
  if (!upstreamRes.ok) {
    return { ok: false, reason: upstreamRes.reason }
  }
  const forkRes = resolveGithubForkTargets(slug, cwd, run, env)
  if (!forkRes.ok) {
    return { ok: false, reason: forkRes.reason }
  }
  const outboundTargets = new Set([...upstreamRes.targets, ...forkRes.targets])
  outboundTargets.delete(slug)
  for (const targetSlug of outboundTargets) {
    const outRes = checkNoLiveOutboundOpenPrs({
      originSlug: slug,
      targetSlug,
      branch,
      cwd,
      run,
      env,
    })
    if (!outRes.ok) {
      return { ok: false, reason: outRes.reason }
    }
  }
  return { ok: true, reason: null }
}

/** PR 状态：同名分支（忽略跨仓 fork PR）任一 OPEN → open；否则当传入 expectedHeadOid 时仅认有效且 headRefOid 精确匹配的 MERGED / CLOSED PR。 */
export function prStateFor(prs, branch, expectedHeadOid = null) {
  const hits = (prs || []).filter((p) => p.headRefName === branch && p.isCrossRepository !== true)
  if (!hits.length) return null
  if (hits.some((p) => p.state === 'OPEN')) return 'open'
  const hasExpectedArg = expectedHeadOid !== null && expectedHeadOid !== undefined
  if (hasExpectedArg && (typeof expectedHeadOid !== 'string' || !HEX_SHA_RE.test(expectedHeadOid))) {
    return null
  }
  const expected = hasExpectedArg ? expectedHeadOid.toLowerCase() : null
  const oidMatches = (p) => !expected || (typeof p.headRefOid === 'string' && p.headRefOid.toLowerCase() === expected)
  if (hits.some((p) => p.state === 'MERGED' && oidMatches(p))) return 'merged'
  if (hits.some((p) => p.state === 'CLOSED' && oidMatches(p))) return 'closed'
  return null
}

/** 校验远端分支是否可安全删除：fetch/push/PR 仓库身份三方严格一致、同仓 MERGED PR、headRefOid 与本地 HEAD 一致，且无同分支 OPEN PR。 */
export function canDeleteRemoteBranch(row, prs, { originRepo, pushRepo, prRepo } = {}) {
  const originSlug = normalizeRepoSlug(originRepo)
  const pushSlug = normalizeRepoSlug(pushRepo)
  const prSlug = normalizeRepoSlug(prRepo)
  if (!originSlug || !pushSlug || !prSlug || originSlug !== pushSlug || originSlug !== prSlug) {
    return { ok: false, reason: 'origin fetch/push 与 PR 查询仓库身份不一致或无法识别' }
  }
  if (row?.pr !== 'merged') return { ok: false, reason: 'PR 未处于 merged 状态' }
  if (!row?.branch || KEEP_BRANCHES.has(row.branch) || PROTECT_RE.test(row.branch)) {
    return { ok: false, reason: '受保护分支禁止删除远端' }
  }
  if (typeof row?.head !== 'string' || !HEX_SHA_RE.test(row.head)) {
    return { ok: false, reason: '工作区 HEAD SHA 无效' }
  }
  const expectedOid = row.head.toLowerCase()
  const sameRepo = (prs || []).filter((p) => p.headRefName === row.branch && p.isCrossRepository !== true)
  if (sameRepo.some((p) => p.state === 'OPEN')) {
    return { ok: false, reason: '存在同分支名的 OPEN PR' }
  }
  const matched = sameRepo.some(
    (p) =>
      p.isCrossRepository === false &&
      p.state === 'MERGED' &&
      p.headRefName === row.branch &&
      typeof p.headRefOid === 'string' &&
      p.headRefOid.toLowerCase() === expectedOid,
  )
  if (!matched) {
    return { ok: false, reason: '未找到同仓且 headRefOid 匹配的已合并 PR' }
  }
  return { ok: true, expectedOid }
}

/** 检查是否存在可改写已验证 `targetUrl` 的 Git `url.*.insteadOf` / `url.*.pushInsteadOf` 规则（fail-closed）。 */
export function checkTargetUrlNotRewritten(targetUrl, cwd, run = sh, baseEnv = process.env) {
  if (typeof targetUrl !== 'string' || !targetUrl.trim()) {
    return { ok: false, reason: '目标 push URL 无效，无法校验 Git URL 重写规则' }
  }
  const res = run(
    'git',
    ['config', '--includes', '--null', '--get-regexp', '^url\\..*\\.(insteadof|pushinsteadof)$'],
    cwd,
    { env: buildProbeGitEnv(baseEnv) },
  )
  const parsed = parseStrictNullConfigEntries(res, { allowEmptyExit1: true, allowValueless: false })
  if (!parsed.ok) {
    return { ok: false, reason: parsed.reason }
  }
  for (const { key: configKey, value: prefix } of parsed.entries) {
    if (!/^url\.[\s\S]*\.(?:insteadof|pushinsteadof)$/i.test(configKey)) {
      return { ok: false, reason: '存在异常的 Git URL 重写配置，拒绝删除远端分支' }
    }
    if (prefix === '' || targetUrl.startsWith(prefix)) {
      return { ok: false, reason: '检测到匹配目标 URL 的 Git insteadOf / pushInsteadOf 重写规则，拒绝删除远端分支' }
    }
  }
  return { ok: true, reason: null }
}

const GITHUB_URL_SUBSECTION_RE = /^https:\/\/github\.com(?:\/[^\r\n"\0]*)?$/i
const ALLOWED_CREDENTIAL_VARS = new Set(['helper', 'usehttppath', 'username'])
const ALLOWED_HTTP_VARS = new Set([
  'proxy',
  'sslcainfo',
  'sslcapath',
  'sslverify',
  'sslbackend',
  'version',
  'lowspeedlimit',
  'lowspeedtime',
])

function escapeGitConfigString(value) {
  return value.replace(/\\/g, '\\\\').replace(/"/g, '\\"').replace(/\n/g, '\\n').replace(/\t/g, '\\t')
}

function serializeAllowlistedConfigEntry(entry) {
  if (!entry || typeof entry.key !== 'string' || entry.key.includes('\0') || entry.key.includes('\r')) {
    return null
  }
  const firstDot = entry.key.indexOf('.')
  const lastDot = entry.key.lastIndexOf('.')
  if (firstDot <= 0 || lastDot < firstDot || lastDot >= entry.key.length - 1) return null
  const section = entry.key.slice(0, firstDot).toLowerCase()
  const sub = firstDot === lastDot ? null : entry.key.slice(firstDot + 1, lastDot)
  const varName = entry.key.slice(lastDot + 1).toLowerCase()
  if (!GIT_VAR_NAME_RE.test(varName)) return null
  if (sub !== null && (/[\0\r\n]/.test(sub) || !GITHUB_URL_SUBSECTION_RE.test(sub))) return null

  const allowed =
    (section === 'core' && sub === null && varName === 'sshcommand') ||
    (section === 'ssh' && sub === null && varName === 'variant') ||
    (section === 'credential' && ALLOWED_CREDENTIAL_VARS.has(varName)) ||
    (section === 'http' && ALLOWED_HTTP_VARS.has(varName))
  if (!allowed) return null

  const header = sub === null ? `[${section}]` : `[${section} "${escapeGitConfigString(sub)}"]`
  if (entry.value === null) {
    if (varName !== 'sslverify' && varName !== 'usehttppath') return null
    return `${header}\n\t${varName}\n`
  }
  if (typeof entry.value !== 'string' || /[\0\r]/.test(entry.value)) return null
  return `${header}\n\t${varName} = "${escapeGitConfigString(entry.value)}"\n`
}

/** 读取配置快照、在快照内二次验证无改写规则，并创建隔离 `GIT_DIR` + `GIT_CONFIG_GLOBAL` 防止 `ls-remote` / `push` 读取仓库或环境中的重写配置。 */
export function createControlledGitEnv(targetUrl, cwd, run = sh, baseEnv = process.env) {
  if (typeof targetUrl !== 'string' || !targetUrl.trim()) {
    return { ok: false, reason: '目标 push URL 无效，无法创建受控 Git 环境' }
  }
  const probeEnv = buildProbeGitEnv(baseEnv)
  const listRes = run('git', ['config', '--includes', '--null', '--list'], cwd, { env: probeEnv })
  const parsed = parseStrictNullConfigEntries(listRes, { allowEmptyExit1: true, allowValueless: true })
  if (!parsed.ok) {
    return { ok: false, reason: parsed.reason }
  }

  const safeBlocks = []
  for (const entry of parsed.entries) {
    if (/^url\.[\s\S]*\.(?:insteadof|pushinsteadof)$/i.test(entry.key)) {
      if (entry.value === null || entry.value === '' || targetUrl.startsWith(entry.value)) {
        return {
          ok: false,
          reason: '检测到匹配目标 URL 的 Git insteadOf / pushInsteadOf 重写规则，拒绝删除远端分支',
        }
      }
      continue
    }
    const serialized = serializeAllowlistedConfigEntry(entry)
    if (serialized) safeBlocks.push(serialized)
  }

  let tempDir = null
  try {
    tempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'wtgc-git-'))
    fs.chmodSync(tempDir, 0o700)
    const bareDir = path.join(tempDir, 'bare.git')
    fs.mkdirSync(path.join(bareDir, 'objects'), { recursive: true, mode: 0o700 })
    fs.mkdirSync(path.join(bareDir, 'refs'), { recursive: true, mode: 0o700 })
    fs.writeFileSync(path.join(bareDir, 'HEAD'), 'ref: refs/heads/main\n', { mode: 0o600 })
    fs.writeFileSync(path.join(bareDir, 'config'), '[core]\n\trepositoryformatversion = 0\n\tbare = true\n', {
      mode: 0o600,
    })
    const safeConfigPath = path.join(tempDir, 'safe.gitconfig')
    fs.writeFileSync(safeConfigPath, safeBlocks.join(''), { mode: 0o600 })

    const env = {}
    for (const [k, v] of Object.entries(baseEnv || {})) {
      if (v === undefined) continue
      const upper = k.toUpperCase()
      if (/^GIT_CONFIG(?:_|$)/.test(upper)) continue
      if (STRIPPED_CONTROLLED_GIT_ENV_KEYS.has(upper)) continue
      env[k] = v
    }
    env.GIT_DIR = bareDir
    env.GIT_CONFIG_NOSYSTEM = '1'
    env.GIT_CONFIG_GLOBAL = safeConfigPath
    env.GIT_TERMINAL_PROMPT = '0'

    return {
      ok: true,
      env,
      tempDir,
      cleanup: () => {
        try {
          fs.rmSync(tempDir, { recursive: true, force: true })
        } catch {}
      },
    }
  } catch {
    if (tempDir) {
      try {
        fs.rmSync(tempDir, { recursive: true, force: true })
      } catch {}
    }
    return { ok: false, reason: '无法创建受控 Git 运行环境，拒绝删除远端分支' }
  }
}

/** 只读核对 fetch/push/PR 三方仓库身份、PR 状态、实时 live tip 与 live OPEN PR（仅 opt-in `--delete-remote` 执行；因 GitHub 无 PR 状态+删分支原子接口，核对通过后仍不自动执行 `git push :refs/heads/...`，由人工确认后手动删除）。 */
export function deleteRemoteBranchIfSafe(
  row,
  prs,
  { originRepo, pushRepo, prRepo, pushUrl, cwd, run = sh, env = process.env } = {},
) {
  const skip = (remoteSkipReason) => ({ remoteDeleted: false, manualDeleteVerified: false, remoteSkipReason })
  const check = canDeleteRemoteBranch(row, prs, { originRepo, pushRepo, prRepo })
  if (!check.ok) {
    return skip(check.reason)
  }
  const expectedSlug = normalizeRepoSlug(originRepo)
  let targetUrl = null
  if (typeof pushUrl === 'string' && pushUrl.trim()) {
    const trimmedUrl = pushUrl.trim()
    if (parseGithubRepoSlug(trimmedUrl) !== expectedSlug) {
      return skip('显式 pushUrl 与已验证仓库身份不一致')
    }
    targetUrl = trimmedUrl
  } else {
    const live = resolveOriginRepoIdentity(cwd, run, env)
    if (!live.ok || live.originRepo !== expectedSlug || !live.pushUrl) {
      return skip(live.reason || '实时 origin 身份校验失败')
    }
    targetUrl = live.pushUrl
  }
  if (hasEmbeddedUrlCredentials(targetUrl)) {
    return skip('远端 URL 包含内嵌凭据，拒绝传入 Git 命令行参数（请改用 Git credential helper）')
  }
  const rwCheck = checkTargetUrlNotRewritten(targetUrl, cwd, run, env)
  if (!rwCheck.ok) {
    return skip(rwCheck.reason)
  }
  const controlled = createControlledGitEnv(targetUrl, cwd, run, env)
  if (!controlled.ok) {
    return skip(controlled.reason)
  }
  try {
    const ls = run('git', ['ls-remote', '--heads', targetUrl, `refs/heads/${row.branch}`], cwd, {
      env: controlled.env,
    })
    const remoteOid = ls.ok ? parseRemoteHeadOid(ls.out, row.branch) : null
    if (!remoteOid) {
      return skip(ls.ok ? '远端分支已不存在' : 'ls-remote 校验失败（已省略原始错误输出）')
    }
    if (remoteOid !== check.expectedOid) {
      return skip(`远端 tip (${remoteOid.slice(0, 8)}) 与已合并 PR (${check.expectedOid.slice(0, 8)}) 不一致`)
    }
    const openPrCheck = checkNoLiveOpenPrForBranch({
      repoSlug: expectedSlug,
      branch: row.branch,
      cwd,
      run,
      env,
    })
    if (!openPrCheck.ok) {
      return skip(openPrCheck.reason)
    }
    return {
      remoteDeleted: false,
      manualDeleteVerified: true,
      repoSlug: expectedSlug,
      expectedOid: check.expectedOid,
      branch: row.branch,
      remoteSkipReason:
        'GitHub 无法在删除远端分支时原子校验无新建/重开 OPEN PR，已跳过自动远端删除（请人工确认无 OPEN PR 后再手动删除）',
    }
  } finally {
    controlled.cleanup()
  }
}

/** 从 `git ls-remote --heads origin refs/heads/<branch>` 输出提取精确匹配的 40-hex OID。 */
export function parseRemoteHeadOid(lsRemoteOut, branch) {
  if (typeof lsRemoteOut !== 'string' || !branch) return null
  const wantRef = `refs/heads/${branch}`
  for (const rawLine of lsRemoteOut.split(/\r?\n/)) {
    const line = rawLine.trim()
    if (!line) continue
    const [oid, ref] = line.split(/\s+/, 2)
    if (ref === wantRef && HEX_SHA_RE.test(oid || '')) {
      return oid.toLowerCase()
    }
  }
  return null
}

/** 纯函数：给出状态与是否可删。 */
export function classify(f, opts = { includeClosed: false, minIdleHours: 6 }) {
  const keep = (status, reason) => ({ status, reason, removable: false })
  if (f.isMain) return keep('main', '主工作区')
  if (PROTECT_RE.test(f.path) || PROTECT_RE.test(f.branch || '')) return keep('protected', 'AFO 长期保留')
  if (f.locked) return keep('locked', `已锁定 ${f.locked === true ? '' : f.locked}`.trim())
  if (STAGING_DIR_RE.test(String(f.path || '').replace(/[\\/]+$/, ''))) {
    return keep('staged', '已隔离工作区（可恢复）：确认无并发使用后请手动 unlock 并 git worktree remove')
  }
  if (!f.exists) return keep('missing', '登记在但目录不在：禁止 prune，需人工确认后在登记侧处理')
  if (f.detached || !f.branch) {
    return keep('detached', 'detached HEAD 工作区不自动回收（避免与并发提交竞争导致孤儿提交）：请手动确认后删除')
  }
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

function sh(cmd, args, cwd, opts = {}) {
  const r = spawnSync(cmd, args, {
    cwd,
    env: opts.env || process.env,
    encoding: 'utf8',
    maxBuffer: 64 << 20,
  })
  const rawOut = r.stdout || ''
  const rawErr = r.stderr || r.error?.message || ''
  return {
    ok: r.status === 0,
    status: r.status,
    out: rawOut.trim(),
    rawOut,
    err: rawErr.trim(),
    rawErr,
  }
}

/** 用登记侧的 git 跑命令：WSL 登记（/mnt/x）与 Windows 登记（X:/）互相读不懂对方写进 .git 的 gitdir。 */
export function registrarGit(regPath, args, { cwd = regPath, isWin = IS_WIN, distro = 'Debian' } = {}) {
  const same = sideOf(regPath) === (isWin ? 'win' : 'wsl')
  if (same) return ['git', ['-C', toLocal(cwd, isWin), ...args]]
  return isWin
    ? ['wsl.exe', ['-d', distro, '--', 'git', '-C', toLocal(cwd, false), ...args]]
    : ['git.exe', ['-C', toLocal(cwd, true), ...args]]
}

export function buildWorktreeStatusArgs() {
  return ['status', '--porcelain', '--untracked-files=all']
}

/** 复核 worktree 实时状态与 idle 阈值，经 `worktree move` + `worktree lock` 隔离并复检（异常即解锁回滚）；保留为可恢复的已锁定 staging 目录，不自动执行 `git worktree remove` 或删本地分支。 */
export function deleteLocalWorktreeAndBranchIfUnchanged({
  wtPath,
  branch,
  expectedOid,
  rootDir,
  regRootDir = rootDir,
  minIdleHours = 0,
  distro = 'Debian',
  run = sh,
  env = process.env,
  isWin = IS_WIN,
} = {}) {
  const fail = (reason, extra = {}) => ({
    removed: false,
    staged: false,
    stagingPath: null,
    actualPath: wtPath || null,
    locked: false,
    rollbackFailed: false,
    branchDeleted: false,
    reason,
    ...extra,
  })
  if (!wtPath || !rootDir || typeof expectedOid !== 'string' || !HEX_SHA_RE.test(expectedOid)) {
    return fail('工作区参数或期望 HEAD SHA 无效')
  }
  const trimmedWtPath = String(wtPath || '').replace(/[\\/]+$/, '')
  if (STAGING_DIR_RE.test(trimmedWtPath)) {
    return fail('工作区已处于隔离目录，请确认无并发使用后手动 unlock 并执行 git worktree remove')
  }
  const expected = expectedOid.toLowerCase()
  if (typeof branch !== 'string' || !branch.length) {
    return fail('detached HEAD 工作区不自动回收（避免与并发提交竞争导致孤儿提交），请手动确认后删除')
  }
  if (/[\x00-\x1f\x7f]/.test(branch)) {
    return fail('分支名包含非法控制字符，拒绝隔离')
  }
  if (KEEP_BRANCHES.has(branch) || PROTECT_RE.test(branch)) {
    return fail('受保护分支禁止隔离')
  }
  if (PROTECT_RE.test(wtPath)) {
    return fail('受保护工作区禁止隔离')
  }

  const probeEnv = buildProbeGitEnv(env)
  const localRoot = toLocal(rootDir, isWin)
  const refName = `refs/heads/${branch}`

  const verifyTargetState = (targetPath) => {
    if (typeof minIdleHours === 'number' && Number.isFinite(minIdleHours) && minIdleHours > 0) {
      const localTarget = toLocal(targetPath, isWin)
      if (!fs.existsSync(localTarget) || idleHours(localTarget, { failClosed: true, isWin }) < minIdleHours) {
        return `工作区路径缺失或闲置时间不足 ${minIdleHours}h，拒绝删除`
      }
    }

    const [headCmd, headArgs] = registrarGit(targetPath, ['rev-parse', '--verify', 'HEAD'], { isWin, distro })
    const headRes = run(headCmd, headArgs, localRoot, { env: probeEnv })
    if (
      !headRes?.ok ||
      typeof headRes.out !== 'string' ||
      !HEX_SHA_RE.test(headRes.out.trim()) ||
      headRes.out.trim().toLowerCase() !== expected
    ) {
      return '工作区实时 HEAD 已变化或无法校验，拒绝删除'
    }

    const [stCmd, stArgs] = registrarGit(targetPath, buildWorktreeStatusArgs(), { isWin, distro })
    const stRes = run(stCmd, stArgs, localRoot, { env: probeEnv })
    const stOut = typeof stRes?.rawOut === 'string' ? stRes.rawOut : stRes?.out || ''
    if (!stRes?.ok || stOut.split(/\r?\n/).some(Boolean)) {
      return '工作区实时状态不干净或读取失败，拒绝删除'
    }

    const [symCmd, symArgs] = registrarGit(targetPath, ['symbolic-ref', '--quiet', 'HEAD'], { isWin, distro })
    const symRes = run(symCmd, symArgs, localRoot, { env: probeEnv })
    if (!symRes?.ok || typeof symRes.out !== 'string' || symRes.out.trim() !== refName) {
      return '工作区当前检出分支已变化或处于 detached 状态，拒绝删除'
    }
    const refRes = run('git', ['-C', localRoot, 'rev-parse', '--verify', refName], localRoot, { env: probeEnv })
    if (
      !refRes?.ok ||
      typeof refRes.out !== 'string' ||
      !HEX_SHA_RE.test(refRes.out.trim()) ||
      refRes.out.trim().toLowerCase() !== expected
    ) {
      return '本地分支引用已移动或不存在，拒绝删除'
    }
    return null
  }

  const preListRes = run('git', ['-C', localRoot, 'worktree', 'list', '--porcelain'], localRoot, { env: probeEnv })
  if (!preListRes?.ok) {
    return fail('无法读取 worktree list，拒绝隔离')
  }
  const preEntries = parsePorcelain(typeof preListRes.rawOut === 'string' ? preListRes.rawOut : preListRes.out || '')
  const wtKey = key(wtPath)
  const preEntry = preEntries.find((e) => key(e.path) === wtKey)
  if (!preEntry) {
    return fail('工作区未在 worktree list 中登记，拒绝隔离')
  }
  if (preEntries[0] && key(preEntries[0].path) === wtKey) {
    return fail('主工作区禁止隔离')
  }
  if (preEntry.locked) {
    return fail('工作区已锁定，拒绝隔离')
  }
  if (preEntry.branch !== branch || preEntry.detached) {
    return fail('worktree list 记录的检出分支与候选不一致，拒绝隔离')
  }

  const preCheckErr = verifyTargetState(wtPath)
  if (preCheckErr) {
    return fail(preCheckErr)
  }

  const pathMod = sideOf(wtPath) === 'win' ? path.win32 : path.posix
  const token = `${process.pid}-${crypto.randomBytes(6).toString('hex')}`
  const stagingRegPath = pathMod.join(pathMod.dirname(trimmedWtPath), `.wt-gc-staging-${token}`)

  const [mvCmd, mvArgs] = registrarGit(wtPath, ['worktree', 'move', wtPath, stagingRegPath], {
    cwd: regRootDir,
    isWin,
    distro,
  })
  const mvRes = run(mvCmd, mvArgs, localRoot, { env: probeEnv })
  if (!mvRes?.ok) {
    return fail(mvRes?.err?.split('\n')[0] || 'git worktree move 隔离失败，拒绝隔离')
  }

  const rollbackMove = (reason, shouldUnlock = false) => {
    if (shouldUnlock) {
      const [ulCmd, ulArgs] = registrarGit(wtPath, ['worktree', 'unlock', stagingRegPath], {
        cwd: regRootDir,
        isWin,
        distro,
      })
      const ulRes = run(ulCmd, ulArgs, localRoot, { env: probeEnv })
      if (!ulRes?.ok) {
        return {
          reason: `${reason}（解锁隔离工作区失败: ${ulRes?.err?.split('\n')[0] || '未知错误'}；已保留在 ${stagingRegPath}）`,
          stagingPath: stagingRegPath,
          actualPath: stagingRegPath,
          locked: true,
          rollbackFailed: true,
        }
      }
    }
    const [rbCmd, rbArgs] = registrarGit(wtPath, ['worktree', 'move', stagingRegPath, wtPath], {
      cwd: regRootDir,
      isWin,
      distro,
    })
    const rbRes = run(rbCmd, rbArgs, localRoot, { env: probeEnv })
    if (!rbRes?.ok) {
      let relocked = false
      if (shouldUnlock) {
        const [reCmd, reArgs] = registrarGit(wtPath, ['worktree', 'lock', '--reason', 'wt-gc-staged', stagingRegPath], {
          cwd: regRootDir,
          isWin,
          distro,
        })
        relocked = Boolean(run(reCmd, reArgs, localRoot, { env: probeEnv })?.ok)
      }
      const statusSuffix = relocked ? '已重新锁定保留' : '保留'
      return {
        reason: `${reason}（回滚 move 失败: ${rbRes?.err?.split('\n')[0] || '未知错误'}；隔离目录${statusSuffix}在 ${stagingRegPath}）`,
        stagingPath: stagingRegPath,
        actualPath: stagingRegPath,
        locked: relocked,
        rollbackFailed: true,
      }
    }
    return {
      reason,
      stagingPath: null,
      actualPath: wtPath,
      locked: false,
      rollbackFailed: false,
    }
  }

  const [lockCmd, lockArgs] = registrarGit(wtPath, ['worktree', 'lock', '--reason', 'wt-gc-staged', stagingRegPath], {
    cwd: regRootDir,
    isWin,
    distro,
  })
  const lockRes = run(lockCmd, lockArgs, localRoot, { env: probeEnv })
  if (!lockRes?.ok) {
    const baseReason = lockRes?.err?.split('\n')[0] || 'git worktree lock 失败，已回滚隔离'
    const rb = rollbackMove(baseReason, false)
    return fail(rb.reason, rb)
  }

  const postMoveErr = verifyTargetState(stagingRegPath)
  if (postMoveErr) {
    const rb = rollbackMove(postMoveErr, true)
    return fail(rb.reason, rb)
  }

  return {
    removed: false,
    staged: true,
    stagingPath: stagingRegPath,
    actualPath: stagingRegPath,
    locked: true,
    rollbackFailed: false,
    branchDeleted: false,
    reason: null,
  }
}

/** 异步执行，供并行探测（drvfs 上逐个 git status 很慢）。 */
function shAsync(cmd, args, cwd, opts = {}) {
  return new Promise((resolve) => {
    const p = spawn(cmd, args, { cwd, env: opts.env || process.env })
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

export function idleHours(local, { failClosed = false, isWin = IS_WIN } = {}) {
  let gitdir = null
  try {
    const m = fs.readFileSync(appendPathPreservingDots(local, '.git', isWin), 'utf8').match(/^gitdir:\s*(.+)$/m)
    if (m) gitdir = resolveWorktreeGitDir(local, m[1], isWin)
  } catch {}
  const probes = gitdir ? ['HEAD', 'logs/HEAD'].map((f) => appendPathPreservingDots(gitdir, f, isWin)) : [local]
  let latest = 0
  for (const p of probes) {
    try {
      latest = Math.max(latest, fs.statSync(p).mtimeMs)
    } catch {}
  }
  return latest ? (Date.now() - latest) / 3.6e6 : failClosed ? 0 : Number.POSITIVE_INFINITY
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

export function buildApplyAction(row, localRes, remoteRes = null) {
  const staged = Boolean(localRes.staged)
  const act = {
    path: row.path,
    branch: row.branch,
    staged,
    stagingPath: localRes.stagingPath || null,
    actualPath: localRes.actualPath || (staged ? localRes.stagingPath || null : row.path || null),
    locked: Boolean(localRes.locked ?? staged),
    rollbackFailed: Boolean(localRes.rollbackFailed),
    removed: localRes.removed,
    branchDeleted: localRes.branchDeleted,
    note: localRes.reason || '',
  }
  if (remoteRes) {
    act.remoteDeleted = false
    act.remoteManualCandidate = Boolean(remoteRes.manualDeleteVerified)
    if (remoteRes.repoSlug) act.remoteRepoSlug = remoteRes.repoSlug
    if (remoteRes.expectedOid) act.remoteExpectedOid = remoteRes.expectedOid
    if (remoteRes.remoteSkipReason) act.remoteSkipReason = remoteRes.remoteSkipReason
  }
  return act
}

export function formatApplyActionSummary(a) {
  const statusLabel = a.staged
    ? 'staged_locked'
    : a.rollbackFailed
      ? a.locked
        ? 'rollback_failed_left_staged_locked'
        : 'rollback_failed_left_staged_unlocked'
      : a.removed
        ? 'removed'
        : 'skipped_kept_original'
  const parts = [`[apply] status=${statusLabel}`, `path=${JSON.stringify(a.path || '')}`]
  if (a.note) {
    parts.push(`note=${JSON.stringify(a.note)}`)
  }
  if (a.staged) {
    parts.push(`stagingPath=${JSON.stringify(a.stagingPath || '')}`)
    parts.push('permanentRemoval=manual (unlock and remove staged worktree after verifying no concurrent use)')
  } else if (a.rollbackFailed) {
    parts.push(`actualPath=${JSON.stringify(a.actualPath || '')}`)
    if (a.stagingPath) {
      parts.push(`stagingPath=${JSON.stringify(a.stagingPath)}`)
    }
    parts.push(`locked=${Boolean(a.locked)}`)
    parts.push('recovery=manual (worktree remains at staging path; verify state before unlocking or removing)')
  }
  if ((a.staged || a.removed) && !a.branchDeleted && a.branch) {
    parts.push(`preservedBranch=${JSON.stringify(a.branch)} (local branch deletion is manual)`)
  } else if (a.branchDeleted) {
    parts.push('branchDeleted=true')
  }
  if (a.remoteManualCandidate) {
    parts.push(
      `remoteManualDeleteVerified=true repo=${JSON.stringify(a.remoteRepoSlug || '')} branch=${JSON.stringify(a.branch || '')} expectedOid=${JSON.stringify(a.remoteExpectedOid || '')}`,
    )
  } else if (a.remoteDeleted) {
    parts.push('remoteDeleted=true')
  } else if (a.remoteSkipReason) {
    parts.push(`remoteSkip=${JSON.stringify(a.remoteSkipReason)}`)
  }
  return parts.join(' | ')
}

async function main() {
  const o = parseArgs(process.argv.slice(2))
  const probeEnv = buildProbeGitEnv(process.env)
  const list = sh('git', ['worktree', 'list', '--porcelain'], process.cwd(), { env: probeEnv })
  if (!list.ok) throw new Error(`git worktree list 失败：${list.err}`)
  const entries = parsePorcelain(list.out)
  const mainReg = entries[0].path
  const mainLocal = toLocal(mainReg)
  const identity = resolveOriginRepoIdentity(mainLocal)
  const originRepo = identity.originRepo
  const pushRepo = identity.ok ? identity.pushRepo : null
  const ghArgs = buildGhPrListArgs(originRepo)
  const prRes = ghArgs
    ? sh('gh', ghArgs, mainLocal, { env: probeEnv })
    : { ok: false, out: '', err: identity.reason || 'origin 未配置或不是 github.com 仓库' }
  const prs = prRes.ok ? JSON.parse(prRes.out) : null
  const prRepo = prs ? originRepo : null
  if (!prs) console.warn(`[warn] gh 不可用（${prRes.err.split('\n')[0]}），只按“HEAD 是否已在 origin/dev”判断合并`)

  const facts = entries.map((e, i) => {
    const local = toLocal(e.path)
    const exists = fs.existsSync(local)
    const pr = prs && e.branch ? prStateFor(prs, e.branch, e.head) : null
    const f = { ...e, isMain: i === 0, local, exists, pr, dirty: 0, unpushed: 0, idleHours: Infinity, inDev: false }
    if (!f.isMain && exists && pr !== 'open' && !PROTECT_RE.test(e.path + (e.branch || ''))) {
      // 便宜的检查先做（主仓对象库里算）；只有“已完成”的候选才去跑慢的 git status
      f.inDev = sh('git', ['merge-base', '--is-ancestor', e.head, 'origin/dev'], mainLocal, { env: probeEnv }).ok
      const up = sh('git', ['rev-list', '--count', e.head, '--not', '--remotes=origin'], mainLocal, { env: probeEnv })
      f.unpushed = up.ok ? Number(up.out) : 1
      f.idleHours = idleHours(local, { failClosed: true })
      f.probe = classify(f, o).removable // dirty=0 时可删 → 需要确认工作区是否真的干净
    }
    return f
  })
  await pool(
    facts.filter((f) => f.probe),
    o.jobs,
    async (f) => {
      const [stCmd, stArgs] = registrarGit(f.path, buildWorktreeStatusArgs(), { distro: o.distro })
      const st = await shAsync(stCmd, stArgs, mainLocal, { env: probeEnv })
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
      const localRes = deleteLocalWorktreeAndBranchIfUnchanged({
        wtPath: r.path,
        branch: r.branch,
        expectedOid: r.head,
        rootDir: mainLocal,
        regRootDir: mainReg,
        minIdleHours: o.minIdleHours,
        distro: o.distro,
      })
      let remoteRes = null
      if ((localRes.staged || localRes.removed) && o.deleteRemote && r.pr === 'merged') {
        const liveIdentity = resolveOriginRepoIdentity(mainLocal)
        remoteRes = deleteRemoteBranchIfSafe(r, prs, {
          originRepo: liveIdentity.originRepo ?? originRepo,
          pushRepo: liveIdentity.ok ? liveIdentity.pushRepo : null,
          pushUrl: liveIdentity.ok ? liveIdentity.pushUrl : null,
          prRepo,
          cwd: mainLocal,
        })
      }
      actions.push(buildApplyAction(r, localRes, remoteRes))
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
    'detached',
    'closed',
    'no-pr',
    'open',
    'locked',
    'staged',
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
    console.log(formatApplyActionSummary(a))
  }
  if (!o.apply && counts.remove)
    console.log(
      `加 --apply 隔离并锁定上面 ${counts.remove} 个 remove 项到可恢复的 staging 目录（不自动执行 git worktree remove、不加 --force、不 prune）。`,
    )
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch((err) => {
    console.error(`[wt-gc] ${err.message}`)
    process.exit(1)
  })
}
