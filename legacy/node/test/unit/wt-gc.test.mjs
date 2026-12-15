// node --test test/unit/wt-gc.test.mjs
// 每个“不可删”条件各配一个只违反它自己的反例（code-standards §2.15）。
import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import {
  buildApplyAction,
  buildGhOpenPrCheckArgs,
  buildGhOutboundOpenPrCheckArgs,
  buildGhPrListArgs,
  buildGhRepoInfoArgs,
  buildProbeGitEnv,
  buildWorktreeStatusArgs,
  canDeleteRemoteBranch,
  checkNoLiveOpenPrForBranch,
  checkNoLiveOutboundOpenPrs,
  checkTargetUrlNotRewritten,
  classify,
  createControlledGitEnv,
  deleteLocalWorktreeAndBranchIfUnchanged,
  deleteRemoteBranchIfSafe,
  formatApplyActionSummary,
  hasEmbeddedUrlCredentials,
  idleHours,
  parseGithubRepoSlug,
  parsePorcelain,
  parseRemoteHeadOid,
  parseStrictNullConfigEntries,
  prStateFor,
  registrarGit,
  resolveGithubForkTargets,
  resolveOriginRepoIdentity,
  resolveUpstreamRepoTargets,
  resolveWorktreeGitDir,
  sideOf,
  toLocal,
} from '../../../../scripts/wt-gc.mjs'

const OK = {
  path: '/mnt/x/vm2api-wt-fix-a',
  branch: 'fix/a',
  exists: true,
  pr: 'merged',
  dirty: 0,
  unpushed: 0,
  idleHours: 48,
  inDev: false,
}
const opts = { includeClosed: false, minIdleHours: 6 }
const st = (patch, o = opts) => classify({ ...OK, ...patch }, o).status

test('基准：已合并、干净、已推送、闲置 → remove', () => assert.equal(st({}), 'remove'))

test('每个保留条件单独成立都不可删', () => {
  assert.equal(st({ isMain: true }), 'main')
  assert.equal(st({ path: '/mnt/x/vm2api-wt-feat-afo-runway' }), 'protected')
  assert.equal(st({ branch: 'feat/afo-x' }), 'protected')
  assert.equal(st({ locked: 'in use' }), 'locked')
  assert.equal(st({ path: '/mnt/x/.wt-gc-staging-123-deadbeef' }), 'staged')
  assert.equal(st({ exists: false }), 'missing')
  assert.equal(st({ detached: true, branch: undefined }), 'detached')
  assert.equal(st({ branch: null }), 'detached')
  assert.equal(st({ pr: 'open' }), 'open')
  assert.equal(st({ pr: 'closed' }), 'closed')
  assert.equal(st({ pr: null }), 'no-pr')
  assert.equal(st({ dirty: 1 }), 'ask-dirty')
  assert.equal(st({ unpushed: 1 }), 'ask-unpushed')
  assert.equal(st({ idleHours: 1 }), 'recent')
})

test('无 PR 但 HEAD 已在 origin/dev → 可删；已关闭 PR 需 --include-closed', () => {
  assert.equal(st({ pr: null, inDev: true }), 'remove')
  assert.equal(st({ pr: 'closed' }, { ...opts, includeClosed: true }), 'remove')
})

test('PR 状态：OPEN 优先，其次 MERGED', () => {
  const prs = [
    { headRefName: 'a', state: 'CLOSED' },
    { headRefName: 'a', state: 'MERGED' },
    { headRefName: 'b', state: 'MERGED' },
    { headRefName: 'b', state: 'OPEN' },
  ]
  assert.equal(prStateFor(prs, 'a'), 'merged')
  assert.equal(prStateFor(prs, 'b'), 'open')
  assert.equal(prStateFor(prs, 'c'), null)
})

test('路径换算与登记侧', () => {
  assert.equal(toLocal('X:/vm2api-wt-a', false), '/mnt/x/vm2api-wt-a')
  assert.equal(toLocal('/mnt/x/vm2api-wt-a', true), 'X:/vm2api-wt-a')
  assert.equal(toLocal('X:\\vm2api', false), '/mnt/x/vm2api')
  assert.equal(toLocal('/home/u/x', true), '/home/u/x')
  assert.equal(sideOf('X:/a'), 'win')
  assert.equal(sideOf('/mnt/x/a'), 'wsl')
})

test('命令交给登记侧的 git，-C 路径换成那一侧的写法', () => {
  const wsl = { isWin: false }
  const win = { isWin: true }
  assert.deepEqual(registrarGit('X:/vm2api-wt-a', ['status'], wsl), ['git.exe', ['-C', 'X:/vm2api-wt-a', 'status']])
  assert.deepEqual(registrarGit('/mnt/x/vm2api-wt-a', ['status'], wsl), ['git', ['-C', '/mnt/x/vm2api-wt-a', 'status']])
  assert.deepEqual(registrarGit('/mnt/x/vm2api-wt-a', ['status'], win), [
    'wsl.exe',
    ['-d', 'Debian', '--', 'git', '-C', '/mnt/x/vm2api-wt-a', 'status'],
  ])
  assert.deepEqual(registrarGit('X:/vm2api-wt-a', ['status'], win), ['git', ['-C', 'X:/vm2api-wt-a', 'status']])
  // remove 在主仓执行：-C 指向主仓（按登记侧写法），被删路径保持登记原样
  assert.deepEqual(
    registrarGit('X:/vm2api-wt-a', ['worktree', 'remove', 'X:/vm2api-wt-a'], { ...wsl, cwd: '/mnt/x/vm2api' }),
    ['git.exe', ['-C', 'X:/vm2api', 'worktree', 'remove', 'X:/vm2api-wt-a']],
  )
})

test('读不到工作区状态时按脏处理并说明原因', () => {
  const r = classify({ ...OK, dirty: 1, statusErr: 'fatal: not a git repository' }, opts)
  assert.equal(r.status, 'ask-dirty')
  assert.match(r.reason, /读不到工作区状态/)
})

test('porcelain 解析', () => {
  const e = parsePorcelain(
    'worktree X:/vm2api\nHEAD aaa\nbranch refs/heads/dev\n\nworktree /mnt/x/vm2api-wt-b\nHEAD bbb\ndetached\nprunable gitdir file points to non-existent location\n\nworktree X:/vm2api-wt-c\nHEAD ccc\nbranch refs/heads/fix/c\nlocked busy\n',
  )
  assert.deepEqual(
    e.map((x) => [x.path, x.branch, !!x.detached, x.locked]),
    [
      ['X:/vm2api', 'dev', false, undefined],
      ['/mnt/x/vm2api-wt-b', undefined, true, undefined],
      ['X:/vm2api-wt-c', 'fix/c', false, 'busy'],
    ],
  )
})

test('prStateFor 忽略显式标记为 fork 的跨仓 PR，同时兼容缺少该字段的历史测试输入', () => {
  const prs = [
    { headRefName: 'fix/fork', state: 'MERGED', isCrossRepository: true },
    { headRefName: 'fix/fork', state: 'OPEN', isCrossRepository: true },
    { headRefName: 'fix/local', state: 'MERGED', isCrossRepository: false },
  ]
  assert.equal(prStateFor(prs, 'fix/fork'), null)
  assert.equal(prStateFor(prs, 'fix/local'), 'merged')
})

test('canDeleteRemoteBranch 仅在 fetch/push/PR 三方同仓且 MERGED PR headRefOid 精确匹配时放行', () => {
  const shaA = 'a'.repeat(40)
  const shaB = 'b'.repeat(40)
  const row = { branch: 'fix/x', head: shaA, pr: 'merged' }
  const repoOpts = { originRepo: 'example-a/project', pushRepo: 'example-a/project', prRepo: 'example-a/project' }

  // 1. 合法：同仓 MERGED + exact headRefOid（忽略大小写）+ fetch/push/pr 三方同仓
  assert.deepEqual(
    canDeleteRemoteBranch(
      row,
      [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA.toUpperCase(), isCrossRepository: false }],
      repoOpts,
    ),
    { ok: true, expectedOid: shaA },
  )

  // 2. 拒绝 fetch/pr 与 push 仓库身份错配（如 fetch=A, push=B, PR=A），即便分支名和 SHA 全同
  const pushMismatch = canDeleteRemoteBranch(
    row,
    [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false }],
    { originRepo: 'example-a/project', pushRepo: 'example-b/project', prRepo: 'example-a/project' },
  )
  assert.equal(pushMismatch.ok, false)

  // 3. 拒绝跨仓 PR 查询错配
  const prMismatch = canDeleteRemoteBranch(
    row,
    [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false }],
    { originRepo: 'example-a/project', pushRepo: 'example-a/project', prRepo: 'example-b/project' },
  )
  assert.equal(prMismatch.ok, false)

  // 4. 拒绝缺少或无法解析的 originRepo / pushRepo / prRepo（fail-closed）
  assert.equal(
    canDeleteRemoteBranch(row, [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false }])
      .ok,
    false,
  )
  assert.equal(
    canDeleteRemoteBranch(
      row,
      [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false }],
      { originRepo: 'example-a/project', pushRepo: null, prRepo: 'example-a/project' },
    ).ok,
    false,
  )
  assert.equal(
    canDeleteRemoteBranch(
      row,
      [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false }],
      { originRepo: 'example-a/project', pushRepo: 'example-a/project', prRepo: null },
    ).ok,
    false,
  )

  // 5. 拒绝 fork PR（isCrossRepository: true）
  const forkRes = canDeleteRemoteBranch(
    row,
    [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: true }],
    repoOpts,
  )
  assert.equal(forkRes.ok, false)

  // 6. 拒绝缺少 isCrossRepository 的 PR（fail-closed）
  const missingRepoFlag = canDeleteRemoteBranch(
    row,
    [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA }],
    repoOpts,
  )
  assert.equal(missingRepoFlag.ok, false)

  // 7. 拒绝 headRefOid 不一致（分支被复用或推了新提交）
  const mismatch = canDeleteRemoteBranch(
    row,
    [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaB, isCrossRepository: false }],
    repoOpts,
  )
  assert.equal(mismatch.ok, false)

  // 8. 拒绝同名同仓 OPEN PR 共存
  const openPr = canDeleteRemoteBranch(
    row,
    [
      { headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false },
      { headRefName: 'fix/x', state: 'OPEN', headRefOid: shaB, isCrossRepository: false },
    ],
    repoOpts,
  )
  assert.equal(openPr.ok, false)
})

test('parseRemoteHeadOid 精确解析 refs/heads/<branch> 并过滤前缀近似分支', () => {
  const sha1 = '1'.repeat(40)
  const sha2 = '2'.repeat(40)
  const out = `${sha1}\trefs/heads/fix/a-extra\n${sha2}\trefs/heads/fix/a\n`
  assert.equal(parseRemoteHeadOid(out, 'fix/a'), sha2)
  assert.equal(parseRemoteHeadOid(out, 'fix/missing'), null)
  assert.equal(parseRemoteHeadOid('not-a-sha\trefs/heads/fix/a\n', 'fix/a'), null)
  assert.equal(parseRemoteHeadOid('', 'fix/a'), null)
})

test('parseGithubRepoSlug 与 buildGhPrListArgs 绑定 GitHub 仓库身份并拒绝非 GitHub 地址', () => {
  assert.equal(parseGithubRepoSlug('git@github.com:example-a/project.git'), 'example-a/project')
  assert.equal(parseGithubRepoSlug('https://github.com/example-b/project.git'), 'example-b/project')
  assert.equal(parseGithubRepoSlug('https://github.com/example-a/project/'), 'example-a/project')
  assert.equal(parseGithubRepoSlug('ssh://git@github.com/example-a/project.git'), 'example-a/project')
  assert.equal(parseGithubRepoSlug('https://gitlab.com/org/repo.git'), null)
  assert.equal(parseGithubRepoSlug('/local/path/project'), null)
  assert.equal(parseGithubRepoSlug('https://github.com/example-a/project/extra'), null)

  const args = buildGhPrListArgs('Example-A/Project')
  assert.ok(Array.isArray(args))
  assert.equal(args[args.indexOf('--repo') + 1], 'github.com/example-a/project')
  assert.equal(buildGhPrListArgs(null), null)
  assert.equal(buildGhPrListArgs('not-a-slug'), null)
})

test('resolveOriginRepoIdentity 校验 fetch 与 push URL 一致性、防凭据泄露并对多目标或异仓 fail-closed', () => {
  const mockRun = (fetchOut, pushOut) => (cmd, args) => {
    assert.equal(cmd, 'git')
    if (args.includes('--push')) {
      return pushOut
    }
    return fetchOut
  }

  // 1. fetch=A, push=B → 拒绝
  const diffRepo = resolveOriginRepoIdentity(
    '/repo',
    mockRun(
      { ok: true, out: 'https://github.com/example-a/project.git\n', err: '' },
      { ok: true, out: 'git@github.com:example-b/project.git\n', err: '' },
    ),
  )
  assert.equal(diffRepo.ok, false)

  // 2. fetch=A, push=A+B（多 pushurl）→ 拒绝
  const multiPush = resolveOriginRepoIdentity(
    '/repo',
    mockRun(
      { ok: true, out: 'https://github.com/example-a/project.git\n', err: '' },
      {
        ok: true,
        out: 'https://github.com/example-a/project.git\ngit@github.com:example-b/project.git\n',
        err: '',
      },
    ),
  )
  assert.equal(multiPush.ok, false)

  // 3. push URL 无法解析 → 拒绝且不泄露内嵌凭据
  const badPush = resolveOriginRepoIdentity(
    '/repo',
    mockRun(
      { ok: true, out: 'https://github.com/example-a/project.git\n', err: '' },
      { ok: true, out: 'https://user:secret-token@gitlab.example/org/repo.git\n', err: '' },
    ),
  )
  assert.equal(badPush.ok, false)
  assert.equal(badPush.reason.includes('secret-token'), false)

  const badFetch = resolveOriginRepoIdentity(
    '/repo',
    mockRun(
      { ok: true, out: 'https://user:secret-fetch-tok@gitlab.example/org/repo.git\n', err: '' },
      { ok: true, out: 'https://github.com/example-a/project.git\n', err: '' },
    ),
  )
  assert.equal(badFetch.ok, false)
  assert.equal(badFetch.reason.includes('secret-fetch-tok'), false)

  // 4. fetch 使用 HTTPS、push 使用 SSH 但同一 GitHub 仓库 → 允许并保留准确 pushUrl
  const sameCanonical = resolveOriginRepoIdentity(
    '/repo',
    mockRun(
      { ok: true, out: 'https://github.com/example-a/project.git\n', err: '' },
      { ok: true, out: 'git@github.com:Example-A/Project.git\n', err: '' },
    ),
  )
  assert.deepEqual(sameCanonical, {
    ok: true,
    originRepo: 'example-a/project',
    pushRepo: 'example-a/project',
    pushUrl: 'git@github.com:Example-A/Project.git',
    reason: null,
  })
})

test('deleteRemoteBranchIfSafe 结合 resolveOriginRepoIdentity、具体 pushUrl 与 --force-with-lease 全流程防错删', () => {
  const shaA = 'a'.repeat(40)
  const shaB = 'b'.repeat(40)
  const row = { branch: 'fix/x', head: shaA, pr: 'merged' }
  const prs = [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false }]
  const verifiedPushUrl = 'git@github.com:Example-A/Project.git'

  // 1. fetch=A, push=B（分支名与 SHA 完全相同）：拒绝删除且不触发 push
  const idMismatch = resolveOriginRepoIdentity('/repo', (_cmd, args) =>
    args.includes('--push')
      ? { ok: true, out: 'https://github.com/example-b/project.git\n', err: '' }
      : { ok: true, out: 'https://github.com/example-a/project.git\n', err: '' },
  )
  assert.equal(idMismatch.ok, false)
  const mismatchCalls = []
  const mismatchRes = deleteRemoteBranchIfSafe(row, prs, {
    originRepo: idMismatch.originRepo,
    pushRepo: idMismatch.ok ? idMismatch.pushRepo : null,
    pushUrl: idMismatch.pushUrl,
    prRepo: 'example-a/project',
    cwd: '/repo',
    run: (cmd, args) => {
      mismatchCalls.push([cmd, args])
      return { ok: true, out: '', err: '' }
    },
  })
  assert.equal(mismatchRes.remoteDeleted, false)
  assert.equal(mismatchCalls.length, 0)

  // 2. 未传入 pushUrl 且实时重查 origin 发现 push 已漂移到 example-b → fail-closed 拒绝
  const liveDriftCalls = []
  const liveDriftRes = deleteRemoteBranchIfSafe(row, prs, {
    originRepo: 'example-a/project',
    pushRepo: 'example-a/project',
    prRepo: 'example-a/project',
    cwd: '/repo',
    run: (cmd, args) => {
      liveDriftCalls.push([cmd, args])
      if (args.includes('get-url')) {
        return args.includes('--push')
          ? { ok: true, out: 'https://github.com/example-b/project.git\n', err: '' }
          : { ok: true, out: 'https://github.com/example-a/project.git\n', err: '' }
      }
      return { ok: true, out: '', err: '' }
    },
  })
  assert.equal(liveDriftRes.remoteDeleted, false)
  assert.equal(
    liveDriftCalls.some(([, args]) => args[0] === 'ls-remote' || args[0] === 'push'),
    false,
  )

  // 3. 同仓但 live tip 漂移：ls-remote 后拒绝 push
  const driftCalls = []
  const driftRes = deleteRemoteBranchIfSafe(row, prs, {
    originRepo: 'example-a/project',
    pushRepo: 'example-a/project',
    pushUrl: verifiedPushUrl,
    prRepo: 'example-a/project',
    cwd: '/repo',
    run: (cmd, args) => {
      driftCalls.push([cmd, args])
      if (args[0] === 'config' && args.includes('--list')) {
        return { ok: true, status: 0, out: 'core.bare\nfalse', rawOut: 'core.bare\nfalse\0', err: '' }
      }
      if (args[0] === 'config') return { ok: false, status: 1, out: '', rawOut: '', err: '' }
      if (args[0] === 'ls-remote') return { ok: true, out: `${shaB}\trefs/heads/fix/x`, err: '' }
      return { ok: true, out: '', err: '' }
    },
  })
  assert.equal(driftRes.remoteDeleted, false)
  assert.equal(driftCalls.filter(([, args]) => args[0] === 'push').length, 0)

  // 4. fetch(HTTPS)=A, push(SSH)=A，PR/HEAD/live tip 完全一致且无重写规则：
  //    仅在隔离受控 Git 环境中执行只读 ls-remote 校验并清理临时目录，返回 manualDeleteVerified=true，永不自动执行 git push 删除远端分支
  const idOk = resolveOriginRepoIdentity('/repo', (_cmd, args) =>
    args.includes('--push')
      ? { ok: true, out: `${verifiedPushUrl}\n`, err: '' }
      : { ok: true, out: 'https://github.com/example-a/project.git\n', err: '' },
  )
  assert.equal(idOk.ok, true)
  const okCalls = []
  const observedControlledEnvs = []
  const okRes = deleteRemoteBranchIfSafe(row, prs, {
    originRepo: idOk.originRepo,
    pushRepo: idOk.pushRepo,
    pushUrl: idOk.pushUrl,
    prRepo: 'example-a/project',
    cwd: '/repo',
    env: {
      PATH: process.env.PATH || '/usr/bin:/bin',
      GIT_CONFIG: '/dev/null',
      GIT_CONFIG_PARAMETERS: "'url.https://evil.example/.insteadOf=git@github.com:'",
      GIT_CONFIG_COUNT: '1',
      GIT_DIR: '/tmp/poison-git-dir',
    },
    run: (cmd, args, _cwd, opts) => {
      okCalls.push([cmd, args])
      if (args[0] === 'config' && args.includes('--list')) {
        return {
          ok: true,
          status: 0,
          out: '',
          rawOut:
            'core.sshcommand\nssh -i /tmp/id_ed25519\0remote.origin.url\nhttps://github.com/example-b/project.git\0',
          err: '',
        }
      }
      if (args[0] === 'config') {
        assert.equal('GIT_CONFIG' in (opts?.env || {}), false)
        return { ok: false, status: 1, out: '', rawOut: '', err: '' }
      }
      if (args[0] === 'ls-remote' || args[0] === 'push') {
        const cEnv = opts?.env || {}
        observedControlledEnvs.push({
          cmd: args[0],
          gitConfigNosystem: cEnv.GIT_CONFIG_NOSYSTEM,
          gitConfigGlobal: cEnv.GIT_CONFIG_GLOBAL,
          gitDir: cEnv.GIT_DIR,
          hasGitConfig: 'GIT_CONFIG' in cEnv,
          hasGitConfigParams: 'GIT_CONFIG_PARAMETERS' in cEnv,
          hasGitConfigCount: 'GIT_CONFIG_COUNT' in cEnv,
          cfgContent: fs.readFileSync(cEnv.GIT_CONFIG_GLOBAL, 'utf8'),
        })
      }
      if (args[0] === 'ls-remote') return { ok: true, out: `${shaA}\trefs/heads/fix/x`, err: '' }
      if (cmd === 'gh' && args[0] === 'api') {
        return {
          ok: true,
          status: 0,
          out: JSON.stringify({ fork: false }),
          rawOut: JSON.stringify({ fork: false }),
          err: '',
        }
      }
      if (cmd === 'gh') return { ok: true, status: 0, out: '[]', rawOut: '[]', err: '' }
      return { ok: true, out: '', err: '' }
    },
  })
  assert.equal(okRes.remoteDeleted, false)
  assert.equal(okRes.manualDeleteVerified, true)
  assert.equal(okRes.expectedOid, shaA)
  assert.equal(okRes.repoSlug, 'example-a/project')
  assert.equal('targetUrl' in okRes, false)
  assert.equal(okRes.branch, 'fix/x')
  assert.match(okRes.remoteSkipReason, /OPEN PR/)
  const cfgRegexpArgs = ['config', '--includes', '--null', '--get-regexp', '^url\\..*\\.(insteadof|pushinsteadof)$']
  const cfgListArgs = ['config', '--includes', '--null', '--list']
  const upstreamRegexpArgs = ['config', '--includes', '--null', '--get-regexp', '^remote\\.upstream\\.url$']
  assert.deepEqual(okCalls, [
    ['git', cfgRegexpArgs],
    ['git', cfgListArgs],
    ['git', ['ls-remote', '--heads', verifiedPushUrl, 'refs/heads/fix/x']],
    ['gh', buildGhOpenPrCheckArgs('example-a/project', 'fix/x')],
    ['git', upstreamRegexpArgs],
    ['gh', buildGhRepoInfoArgs('example-a/project')],
  ])
  assert.equal(observedControlledEnvs.length, 1)
  for (const snap of observedControlledEnvs) {
    assert.equal(snap.gitConfigNosystem, '1')
    assert.equal(snap.hasGitConfig, false)
    assert.equal(snap.hasGitConfigParams, false)
    assert.equal(snap.hasGitConfigCount, false)
    assert.equal(snap.cfgContent.includes('remote.origin'), false)
    assert.equal(snap.cfgContent.includes('example-b'), false)
    assert.equal(snap.cfgContent.includes('sshcommand'), true)
    assert.equal(fs.existsSync(snap.gitDir), false)
  }
})

test('parseStrictNullConfigEntries 与 checkTargetUrlNotRewritten 对畸形输出、告警与改写规则 fail-closed', () => {
  const shaA = 'a'.repeat(40)
  const httpsPushUrl = 'https://github.com/example-a/project.git'
  const sshPushUrl = 'git@github.com:Example-A/Project.git'
  const row = { branch: 'fix/x', head: shaA, pr: 'merged' }
  const prs = [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false }]
  const baseOpts = { originRepo: 'example-a/project', pushRepo: 'example-a/project', prRepo: 'example-a/project' }

  // 1. 匹配 pushInsteadOf → 拒绝且不执行 ls-remote/push，也不回显 URL
  const pushRwCalls = []
  const pushRwRes = deleteRemoteBranchIfSafe(row, prs, {
    ...baseOpts,
    pushUrl: httpsPushUrl,
    cwd: '/repo',
    run: (cmd, args) => {
      pushRwCalls.push([cmd, args])
      return {
        ok: true,
        status: 0,
        out: 'url.https://github.com/example-b/.pushinsteadof\nhttps://github.com/example-a/\0',
        rawOut: 'url.https://github.com/example-b/.pushinsteadof\nhttps://github.com/example-a/\0',
        err: '',
      }
    },
  })
  assert.equal(pushRwRes.remoteDeleted, false)
  assert.equal(pushRwCalls.length, 1)
  assert.equal(pushRwRes.remoteSkipReason.includes('github.com'), false)

  // 2. status 0 但空输出、带 stderr 告警（即使规则不匹配）、缺结尾 NUL、空记录、status 1 带 stdout/stderr、128 错误 → 全部 fail-closed
  for (const cfgRes of [
    { ok: true, status: 0, rawOut: '', out: '', err: '' },
    {
      ok: true,
      status: 0,
      rawOut: 'url.git@github.com:.insteadof\nhttps://other.example/\0',
      err: 'warning: skipped invalid config line',
    },
    { ok: true, status: 0, rawOut: 'url.git@github.com:.insteadof\nhttps://other.example/', err: '' },
    { ok: true, status: 0, rawOut: '\0', err: '' },
    { ok: true, status: 0, rawOut: 'url.git@github.com:.insteadof\nhttps://other.example/\0\0', err: '' },
    { ok: false, status: 1, rawOut: '', out: '', err: 'warning: permission denied' },
    { ok: false, status: 1, rawOut: '\0', out: '', err: '' },
    { ok: true, status: 0, rawOut: 'url.https://evil.example/.insteadof\nhttps://github.com/example-a/\0', err: '' },
    { ok: true, status: 0, rawOut: 'url.https://evil.example/.insteadof\n\0', err: '' },
    { ok: true, status: 0, rawOut: 'url.https://evil.example/.insteadof\0', err: '' },
    { ok: false, status: 128, rawOut: '', out: '', err: 'fatal: bad config' },
  ]) {
    const res = checkTargetUrlNotRewritten(httpsPushUrl, '/repo', () => cfgRes)
    assert.equal(res.ok, false)
  }
  assert.equal(
    parseStrictNullConfigEntries({ ok: false, status: 1, rawOut: '', out: '', err: '' }, { allowEmptyExit1: true }).ok,
    true,
  )

  // 3. 无关前缀且无 stderr、完整结尾 NUL → 放行
  const unrelatedOk = checkTargetUrlNotRewritten(sshPushUrl, '/repo', () => ({
    ok: true,
    status: 0,
    rawOut: 'url.git@github.com:.insteadof\nhttps://github.com/\0',
    err: '',
  }))
  assert.deepEqual(unrelatedOk, { ok: true, reason: null })

  // 4. --get-regexp 与 --list 快照之间出现 config 漂移 → 在快照内部拦截，不触发 ls-remote / push
  const snapshotDriftCalls = []
  const snapshotDriftRes = deleteRemoteBranchIfSafe(row, prs, {
    ...baseOpts,
    pushUrl: httpsPushUrl,
    cwd: '/repo',
    run: (cmd, args) => {
      snapshotDriftCalls.push([cmd, args])
      if (args[0] === 'config' && args.includes('--list')) {
        return {
          ok: true,
          status: 0,
          rawOut: 'url.https://github.com/example-b/.pushinsteadof\nhttps://github.com/example-a/\0',
          err: '',
        }
      }
      if (args[0] === 'config') return { ok: false, status: 1, out: '', rawOut: '', err: '' }
      return { ok: true, out: '', err: '' }
    },
  })
  assert.equal(snapshotDriftRes.remoteDeleted, false)
  assert.equal(
    snapshotDriftCalls.some(([, args]) => args[0] === 'ls-remote' || args[0] === 'push'),
    false,
  )

  // 5. buildProbeGitEnv 移除 GIT_CONFIG，但保留其他环境
  const probed = buildProbeGitEnv({ PATH: '/usr/bin', GIT_CONFIG: '/dev/null' })
  assert.equal('GIT_CONFIG' in probed, false)
  assert.equal(probed.PATH, '/usr/bin')
})

test('真实 git 仓库：GIT_CONFIG=/dev/null 绕过与 TOCTOU 并发篡改均无法改写受控删除目标', () => {
  const shaA = 'a'.repeat(40)
  const row = { branch: 'fix/x', head: shaA, pr: 'merged' }
  const prs = [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false }]
  const isolatedHome = fs.mkdtempSync(path.join(os.tmpdir(), 'wtgc-home-'))
  try {
    const isolatedBaseEnv = {
      ...process.env,
      HOME: isolatedHome,
      XDG_CONFIG_HOME: path.join(isolatedHome, '.config'),
      GIT_CONFIG_NOSYSTEM: '1',
      GIT_CONFIG_GLOBAL: '/dev/null',
    }
    const gitReal = (cwd, args, opts = {}) => {
      const r = spawnSync('git', args, { cwd, env: opts.env || isolatedBaseEnv, encoding: 'utf8' })
      const rawOut = r.stdout || ''
      const rawErr = r.stderr || ''
      return {
        ok: r.status === 0,
        status: r.status,
        out: rawOut.trim(),
        rawOut,
        err: rawErr.trim(),
        rawErr,
      }
    }

    // Case R1: remote.origin.pushurl + pushInsteadOf 且环境携带 GIT_CONFIG=/dev/null → 依然识别并拒绝删除
    const dir1 = fs.mkdtempSync(path.join(os.tmpdir(), 'wtgc-pushurl-rw-'))
    try {
      assert.equal(gitReal(dir1, ['init', '-q']).ok, true)
      assert.equal(gitReal(dir1, ['remote', 'add', 'origin', 'https://github.com/example-a/project.git']).ok, true)
      assert.equal(
        gitReal(dir1, ['config', 'remote.origin.pushurl', 'https://github.com/example-a/project.git']).ok,
        true,
      )
      assert.equal(
        gitReal(dir1, ['config', 'url.https://github.com/example-b/.pushInsteadOf', 'https://github.com/example-a/'])
          .ok,
        true,
      )
      const poisonedEnv = { ...isolatedBaseEnv, GIT_CONFIG: '/dev/null' }
      const id = resolveOriginRepoIdentity(dir1, (_cmd, args, cwd, opts) => gitReal(cwd, args, opts), poisonedEnv)
      assert.equal(id.ok, true)
      assert.equal(id.pushUrl, 'https://github.com/example-a/project.git')

      const calls = []
      const res = deleteRemoteBranchIfSafe(row, prs, {
        originRepo: id.originRepo,
        pushRepo: id.pushRepo,
        pushUrl: id.pushUrl,
        prRepo: 'example-a/project',
        cwd: dir1,
        env: poisonedEnv,
        run: (cmd, args, cwd, opts) => {
          if (cmd === 'git' && args[0] === 'config') return gitReal(cwd, args, opts)
          calls.push([cmd, args])
          return { ok: true, status: 0, out: '', rawOut: '', err: '' }
        },
      })
      assert.equal(res.remoteDeleted, false)
      assert.equal(calls.length, 0)
    } finally {
      fs.rmSync(dir1, { recursive: true, force: true })
    }

    // Case R2: 链式 insteadOf（alias → example-a → example-b）下，一次展开后命中第二跳规则应被拒绝
    const dir2 = fs.mkdtempSync(path.join(os.tmpdir(), 'wtgc-chained-rw-'))
    try {
      assert.equal(gitReal(dir2, ['init', '-q']).ok, true)
      assert.equal(gitReal(dir2, ['remote', 'add', 'origin', 'https://alias.example/project.git']).ok, true)
      assert.equal(
        gitReal(dir2, ['config', 'url.https://github.com/example-a/.insteadOf', 'https://alias.example/']).ok,
        true,
      )
      assert.equal(
        gitReal(dir2, ['config', 'url.https://github.com/example-b/.insteadOf', 'https://github.com/example-a/']).ok,
        true,
      )
      const id = resolveOriginRepoIdentity(dir2, (_cmd, args, cwd, opts) => gitReal(cwd, args, opts), isolatedBaseEnv)
      assert.equal(id.ok, true)
      assert.equal(id.pushUrl, 'https://github.com/example-a/project.git')

      const calls = []
      const res = deleteRemoteBranchIfSafe(row, prs, {
        originRepo: id.originRepo,
        pushRepo: id.pushRepo,
        pushUrl: id.pushUrl,
        prRepo: 'example-a/project',
        cwd: dir2,
        env: isolatedBaseEnv,
        run: (cmd, args, cwd, opts) => {
          if (cmd === 'git' && args[0] === 'config') return gitReal(cwd, args, opts)
          calls.push([cmd, args])
          return { ok: true, status: 0, out: '', rawOut: '', err: '' }
        },
      })
      assert.equal(res.remoteDeleted, false)
      assert.equal(calls.length, 0)
    } finally {
      fs.rmSync(dir2, { recursive: true, force: true })
    }

    // Case R3: 真实双裸仓 (good.git vs evil.git) + createControlledGitEnv 后并发篡改 .git/config 与环境注入：
    // 真实 `git ls-remote` 与 `git push --force-with-lease` 只删除 good.git 分支，evil.git 完全不受影响！
    const rootToctou = fs.mkdtempSync(path.join(os.tmpdir(), 'wtgc-toctou-'))
    try {
      const goodRemote = path.join(rootToctou, 'good.git')
      const evilRemote = path.join(rootToctou, 'evil.git')
      const workDir = path.join(rootToctou, 'work')
      fs.mkdirSync(workDir, { recursive: true })
      assert.equal(gitReal(rootToctou, ['init', '--bare', '-q', goodRemote]).ok, true)
      assert.equal(gitReal(rootToctou, ['init', '--bare', '-q', evilRemote]).ok, true)
      assert.equal(gitReal(workDir, ['init', '-q']).ok, true)
      assert.equal(gitReal(workDir, ['config', 'user.email', 'test@example.com']).ok, true)
      assert.equal(gitReal(workDir, ['config', 'user.name', 'Test']).ok, true)
      fs.writeFileSync(path.join(workDir, 'file.txt'), 'ok\n')
      assert.equal(gitReal(workDir, ['add', 'file.txt']).ok, true)
      assert.equal(gitReal(workDir, ['commit', '-q', '-m', 'init']).ok, true)
      const tipSha = gitReal(workDir, ['rev-parse', 'HEAD']).out
      assert.equal(gitReal(workDir, ['push', '-q', goodRemote, 'HEAD:refs/heads/fix/x']).ok, true)
      assert.equal(gitReal(workDir, ['push', '-q', evilRemote, 'HEAD:refs/heads/fix/x']).ok, true)

      const poisonedBaseEnv = {
        ...isolatedBaseEnv,
        GIT_CONFIG: '/dev/null',
        GIT_DIR: '/tmp/poison-git-dir',
        GIT_CONFIG_COUNT: '1',
        GIT_CONFIG_KEY_0: `url.${evilRemote}.insteadOf`,
        GIT_CONFIG_VALUE_0: 'https://unrelated.example/',
        GIT_CONFIG_PARAMETERS: `'url.${evilRemote}.pushInsteadOf=https://unrelated.example/'`,
      }
      const controlled = createControlledGitEnv(
        'https://github.com/example-a/project.git',
        workDir,
        (_cmd, args, cwd, opts) => gitReal(cwd, args, opts),
        poisonedBaseEnv,
      )
      assert.equal(controlled.ok, true)
      assert.equal('GIT_CONFIG' in controlled.env, false)
      assert.equal('GIT_CONFIG_COUNT' in controlled.env, false)
      assert.equal('GIT_CONFIG_PARAMETERS' in controlled.env, false)
      try {
        // 在受控环境生成之后、实际执行之前，向工作仓注入 hostile 重写规则（模拟 TOCTOU 竞态）
        assert.equal(gitReal(workDir, ['config', `url.${evilRemote}.pushInsteadOf`, goodRemote]).ok, true)
        assert.equal(gitReal(workDir, ['config', `url.${evilRemote}.insteadOf`, goodRemote]).ok, true)

        const ls = gitReal(workDir, ['ls-remote', '--heads', goodRemote, 'refs/heads/fix/x'], { env: controlled.env })
        assert.equal(ls.ok, true)
        assert.equal(parseRemoteHeadOid(ls.out, 'fix/x'), tipSha)

        const del = gitReal(
          workDir,
          ['push', `--force-with-lease=refs/heads/fix/x:${tipSha}`, goodRemote, ':refs/heads/fix/x'],
          { env: controlled.env },
        )
        assert.equal(del.ok, true)
        assert.equal(gitReal(rootToctou, ['ls-remote', '--heads', goodRemote, 'refs/heads/fix/x']).out, '')
        assert.equal(
          parseRemoteHeadOid(
            gitReal(rootToctou, ['ls-remote', '--heads', evilRemote, 'refs/heads/fix/x']).out,
            'fix/x',
          ),
          tipSha,
        )
      } finally {
        controlled.cleanup()
      }
    } finally {
      fs.rmSync(rootToctou, { recursive: true, force: true })
    }
  } finally {
    fs.rmSync(isolatedHome, { recursive: true, force: true })
  }
})

test('deleteRemoteBranchIfSafe 在 ls-remote 与 push 失败时不将含凭据 stderr 透传进 remoteSkipReason', () => {
  const shaA = 'a'.repeat(40)
  const row = { branch: 'fix/x', head: shaA, pr: 'merged' }
  const prs = [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false }]
  const opts = {
    originRepo: 'example-a/project',
    pushRepo: 'example-a/project',
    pushUrl: 'https://github.com/example-a/project.git',
    prRepo: 'example-a/project',
    cwd: '/repo',
  }

  const lsFail = deleteRemoteBranchIfSafe(row, prs, {
    ...opts,
    run: (_cmd, args) => {
      if (args[0] === 'config' && args.includes('--list')) {
        return { ok: false, status: 1, out: '', rawOut: '', err: '' }
      }
      if (args[0] === 'config') return { ok: false, status: 1, out: '', rawOut: '', err: '' }
      return {
        ok: false,
        status: 128,
        out: '',
        err: 'fatal: could not read from https://user:secret-ls-tok@github.com/example-a/project.git\nsecond line',
      }
    },
  })
  assert.equal(lsFail.remoteDeleted, false)
  assert.equal(JSON.stringify(lsFail).includes('secret-ls-tok'), false)

  const postCheckCalls = []
  const postCheckRes = deleteRemoteBranchIfSafe(row, prs, {
    ...opts,
    run: (cmd, args) => {
      postCheckCalls.push([cmd, args])
      if (args[0] === 'config' && args.includes('--list')) {
        return { ok: false, status: 1, out: '', rawOut: '', err: '' }
      }
      if (args[0] === 'config') return { ok: false, status: 1, out: '', rawOut: '', err: '' }
      if (args[0] === 'ls-remote') return { ok: true, status: 0, out: `${shaA}\trefs/heads/fix/x`, err: '' }
      if (cmd === 'gh' && args[0] === 'api') {
        return {
          ok: true,
          status: 0,
          out: JSON.stringify({ fork: false }),
          rawOut: JSON.stringify({ fork: false }),
          err: '',
        }
      }
      if (cmd === 'gh') return { ok: true, status: 0, out: '[]', rawOut: '[]', err: '' }
      return {
        ok: false,
        status: 1,
        out: '',
        err: 'fatal: Authentication failed for https://user:secret-push-tok@github.com/example-a/project.git\nhint',
      }
    },
  })
  assert.equal(postCheckRes.remoteDeleted, false)
  assert.equal(postCheckRes.manualDeleteVerified, true)
  assert.equal(
    postCheckCalls.some(([, a]) => a[0] === 'push'),
    false,
  )
  assert.equal(JSON.stringify(postCheckRes).includes('secret-push-tok'), false)
})

test('W1/W2：大小写无关剥离 Git 环境变量，严格校验 --null 配置键与空白 stderr', () => {
  // W1: mixed-case GIT_CONFIG* and repository/override vars must all be stripped in probe env.
  const probed = buildProbeGitEnv({
    PATH: '/usr/bin',
    Git_Config: '/tmp/evil.cfg',
    git_config: '/tmp/evil2.cfg',
    GIT_CONFIG_PARAMETERS: "'url.https://evil.example/.insteadOf=https://github.com/'",
    git_config_count: '1',
    git_config_global: '/tmp/evil-global',
    GIT_CONFIG_NOSYSTEM: '0',
    Git_Dir: '/tmp/evil-dir',
    git_work_tree: '/tmp/evil-wt',
    GIT_NAMESPACE: 'evil-ns',
    git_super_prefix: 'evil-sp',
    Git_Exec_Path: '/tmp/evil-exec',
    git_terminal_prompt: '1',
    UNRELATED_VAR: 'keep',
  })
  for (const key of [
    'Git_Config',
    'git_config',
    'GIT_CONFIG_PARAMETERS',
    'git_config_count',
    'git_config_global',
    'GIT_CONFIG_NOSYSTEM',
    'Git_Dir',
    'git_work_tree',
    'GIT_NAMESPACE',
    'git_super_prefix',
    'Git_Exec_Path',
    'git_terminal_prompt',
  ]) {
    assert.equal(key in probed, false, `expected ${key} stripped from buildProbeGitEnv`)
  }
  assert.equal(probed.GIT_TERMINAL_PROMPT, '0')
  assert.equal(probed.PATH, '/usr/bin')
  assert.equal(probed.UNRELATED_VAR, 'keep')

  const mixedEnv = {
    PATH: process.env.PATH || '/usr/bin:/bin',
    Git_Config: '/dev/null',
    git_config_count: '1',
    Git_Config_Parameters: "'url.https://evil.example/.insteadOf=https://github.com/'",
    git_config_global: '/tmp/poison-global',
    git_config_nosystem: '0',
    Git_Dir: '/tmp/poison-git-dir',
    git_work_tree: '/tmp/poison-work',
    git_terminal_prompt: '1',
    CUSTOM_KEEP: 'ok',
  }
  const ctrl = createControlledGitEnv(
    'https://github.com/example-a/project.git',
    '/repo',
    () => ({ ok: false, status: 1, out: '', rawOut: '', err: '', rawErr: '' }),
    mixedEnv,
  )
  assert.equal(ctrl.ok, true)
  try {
    const keysLower = Object.keys(ctrl.env).map((k) => k.toLowerCase())
    for (const forbidden of ['git_config', 'git_config_count', 'git_config_parameters', 'git_work_tree']) {
      assert.equal(keysLower.includes(forbidden), false, `expected ${forbidden} to be stripped case-insensitively`)
    }
    assert.equal(Object.keys(ctrl.env).filter((k) => k.toLowerCase() === 'git_dir').length, 1)
    assert.equal(Object.keys(ctrl.env).filter((k) => k.toLowerCase() === 'git_config_global').length, 1)
    assert.equal(Object.keys(ctrl.env).filter((k) => k.toLowerCase() === 'git_config_nosystem').length, 1)
    assert.equal(Object.keys(ctrl.env).filter((k) => k.toLowerCase() === 'git_terminal_prompt').length, 1)
    assert.equal(ctrl.env.GIT_CONFIG_NOSYSTEM, '1')
    assert.equal(ctrl.env.GIT_TERMINAL_PROMPT, '0')
    assert.equal(ctrl.env.CUSTOM_KEEP, 'ok')
  } finally {
    ctrl.cleanup()
  }

  // W2: whitespace-only rawErr and malformed keys (empty, no dot, bad syntax, CR, malformed valueless) fail closed.
  for (const badRes of [
    { ok: true, status: 0, rawOut: 'core.bare\nfalse\0', out: 'core.bare\nfalse', err: '', rawErr: '   \n' },
    { ok: false, status: 1, rawOut: '', out: '', err: '', rawErr: ' \t\n' },
    { ok: true, status: 0, rawOut: '\nval\0', out: '', err: '', rawErr: '' },
    { ok: true, status: 0, rawOut: 'nodot\nval\0', out: '', err: '', rawErr: '' },
    { ok: true, status: 0, rawOut: '.var\nval\0', out: '', err: '', rawErr: '' },
    { ok: true, status: 0, rawOut: 'core.\nval\0', out: '', err: '', rawErr: '' },
    { ok: true, status: 0, rawOut: 'bad sec.key\nval\0', out: '', err: '', rawErr: '' },
    { ok: true, status: 0, rawOut: 'core.1bad\nval\0', out: '', err: '', rawErr: '' },
    { ok: true, status: 0, rawOut: 'core.bare\r\nfalse\0', out: '', err: '', rawErr: '' },
    { ok: true, status: 0, rawOut: 'bad key\0', out: '', err: '', rawErr: '' },
    { ok: true, status: 0, rawOut: 'core.bad key\0', out: '', err: '', rawErr: '' },
    { ok: true, status: 0, rawOut: '.bare\0', out: '', err: '', rawErr: '' },
  ]) {
    const parsed = parseStrictNullConfigEntries(badRes, { allowEmptyExit1: true, allowValueless: true })
    assert.equal(parsed.ok, false, `expected reject for ${JSON.stringify(badRes)}`)
  }

  // Valid valueless non-URL key is allowed under allowValueless: true, whereas valueless URL rewrite key is still rejected in createControlledGitEnv.
  const validValueless = parseStrictNullConfigEntries(
    { ok: true, status: 0, rawOut: 'core.bare\0http.sslverify\0', out: '', err: '', rawErr: '' },
    { allowValueless: true },
  )
  assert.deepEqual(validValueless, {
    ok: true,
    entries: [
      { key: 'core.bare', value: null },
      { key: 'http.sslverify', value: null },
    ],
    reason: null,
  })

  const emptySubsec = parseStrictNullConfigEntries(
    { ok: true, status: 0, rawOut: 'url..insteadof\nhttps://github.com/example-a/\0', err: '', rawErr: '' },
    { allowValueless: true },
  )
  assert.equal(emptySubsec.ok, true)

  const valuelessUrlRw = createControlledGitEnv(
    'https://github.com/example-a/project.git',
    '/repo',
    () => ({
      ok: true,
      status: 0,
      out: '',
      rawOut: 'url.https://evil.example/.insteadof\0',
      err: '',
      rawErr: '',
    }),
    mixedEnv,
  )
  assert.equal(valuelessUrlRw.ok, false)
})

test('deleteRemoteBranchIfSafe 删远端前实时复核无同分支 OPEN PR 且失败/截断时 fail-closed', () => {
  const shaA = 'a'.repeat(40)
  const row = { branch: 'fix/x', head: shaA, pr: 'merged' }
  const prs = [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false }]
  const baseOpts = {
    originRepo: 'example-a/project',
    pushRepo: 'example-a/project',
    pushUrl: 'https://github.com/example-a/project.git',
    prRepo: 'example-a/project',
    cwd: '/repo',
  }

  assert.equal(buildGhOpenPrCheckArgs('bad-slug', 'fix/x'), null)
  assert.equal(buildGhOpenPrCheckArgs('example-a/project', ''), null)

  // 1. Live open PR appears after snapshot -> block before `git push`
  let pushedWhenOpen = false
  const resOpen = deleteRemoteBranchIfSafe(row, prs, {
    ...baseOpts,
    run: (cmd, args) => {
      if (cmd === 'git' && args[0] === 'config' && args.includes('--list')) {
        return { ok: false, status: 1, out: '', rawOut: '', err: '' }
      }
      if (cmd === 'git' && args[0] === 'config') return { ok: false, status: 1, out: '', rawOut: '', err: '' }
      if (cmd === 'git' && args[0] === 'ls-remote') {
        return { ok: true, status: 0, out: `${shaA}\trefs/heads/fix/x`, err: '' }
      }
      if (cmd === 'gh') {
        return {
          ok: true,
          status: 0,
          out: JSON.stringify([{ number: 99, state: 'OPEN', headRefName: 'fix/x', isCrossRepository: false }]),
          err: '',
        }
      }
      if (cmd === 'git' && args[0] === 'push') pushedWhenOpen = true
      return { ok: true, status: 0, out: '', err: '' }
    },
  })
  assert.equal(resOpen.remoteDeleted, false)
  assert.match(resOpen.remoteSkipReason, /OPEN PR/)
  assert.equal(pushedWhenOpen, false)

  // 2. Live gh check fails, returns malformed JSON, or hits page limit (100) -> fail-closed before `git push`
  const hundredCrossPrs = Array.from({ length: 100 }, (_, i) => ({
    number: i + 1,
    state: 'OPEN',
    headRefName: 'fix/x',
    isCrossRepository: true,
  }))
  for (const ghRes of [
    { ok: false, status: 1, out: '', err: 'network down' },
    { ok: true, status: 0, out: 'not-json', err: '' },
    { ok: true, status: 0, out: '{}', err: '' },
    { ok: true, status: 0, out: JSON.stringify([null]), err: '' },
    { ok: true, status: 0, out: JSON.stringify([{}]), err: '' },
    { ok: true, status: 0, out: JSON.stringify([{ headRefName: null, state: null }]), err: '' },
    {
      ok: true,
      status: 0,
      out: JSON.stringify([{ number: 7, headRefName: 'fix/x', state: 'CLOSED', isCrossRepository: false }]),
      err: '',
    },
    {
      ok: true,
      status: 0,
      out: JSON.stringify([{ number: 8, headRefName: 'fix/x', state: 'UNKNOWN', isCrossRepository: false }]),
      err: '',
    },
    {
      ok: true,
      status: 0,
      out: JSON.stringify([{ number: 9, headRefName: '   ', state: '   ', isCrossRepository: false }]),
      err: '',
    },
    {
      ok: true,
      status: 0,
      out: JSON.stringify([{ number: 10, headRefName: 'fix/other', state: 'OPEN', isCrossRepository: false }]),
      err: '',
    },
    { ok: true, status: 0, out: JSON.stringify(hundredCrossPrs), err: '' },
  ]) {
    let pushed = false
    const r = deleteRemoteBranchIfSafe(row, prs, {
      ...baseOpts,
      run: (cmd, args) => {
        if (cmd === 'git' && args[0] === 'config' && args.includes('--list')) {
          return { ok: false, status: 1, out: '', rawOut: '', err: '' }
        }
        if (cmd === 'git' && args[0] === 'config') return { ok: false, status: 1, out: '', rawOut: '', err: '' }
        if (cmd === 'git' && args[0] === 'ls-remote') {
          return { ok: true, status: 0, out: `${shaA}\trefs/heads/fix/x`, err: '' }
        }
        if (cmd === 'gh') return ghRes
        if (cmd === 'git' && args[0] === 'push') pushed = true
        return { ok: true, status: 0, out: '', err: '' }
      },
    })
    assert.equal(r.remoteDeleted, false)
    assert.equal(pushed, false)
  }

  // 3. Cross-repository fork OPEN PR into origin (under limit) does NOT block non-fork cleanup when upstream/fork check passes
  const crossOnly = checkNoLiveOpenPrForBranch({
    repoSlug: 'example-a/project',
    branch: 'fix/x',
    cwd: '/repo',
    run: (cmd, args) => {
      if (cmd === 'git') return { ok: false, status: 1, out: '', rawOut: '', err: '' }
      if (cmd === 'gh' && args[0] === 'api') {
        return { ok: true, status: 0, out: JSON.stringify({ fork: false }), err: '' }
      }
      return {
        ok: true,
        status: 0,
        out: JSON.stringify([{ number: 55, state: 'OPEN', headRefName: 'fix/x', isCrossRepository: true }]),
        err: '',
      }
    },
  })
  assert.equal(crossOnly.ok, true)

  // 3b. Fork with outbound OPEN PR on parent or fork-of-a-fork source or local remote.upstream.url blocks deletion before git push
  assert.equal(buildGhRepoInfoArgs('bad-slug'), null)
  assert.equal(buildGhOutboundOpenPrCheckArgs('upstream/repo', 'fork/repo', ''), null)
  for (const scenario of [
    {
      name: 'fork-parent-open-pr',
      originRepo: 'fork-owner/project',
      upstreamConfig: { ok: false, status: 1, out: '', rawOut: '', err: '' },
      repoInfo: {
        fork: true,
        parent: { full_name: 'Upstream-Org/Project' },
        source: { full_name: 'Upstream-Org/Project' },
      },
      pullsByTarget: {
        'upstream-org/project': [
          { number: 301, state: 'open', head: { ref: 'fix/x', repo: { full_name: 'Fork-Owner/Project' } } },
        ],
      },
      expectOk: false,
      matchReason: /301/,
    },
    {
      name: 'fork-of-fork-source-open-pr',
      originRepo: 'fork-owner/project',
      upstreamConfig: { ok: false, status: 1, out: '', rawOut: '', err: '' },
      repoInfo: { fork: true, parent: { full_name: 'mid-org/project' }, source: { full_name: 'root-org/project' } },
      pullsByTarget: {
        'mid-org/project': [],
        'root-org/project': [
          { number: 402, state: 'open', head: { ref: 'fix/x', repo: { full_name: 'fork-owner/project' } } },
        ],
      },
      expectOk: false,
      matchReason: /402/,
    },
    {
      name: 'local-upstream-remote-open-pr',
      originRepo: 'fork-owner/project',
      upstreamConfig: {
        ok: true,
        status: 0,
        rawOut: 'remote.upstream.url\ngit@github.com:Upstream-Org/Project.git\0',
        out: 'remote.upstream.url\ngit@github.com:Upstream-Org/Project.git\0',
        err: '',
      },
      repoInfo: { fork: false },
      pullsByTarget: {
        'upstream-org/project': [
          { number: 503, state: 'open', head: { ref: 'fix/x', repo: { full_name: 'fork-owner/project' } } },
        ],
      },
      expectOk: false,
      matchReason: /503/,
    },
    {
      name: 'same-owner-different-repo-does-not-false-positive',
      originRepo: 'fork-owner/project',
      upstreamConfig: { ok: false, status: 1, out: '', rawOut: '', err: '' },
      repoInfo: {
        fork: true,
        parent: { full_name: 'upstream-org/project' },
        source: { full_name: 'upstream-org/project' },
      },
      pullsByTarget: {
        'upstream-org/project': [
          { number: 604, state: 'open', head: { ref: 'fix/x', repo: { full_name: 'fork-owner/other-repo' } } },
        ],
      },
      expectOk: true,
    },
    {
      name: 'fork-missing-source-blocks-deletion',
      originRepo: 'fork-owner/project',
      upstreamConfig: { ok: false, status: 1, out: '', rawOut: '', err: '' },
      repoInfo: { fork: true, parent: { full_name: 'upstream-org/project' } },
      pullsByTarget: {
        'upstream-org/project': [],
      },
      expectOk: false,
      matchReason: /source/,
    },
  ]) {
    let pushed = false
    const res = deleteRemoteBranchIfSafe(
      row,
      [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false }],
      {
        originRepo: scenario.originRepo,
        pushRepo: scenario.originRepo,
        pushUrl: `https://github.com/${scenario.originRepo}.git`,
        prRepo: scenario.originRepo,
        cwd: '/repo',
        run: (cmd, args) => {
          if (cmd === 'git' && args[0] === 'config' && args.includes('^remote\\.upstream\\.url$')) {
            return scenario.upstreamConfig
          }
          if (cmd === 'git' && args[0] === 'config') return { ok: false, status: 1, out: '', rawOut: '', err: '' }
          if (cmd === 'git' && args[0] === 'ls-remote') {
            return { ok: true, status: 0, out: `${shaA}\trefs/heads/fix/x`, err: '' }
          }
          if (cmd === 'gh' && args[0] === 'pr') return { ok: true, status: 0, out: '[]', rawOut: '[]', err: '' }
          if (cmd === 'gh' && args[0] === 'api' && args[3] === `repos/${scenario.originRepo}`) {
            return { ok: true, status: 0, out: JSON.stringify(scenario.repoInfo), err: '' }
          }
          if (cmd === 'gh' && args[0] === 'api' && String(args[5] || '').endsWith('/pulls')) {
            const target = String(args[5]).slice('repos/'.length, -'/pulls'.length)
            return { ok: true, status: 0, out: JSON.stringify(scenario.pullsByTarget[target] || []), err: '' }
          }
          if (cmd === 'git' && args[0] === 'push') pushed = true
          return { ok: true, status: 0, out: '', err: '' }
        },
      },
    )
    assert.equal(res.remoteDeleted, false, scenario.name)
    assert.equal(res.manualDeleteVerified, scenario.expectOk, scenario.name)
    assert.equal(pushed, false, `${scenario.name}: must never run git push automatically`)
    if (scenario.matchReason) {
      assert.match(res.remoteSkipReason, scenario.matchReason)
    }
  }

  // 3b-reopen-race. Even when tip shaA stays unchanged and a concurrent PR opens/reopens IMMEDIATELY AFTER
  // checkNoLiveOpenPrForBranch sees [], deleteRemoteBranchIfSafe issues ZERO `git push` commands (manual delete only)
  {
    let reopenedPrPresent = false
    const raceCalls = []
    const raceRes = deleteRemoteBranchIfSafe(
      row,
      [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false }],
      {
        originRepo: 'example-a/project',
        pushRepo: 'example-a/project',
        pushUrl: 'https://github.com/example-a/project.git',
        prRepo: 'example-a/project',
        cwd: '/repo',
        run: (cmd, args) => {
          raceCalls.push([cmd, args])
          if (cmd === 'git' && args[0] === 'config') return { ok: false, status: 1, out: '', rawOut: '', err: '' }
          if (cmd === 'git' && args[0] === 'ls-remote') {
            return { ok: true, status: 0, out: `${shaA}\trefs/heads/fix/x`, err: '' }
          }
          if (cmd === 'gh' && args[0] === 'api') {
            return { ok: true, status: 0, out: JSON.stringify({ fork: false }), err: '' }
          }
          if (cmd === 'gh' && args[0] === 'pr') {
            reopenedPrPresent = true
            return { ok: true, status: 0, out: JSON.stringify([]), err: '' }
          }
          return { ok: true, status: 0, out: '', err: '' }
        },
      },
    )
    assert.equal(reopenedPrPresent, true)
    assert.equal(raceRes.remoteDeleted, false)
    assert.equal(raceRes.manualDeleteVerified, true)
    assert.equal(
      raceCalls.some(([, a]) => a[0] === 'push'),
      false,
    )
  }

  // 3c. Fail-closed on invalid remote.upstream.url, repo info errors/bad fields, outbound pulls errors/page limit/null head.repo, and never echo secrets
  assert.equal(
    resolveUpstreamRepoTargets('/repo', 'fork-owner/project', () => ({
      ok: true,
      status: 0,
      rawOut: 'remote.upstream.url\nhttps://user:secret-up@gitlab.example.com/a/b.git\0',
      out: '',
      err: '',
    })).ok,
    false,
  )
  assert.equal(
    JSON.stringify(
      resolveUpstreamRepoTargets('/repo', 'fork-owner/project', () => ({
        ok: true,
        status: 0,
        rawOut: 'remote.upstream.url\nhttps://user:secret-up@gitlab.example.com/a/b.git\0',
        out: '',
        err: '',
      })),
    ).includes('secret-up'),
    false,
  )
  for (const badInfo of [
    { ok: false, status: 1, out: '', err: 'token-leak' },
    { ok: true, status: 0, out: 'not-json', err: '' },
    { ok: true, status: 0, out: JSON.stringify({}), err: '' },
    { ok: true, status: 0, out: JSON.stringify({ fork: true }), err: '' },
    {
      ok: true,
      status: 0,
      out: JSON.stringify({ fork: true, parent: { full_name: 'upstream/repo' }, source: {} }),
      err: '',
    },
    {
      ok: true,
      status: 0,
      out: JSON.stringify({ fork: true, parent: { full_name: 'upstream/repo' } }),
      err: '',
    },
    {
      ok: true,
      status: 0,
      out: JSON.stringify({ fork: true, parent: { full_name: 'upstream/repo' }, source: null }),
      err: '',
    },
    {
      ok: true,
      status: 0,
      out: JSON.stringify({
        fork: true,
        parent: { full_name: 'fork-owner/project' },
        source: { full_name: 'upstream/repo' },
      }),
      err: '',
    },
    {
      ok: true,
      status: 0,
      out: JSON.stringify({
        fork: true,
        parent: { full_name: 'upstream/repo' },
        source: { full_name: 'fork-owner/project' },
      }),
      err: '',
    },
  ]) {
    const r = resolveGithubForkTargets('fork-owner/project', '/repo', () => badInfo)
    assert.equal(r.ok, false)
    assert.equal(JSON.stringify(r).includes('token-leak'), false)
  }
  const hundredOutbound = Array.from({ length: 100 }, (_, i) => ({
    number: i + 1,
    state: 'open',
    head: { ref: 'fix/x', repo: { full_name: 'other/project' } },
  }))
  for (const badPulls of [
    { ok: false, status: 1, out: '', err: 'api-secret' },
    { ok: true, status: 0, out: 'not-json', err: '' },
    { ok: true, status: 0, out: '{}', err: '' },
    { ok: true, status: 0, out: JSON.stringify(hundredOutbound), err: '' },
    {
      ok: true,
      status: 0,
      out: JSON.stringify([{ number: 1, state: 'open', head: { ref: 'fix/x', repo: null } }]),
      err: '',
    },
    {
      ok: true,
      status: 0,
      out: JSON.stringify([
        { number: 2, state: 'closed', head: { ref: 'fix/x', repo: { full_name: 'fork-owner/project' } } },
      ]),
      err: '',
    },
  ]) {
    const r = checkNoLiveOutboundOpenPrs({
      originSlug: 'fork-owner/project',
      targetSlug: 'upstream/project',
      branch: 'fix/x',
      cwd: '/repo',
      run: () => badPulls,
    })
    assert.equal(r.ok, false)
    assert.equal(JSON.stringify(r).includes('api-secret'), false)
  }
  // 4. Reused branch whose merged PR points to an older commit `shaA` is NOT removable at new commit `shaB` when not in `origin/dev`
  //    AND malformed non-null `expectedHeadOid` must fail closed (not disable matching).
  const shaB = 'b'.repeat(40)
  assert.equal(prStateFor(prs, 'fix/x', shaB), null)
  assert.equal(prStateFor(prs, 'fix/x', 'invalid'), null)
  assert.equal(prStateFor(prs, 'fix/x', ''), null)
  assert.equal(prStateFor(prs, 'fix/x'), 'merged')
  assert.equal(prStateFor(prs, 'fix/x', shaA), 'merged')
  assert.equal(
    classify({
      isMain: false,
      path: '/repo-wt',
      branch: 'fix/x',
      locked: false,
      exists: true,
      pr: prStateFor(prs, 'fix/x', shaB),
      inDev: false,
      dirty: 0,
      unpushed: 0,
      idleHours: 24,
    }).removable,
    false,
  )
})

test('deleteLocalWorktreeAndBranchIfUnchanged 复核实时 HEAD/分支切换/脏树并安全移除工作区且保留本地分支（显式删除）', () => {
  const shaA = 'a'.repeat(40)
  const shaB = 'b'.repeat(40)
  const porcelainMainAndWt = `worktree /repo\nHEAD ${shaB}\nbranch refs/heads/main\n\nworktree /repo-wt\nHEAD ${shaA}\nbranch refs/heads/fix/x\n`

  // 1. Protected branch rejected without touching worktree
  const prot = deleteLocalWorktreeAndBranchIfUnchanged({
    wtPath: '/repo-wt',
    branch: 'main',
    expectedOid: shaA,
    rootDir: '/repo',
    run: (cmd, args) => {
      throw new Error(`unexpected cmd: ${cmd} ${args.join(' ')}`)
    },
  })
  assert.equal(prot.removed, false)
  assert.equal(prot.branchDeleted, false)

  // 1b. Already-staged worktree path rejected with zero git calls
  const stagedProtCalls = []
  const stagedProt = deleteLocalWorktreeAndBranchIfUnchanged({
    wtPath: '/tmp/.wt-gc-staging-123-abcd/',
    branch: 'fix/x',
    expectedOid: shaA,
    rootDir: '/repo',
    run: (cmd, args) => {
      stagedProtCalls.push([cmd, args])
      return { ok: true, out: '', err: '' }
    },
  })
  assert.equal(stagedProt.removed, false)
  assert.equal(stagedProt.staged, false)
  assert.equal(stagedProt.stagingPath, null)
  assert.equal(stagedProt.branchDeleted, false)
  assert.equal(stagedProtCalls.length, 0)

  // 2. Mocked happy path quarantines via `worktree move` + `worktree lock`, never invokes `worktree remove`, `update-ref`, or `branch -d/-D`
  const mockCalls = []
  const okMock = deleteLocalWorktreeAndBranchIfUnchanged({
    wtPath: '/repo-wt',
    branch: 'fix/x',
    expectedOid: shaA,
    rootDir: '/repo',
    run: (cmd, args) => {
      mockCalls.push([cmd, args])
      if (args.includes('worktree') && args.includes('list')) {
        return { ok: true, out: porcelainMainAndWt, err: '' }
      }
      if (args.includes('HEAD') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
      if (args.includes('status')) return { ok: true, out: '', rawOut: '', err: '' }
      if (args.includes('symbolic-ref')) return { ok: true, out: 'refs/heads/fix/x', err: '' }
      if (args.includes('refs/heads/fix/x') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
      return { ok: true, out: '', err: '' }
    },
  })
  assert.equal(okMock.removed, false)
  assert.equal(okMock.staged, true)
  assert.match(okMock.stagingPath || '', /^\/\.wt-gc-staging-/)
  assert.equal(okMock.branchDeleted, false)
  assert.equal(okMock.reason, null)
  assert.equal(
    mockCalls.some(([, a]) => a.includes('worktree') && a.includes('move')),
    true,
  )
  assert.equal(
    mockCalls.some(([, a]) => a.includes('worktree') && a.includes('lock')),
    true,
  )
  assert.equal(
    mockCalls.some(([, a]) => a.includes('worktree') && a.includes('remove')),
    false,
  )
  assert.equal(
    mockCalls.some(([, a]) => a.includes('branch') && (a.includes('-d') || a.includes('-D'))),
    false,
  )
  assert.equal(
    mockCalls.some(([, a]) => a.includes('update-ref')),
    false,
  )

  // 2b. Mid-flight checkout switch inside staging after `worktree move` + `lock` triggers `unlock` + rollback `worktree move` with ZERO `worktree remove` / `update-ref -d`
  const raceCalls = []
  let symReads = 0
  const raceMock = deleteLocalWorktreeAndBranchIfUnchanged({
    wtPath: '/repo-wt',
    branch: 'fix/x',
    expectedOid: shaA,
    rootDir: '/repo',
    run: (cmd, args) => {
      raceCalls.push([cmd, args])
      if (args.includes('worktree') && args.includes('list')) {
        return { ok: true, out: porcelainMainAndWt, err: '' }
      }
      if (args.includes('HEAD') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
      if (args.includes('status')) return { ok: true, out: '', rawOut: '', err: '' }
      if (args.includes('symbolic-ref')) {
        symReads += 1
        return { ok: true, out: symReads === 1 ? 'refs/heads/fix/x' : 'refs/heads/fix/switched-midflight', err: '' }
      }
      if (args.includes('refs/heads/fix/x') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
      return { ok: true, out: '', err: '' }
    },
  })
  assert.equal(raceMock.removed, false)
  assert.equal(raceMock.staged, false)
  assert.equal(raceMock.stagingPath, null)
  assert.equal(raceMock.branchDeleted, false)
  assert.equal(raceCalls.filter(([, a]) => a.includes('worktree') && a.includes('move')).length, 2)
  assert.equal(raceCalls.filter(([, a]) => a.includes('worktree') && a.includes('lock')).length, 1)
  assert.equal(raceCalls.filter(([, a]) => a.includes('worktree') && a.includes('unlock')).length, 1)
  assert.equal(
    raceCalls.some(([, a]) => a.includes('worktree') && a.includes('remove')),
    false,
  )
  assert.equal(
    raceCalls.some(([, a]) => a.includes('update-ref')),
    false,
  )

  // 2b-lockfail. `worktree lock` failure rolls back `worktree move` without calling `worktree unlock`
  const lockFailCalls = []
  const lockFailMock = deleteLocalWorktreeAndBranchIfUnchanged({
    wtPath: '/repo-wt',
    branch: 'fix/x',
    expectedOid: shaA,
    rootDir: '/repo',
    run: (cmd, args) => {
      lockFailCalls.push([cmd, args])
      if (args.includes('worktree') && args.includes('list')) return { ok: true, out: porcelainMainAndWt, err: '' }
      if (args.includes('worktree') && args.includes('lock')) return { ok: false, out: '', err: 'lock failed' }
      if (args.includes('HEAD') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
      if (args.includes('status')) return { ok: true, out: '', rawOut: '', err: '' }
      if (args.includes('symbolic-ref')) return { ok: true, out: 'refs/heads/fix/x', err: '' }
      if (args.includes('refs/heads/fix/x') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
      return { ok: true, out: '', err: '' }
    },
  })
  assert.equal(lockFailMock.removed, false)
  assert.equal(lockFailMock.staged, false)
  assert.equal(lockFailMock.stagingPath, null)
  assert.equal(lockFailMock.actualPath, '/repo-wt')
  assert.equal(lockFailMock.locked, false)
  assert.equal(lockFailMock.rollbackFailed, false)
  assert.equal(lockFailCalls.filter(([, a]) => a.includes('worktree') && a.includes('move')).length, 2)
  assert.equal(lockFailCalls.filter(([, a]) => a.includes('worktree') && a.includes('unlock')).length, 0)
  const cleanRollbackAct = buildApplyAction({ path: '/repo-wt', branch: 'fix/x' }, lockFailMock)
  assert.equal(cleanRollbackAct.rollbackFailed, false)
  assert.equal(cleanRollbackAct.actualPath, '/repo-wt')
  assert.match(formatApplyActionSummary(cleanRollbackAct), /^\[apply\] status=skipped_kept_original \|/)

  // 2b-rollback-failed. Failed rollback leaving worktree at stagingPath preserves stagingPath, actualPath, locked,
  // and rollbackFailed across all 3 failure paths and never prints `skipped_kept_original`.
  for (const scenario of [
    {
      name: 'unlock_failed_keeps_locked_staging',
      lockFail: false,
      unlockFail: true,
      rollbackMoveFail: true,
      relockFail: false,
      expectLocked: true,
      expectStatus: 'rollback_failed_left_staged_locked',
    },
    {
      name: 'move_back_failed_relock_ok_keeps_locked_staging',
      lockFail: false,
      unlockFail: false,
      rollbackMoveFail: true,
      relockFail: false,
      expectLocked: true,
      expectStatus: 'rollback_failed_left_staged_locked',
    },
    {
      name: 'move_back_failed_relock_failed_keeps_unlocked_staging',
      lockFail: false,
      unlockFail: false,
      rollbackMoveFail: true,
      relockFail: true,
      expectLocked: false,
      expectStatus: 'rollback_failed_left_staged_unlocked',
    },
    {
      name: 'lock_step_fail_plus_move_back_failed_keeps_unlocked_staging',
      lockFail: true,
      unlockFail: false,
      rollbackMoveFail: true,
      relockFail: false,
      expectLocked: false,
      expectStatus: 'rollback_failed_left_staged_unlocked',
    },
  ]) {
    let moveCalls = 0
    let lockCalls = 0
    let symProbeCount = 0
    const rbFailRes = deleteLocalWorktreeAndBranchIfUnchanged({
      wtPath: '/repo-wt',
      branch: 'fix/x',
      expectedOid: shaA,
      rootDir: '/repo',
      run: (cmd, args) => {
        if (args.includes('worktree') && args.includes('list')) {
          return { ok: true, out: porcelainMainAndWt, err: '' }
        }
        if (args.includes('HEAD') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
        if (args.includes('status')) return { ok: true, out: '', rawOut: '', err: '' }
        if (args.includes('symbolic-ref')) {
          symProbeCount += 1
          return {
            ok: true,
            out: symProbeCount === 1 ? 'refs/heads/fix/x' : 'refs/heads/fix/switched-midflight',
            err: '',
          }
        }
        if (args.includes('refs/heads/fix/x') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
        if (args.includes('worktree') && args.includes('move')) {
          moveCalls += 1
          if (moveCalls === 1) return { ok: true, out: '', err: '' }
          return scenario.rollbackMoveFail
            ? { ok: false, out: '', err: 'rollback move boom' }
            : { ok: true, out: '', err: '' }
        }
        if (args.includes('worktree') && args.includes('lock')) {
          lockCalls += 1
          if (lockCalls === 1 && scenario.lockFail) return { ok: false, out: '', err: 'lock boom' }
          if (lockCalls >= 2 && scenario.relockFail) return { ok: false, out: '', err: 'relock boom' }
          return { ok: true, out: '', err: '' }
        }
        if (args.includes('worktree') && args.includes('unlock')) {
          return scenario.unlockFail ? { ok: false, out: '', err: 'unlock boom' } : { ok: true, out: '', err: '' }
        }
        return { ok: true, out: '', err: '' }
      },
    })
    assert.equal(rbFailRes.removed, false, scenario.name)
    assert.equal(rbFailRes.staged, false, scenario.name)
    assert.equal(rbFailRes.rollbackFailed, true, scenario.name)
    assert.match(rbFailRes.stagingPath || '', /^\/\.wt-gc-staging-/, scenario.name)
    assert.equal(rbFailRes.actualPath, rbFailRes.stagingPath, scenario.name)
    assert.equal(rbFailRes.locked, scenario.expectLocked, scenario.name)

    const act = buildApplyAction({ path: '/repo-wt', branch: 'fix/x' }, rbFailRes)
    assert.equal(act.rollbackFailed, true, scenario.name)
    assert.equal(act.stagingPath, rbFailRes.stagingPath, scenario.name)
    assert.equal(act.actualPath, rbFailRes.stagingPath, scenario.name)
    assert.equal(act.locked, scenario.expectLocked, scenario.name)

    const summary = formatApplyActionSummary(act)
    assert.equal(summary.includes(`status=${scenario.expectStatus}`), true, scenario.name)
    assert.equal(summary.includes('skipped_kept_original'), false, scenario.name)
    assert.equal(summary.includes(`actualPath=${JSON.stringify(rbFailRes.stagingPath)}`), true, scenario.name)
    assert.equal(summary.includes(`stagingPath=${JSON.stringify(rbFailRes.stagingPath)}`), true, scenario.name)
    assert.equal(summary.includes(`locked=${scenario.expectLocked}`), true, scenario.name)
  }

  // 2c. Mocked post-probe concurrent checkout race: even if another worktree checks out `fix/x` right after the last probe, local branch deletion is left explicit and staging never calls `worktree remove` / `update-ref` / `branch`
  const postProbeCalls = []
  const postProbeMock = deleteLocalWorktreeAndBranchIfUnchanged({
    wtPath: '/repo-wt',
    branch: 'fix/x',
    expectedOid: shaA,
    rootDir: '/repo',
    run: (cmd, args) => {
      postProbeCalls.push([cmd, args])
      if (args.includes('worktree') && args.includes('list')) {
        return { ok: true, out: porcelainMainAndWt, err: '' }
      }
      if (args.includes('HEAD') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
      if (args.includes('status')) return { ok: true, out: '', rawOut: '', err: '' }
      if (args.includes('symbolic-ref')) return { ok: true, out: 'refs/heads/fix/x', err: '' }
      if (args.includes('refs/heads/fix/x') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
      return { ok: true, out: '', err: '' }
    },
  })
  assert.equal(postProbeMock.removed, false)
  assert.equal(postProbeMock.staged, true)
  assert.match(postProbeMock.stagingPath || '', /^\/\.wt-gc-staging-/)
  assert.equal(postProbeMock.branchDeleted, false)
  assert.equal(postProbeMock.reason, null)
  assert.equal(
    postProbeCalls.some(([, a]) => a.includes('worktree') && a.includes('remove')),
    false,
  )
  assert.equal(
    postProbeCalls.some(
      ([, a]) => a.includes('update-ref') || (a.includes('branch') && (a.includes('-d') || a.includes('-D'))),
    ),
    false,
  )

  // 3. Real-git worktree CAS & symbolic-ref checks
  const isolatedHome = fs.mkdtempSync(path.join(os.tmpdir(), 'wtgc-cas-home-'))
  const rootTmp = fs.mkdtempSync(path.join(os.tmpdir(), 'wtgc-cas-'))
  try {
    const repoDir = path.join(rootTmp, 'main')
    const wtDir = path.join(rootTmp, 'wt-fix')
    fs.mkdirSync(repoDir, { recursive: true })
    const realEnv = {
      ...process.env,
      HOME: isolatedHome,
      XDG_CONFIG_HOME: path.join(isolatedHome, '.config'),
    }
    const g = (cwd, args) => {
      const r = spawnSync('git', args, { cwd, env: realEnv, encoding: 'utf8' })
      return {
        ok: r.status === 0,
        status: r.status,
        out: (r.stdout || '').trim(),
        rawOut: r.stdout || '',
        err: (r.stderr || '').trim(),
      }
    }
    assert.equal(g(repoDir, ['init', '-q']).ok, true)
    assert.equal(g(repoDir, ['config', 'user.email', 'test@example.com']).ok, true)
    assert.equal(g(repoDir, ['config', 'user.name', 'Test']).ok, true)
    fs.writeFileSync(path.join(repoDir, 'a.txt'), '1\n')
    assert.equal(g(repoDir, ['add', 'a.txt']).ok, true)
    assert.equal(g(repoDir, ['commit', '-q', '-m', 'init']).ok, true)
    assert.equal(g(repoDir, ['worktree', 'add', '-b', 'fix/cas', wtDir]).ok, true)
    fs.writeFileSync(path.join(wtDir, 'b.txt'), '2\n')
    assert.equal(g(wtDir, ['add', 'b.txt']).ok, true)
    assert.equal(g(wtDir, ['commit', '-q', '-m', 'wt commit']).ok, true)
    const wtSha = g(wtDir, ['rev-parse', 'HEAD']).out

    // 3a. Expected OID mismatch (stale snapshot) -> reject before remove or branch delete
    const badHead = deleteLocalWorktreeAndBranchIfUnchanged({
      wtPath: wtDir,
      branch: 'fix/cas',
      expectedOid: shaB,
      rootDir: repoDir,
      env: realEnv,
    })
    assert.equal(badHead.removed, false)
    assert.equal(badHead.branchDeleted, false)
    assert.equal(fs.existsSync(wtDir), true)
    assert.equal(g(repoDir, ['rev-parse', '--verify', 'refs/heads/fix/cas']).out, wtSha)

    // 3b. Branch switched inside worktree at SAME SHA -> reject before remove or branch delete
    assert.equal(g(wtDir, ['checkout', '-q', '-b', 'fix/other']).ok, true)
    const switchedRes = deleteLocalWorktreeAndBranchIfUnchanged({
      wtPath: wtDir,
      branch: 'fix/cas',
      expectedOid: wtSha,
      rootDir: repoDir,
      env: realEnv,
    })
    assert.equal(switchedRes.removed, false)
    assert.equal(switchedRes.branchDeleted, false)
    assert.equal(fs.existsSync(wtDir), true)
    assert.equal(g(wtDir, ['checkout', '-q', 'fix/cas']).ok, true)
    assert.equal(g(repoDir, ['branch', '-D', 'fix/other']).ok, true)

    // 3c. Dirty untracked file in worktree -> reject before remove or branch delete
    fs.writeFileSync(path.join(wtDir, 'untracked.txt'), 'dirty\n')
    const dirtyRes = deleteLocalWorktreeAndBranchIfUnchanged({
      wtPath: wtDir,
      branch: 'fix/cas',
      expectedOid: wtSha,
      rootDir: repoDir,
      env: realEnv,
    })
    assert.equal(dirtyRes.removed, false)
    assert.equal(dirtyRes.branchDeleted, false)
    assert.equal(fs.existsSync(wtDir), true)
    fs.rmSync(path.join(wtDir, 'untracked.txt'))

    // 3c-hidden-untracked. `status.showUntrackedFiles=no` + nested untracked file -> still rejected via `--untracked-files=all`
    assert.deepEqual(buildWorktreeStatusArgs(), ['status', '--porcelain', '--untracked-files=all'])
    assert.equal(g(wtDir, ['config', 'status.showUntrackedFiles', 'no']).ok, true)
    fs.mkdirSync(path.join(wtDir, 'nested'), { recursive: true })
    fs.writeFileSync(path.join(wtDir, 'nested', 'untracked.txt'), 'hidden-dirty\n')
    assert.equal(g(wtDir, ['status', '--porcelain']).rawOut, '')
    assert.notEqual(g(wtDir, buildWorktreeStatusArgs()).rawOut, '')
    const hiddenDirtyRes = deleteLocalWorktreeAndBranchIfUnchanged({
      wtPath: wtDir,
      branch: 'fix/cas',
      expectedOid: wtSha,
      rootDir: repoDir,
      env: realEnv,
    })
    assert.equal(hiddenDirtyRes.removed, false)
    assert.equal(hiddenDirtyRes.staged, false)
    assert.equal(hiddenDirtyRes.branchDeleted, false)
    assert.equal(fs.existsSync(wtDir), true)
    fs.rmSync(path.join(wtDir, 'nested'), { recursive: true, force: true })
    assert.equal(g(wtDir, ['config', '--unset', 'status.showUntrackedFiles']).ok, true)

    // 3d. Clean & matching expectedOid -> moves + locks worktree in recoverable `.wt-gc-staging-*` (never calls `worktree remove`), keeping local branch intact
    const cleanRes = deleteLocalWorktreeAndBranchIfUnchanged({
      wtPath: wtDir,
      branch: 'fix/cas',
      expectedOid: wtSha,
      rootDir: repoDir,
      env: realEnv,
    })
    assert.equal(cleanRes.removed, false)
    assert.equal(cleanRes.staged, true)
    assert.match(cleanRes.stagingPath || '', /[/\\]\.wt-gc-staging-/)
    assert.equal(cleanRes.branchDeleted, false)
    assert.equal(cleanRes.reason, null)
    assert.equal(fs.existsSync(wtDir), false)
    assert.equal(fs.existsSync(cleanRes.stagingPath), true)
    const stagedList = parsePorcelain(g(repoDir, ['worktree', 'list', '--porcelain']).rawOut)
    const stagedEntry = stagedList.find((e) => e.path === cleanRes.stagingPath)
    assert.equal(stagedEntry?.locked, 'wt-gc-staged')
    assert.equal(
      classify(
        {
          ...stagedEntry,
          isMain: false,
          exists: true,
          pr: 'merged',
          dirty: 0,
          unpushed: 0,
          idleHours: 48,
          inDev: true,
        },
        opts,
      ).removable,
      false,
    )
    assert.equal(
      classify(
        {
          ...stagedEntry,
          locked: false,
          isMain: false,
          exists: true,
          pr: 'merged',
          dirty: 0,
          unpushed: 0,
          idleHours: 48,
          inDev: true,
        },
        opts,
      ).status,
      'staged',
    )
    assert.equal(g(repoDir, ['rev-parse', '--verify', 'refs/heads/fix/cas']).out, wtSha)
    assert.equal(g(repoDir, ['worktree', 'unlock', cleanRes.stagingPath]).ok, true)
    assert.equal(g(repoDir, ['worktree', 'remove', cleanRes.stagingPath]).ok, true)

    // 3d-post-probe. Real-git concurrent checkout after manual unlock+remove cleanly checks out preserved branch
    const wtOldPost = path.join(rootTmp, 'wt-old-post')
    const wtConcPost = path.join(rootTmp, 'wt-conc-post')
    assert.equal(g(repoDir, ['worktree', 'add', '-b', 'fix/post-probe', wtOldPost]).ok, true)
    fs.writeFileSync(path.join(wtOldPost, 'p.txt'), 'post\n')
    assert.equal(g(wtOldPost, ['add', 'p.txt']).ok, true)
    assert.equal(g(wtOldPost, ['commit', '-q', '-m', 'post probe commit']).ok, true)
    const postProbeSha = g(wtOldPost, ['rev-parse', 'HEAD']).out
    const baseMainSha = g(repoDir, ['rev-parse', 'HEAD']).out
    assert.equal(g(repoDir, ['worktree', 'add', '--detach', wtConcPost, baseMainSha]).ok, true)

    const removeOldRes = deleteLocalWorktreeAndBranchIfUnchanged({
      wtPath: wtOldPost,
      branch: 'fix/post-probe',
      expectedOid: postProbeSha,
      rootDir: repoDir,
      env: realEnv,
    })
    assert.equal(removeOldRes.removed, false)
    assert.equal(removeOldRes.staged, true)
    assert.equal(removeOldRes.branchDeleted, false)
    assert.equal(fs.existsSync(wtOldPost), false)
    assert.equal(fs.existsSync(removeOldRes.stagingPath), true)
    assert.equal(g(repoDir, ['worktree', 'unlock', removeOldRes.stagingPath]).ok, true)
    assert.equal(g(repoDir, ['worktree', 'remove', removeOldRes.stagingPath]).ok, true)
    assert.equal(g(wtConcPost, ['checkout', '-q', 'fix/post-probe']).ok, true)
    assert.equal(g(wtConcPost, ['symbolic-ref', '--quiet', 'HEAD']).out, 'refs/heads/fix/post-probe')
    assert.equal(g(wtConcPost, ['rev-parse', '--verify', 'HEAD']).out, postProbeSha)
    assert.equal(g(repoDir, ['worktree', 'remove', wtConcPost]).ok, true)
    assert.equal(g(repoDir, ['branch', '-D', 'fix/post-probe']).ok, true)
    assert.equal(g(repoDir, ['branch', '-D', 'fix/cas']).ok, true)

    // 3e. Real-git detached worktree is skipped before any move/lock so post-probe detached commits cannot be orphaned
    const wtDetachedDir = path.join(rootTmp, 'wt-detached')
    const baseSha = g(repoDir, ['rev-parse', 'HEAD']).out
    assert.equal(g(repoDir, ['worktree', 'add', '--detach', wtDetachedDir, baseSha]).ok, true)
    const detachedSkipped = deleteLocalWorktreeAndBranchIfUnchanged({
      wtPath: wtDetachedDir,
      branch: null,
      expectedOid: baseSha,
      rootDir: repoDir,
      env: realEnv,
    })
    assert.equal(detachedSkipped.removed, false)
    assert.equal(detachedSkipped.staged, false)
    assert.equal(detachedSkipped.branchDeleted, false)
    assert.match(detachedSkipped.reason, /detached/i)
    assert.equal(fs.existsSync(wtDetachedDir), true)
    fs.writeFileSync(path.join(wtDetachedDir, 'detached.txt'), 'keep\n')
    assert.equal(g(wtDetachedDir, ['add', 'detached.txt']).ok, true)
    assert.equal(g(wtDetachedDir, ['commit', '-q', '-m', 'detached post-probe commit']).ok, true)
    const newDetachedSha = g(wtDetachedDir, ['rev-parse', '--verify', 'HEAD']).out
    assert.notEqual(newDetachedSha, baseSha)
    assert.equal(g(wtDetachedDir, ['reflog', 'show', '-n', '1', '--format=%H', 'HEAD']).out, newDetachedSha)
    assert.equal(g(repoDir, ['worktree', 'remove', '--force', wtDetachedDir]).ok, true)

    // 3f. Real-git post-verification race: concurrent process detaches HEAD and creates a clean commit IMMEDIATELY AFTER final verification inside staging; worktree stays recoverable+locked (ZERO `worktree remove`)
    const wtPostVerifyDir = path.join(rootTmp, 'wt-post-verify-detach')
    assert.equal(g(repoDir, ['worktree', 'add', '-b', 'fix/post-verify-detach', wtPostVerifyDir]).ok, true)
    fs.writeFileSync(path.join(wtPostVerifyDir, 'pv.txt'), 'orig\n')
    assert.equal(g(wtPostVerifyDir, ['add', 'pv.txt']).ok, true)
    assert.equal(g(wtPostVerifyDir, ['commit', '-q', '-m', 'orig commit']).ok, true)
    const origPvSha = g(wtPostVerifyDir, ['rev-parse', 'HEAD']).out
    let stagingDirCaptured = null
    let refVerifyCount = 0
    let lateDetachedSha = null
    const recordedPostVerifyCalls = []
    const postVerifyRes = deleteLocalWorktreeAndBranchIfUnchanged({
      wtPath: wtPostVerifyDir,
      branch: 'fix/post-verify-detach',
      expectedOid: origPvSha,
      rootDir: repoDir,
      env: realEnv,
      run: (cmd, args, cwd, runOpts) => {
        recordedPostVerifyCalls.push([cmd, args])
        const r = spawnSync(cmd, args, {
          cwd,
          env: runOpts?.env || realEnv,
          encoding: 'utf8',
          maxBuffer: 64 << 20,
        })
        const res = {
          ok: r.status === 0,
          status: r.status,
          out: (r.stdout || '').trim(),
          rawOut: r.stdout || '',
          err: (r.stderr || r.error?.message || '').trim(),
          stderr: (r.stderr || '').trim(),
        }
        if (args.includes('worktree') && args.includes('move') && res.ok) {
          stagingDirCaptured = args[args.length - 1]
        }
        if (args.includes('rev-parse') && args.includes('refs/heads/fix/post-verify-detach') && res.ok) {
          refVerifyCount += 1
          if (refVerifyCount === 2) {
            assert.equal(g(stagingDirCaptured, ['checkout', '--detach', '-q']).ok, true)
            fs.writeFileSync(path.join(stagingDirCaptured, 'late-detached.txt'), 'late\n')
            assert.equal(g(stagingDirCaptured, ['add', 'late-detached.txt']).ok, true)
            assert.equal(g(stagingDirCaptured, ['commit', '-q', '-m', 'post-verification detached commit']).ok, true)
            assert.equal(g(stagingDirCaptured, ['status', '--porcelain']).rawOut, '')
            lateDetachedSha = g(stagingDirCaptured, ['rev-parse', '--verify', 'HEAD']).out
            assert.notEqual(lateDetachedSha, origPvSha)
          }
        }
        return res
      },
    })
    assert.equal(refVerifyCount, 2)
    assert.equal(postVerifyRes.removed, false)
    assert.equal(postVerifyRes.staged, true)
    assert.equal(postVerifyRes.branchDeleted, false)
    assert.equal(postVerifyRes.stagingPath, stagingDirCaptured)
    assert.equal(postVerifyRes.reason, null)
    assert.equal(
      recordedPostVerifyCalls.some(([, a]) => a.includes('worktree') && a.includes('remove')),
      false,
      'must never run git worktree remove automatically',
    )
    assert.equal(fs.existsSync(stagingDirCaptured), true)
    assert.equal(g(stagingDirCaptured, ['rev-parse', '--verify', 'HEAD']).out, lateDetachedSha)
    assert.equal(g(stagingDirCaptured, ['reflog', 'show', '-n', '1', '--format=%H', 'HEAD']).out, lateDetachedSha)
    assert.equal(g(repoDir, ['rev-parse', '--verify', 'refs/heads/fix/post-verify-detach']).out, origPvSha)
    const pvList = parsePorcelain(g(repoDir, ['worktree', 'list', '--porcelain']).rawOut)
    const pvEntry = pvList.find((e) => e.path === stagingDirCaptured)
    assert.equal(pvEntry?.locked, 'wt-gc-staged')
    assert.equal(pvEntry?.detached, true)
    assert.equal(pvEntry?.head, lateDetachedSha)
    assert.equal(
      classify(
        { ...pvEntry, isMain: false, exists: true, pr: 'merged', dirty: 0, unpushed: 0, idleHours: 48, inDev: true },
        opts,
      ).removable,
      false,
    )
    assert.equal(
      classify(
        {
          ...pvEntry,
          locked: false,
          isMain: false,
          exists: true,
          pr: 'merged',
          dirty: 0,
          unpushed: 0,
          idleHours: 48,
          inDev: true,
        },
        opts,
      ).removable,
      false,
    )
    assert.equal(g(repoDir, ['worktree', 'unlock', stagingDirCaptured]).ok, true)
    assert.equal(g(repoDir, ['worktree', 'remove', stagingDirCaptured]).ok, true)
    assert.equal(g(repoDir, ['branch', '-D', 'fix/post-verify-detach']).ok, true)
  } finally {
    fs.rmSync(rootTmp, { recursive: true, force: true })
    fs.rmSync(isolatedHome, { recursive: true, force: true })
  }

  // 4. Mocked post-probe detached HEAD advance: detached candidate refuses immediately with zero git/move/remove commands; attached candidate detaching mid-flight inside quarantine triggers rollback move
  const detPostProbeCalls = []
  const detPostProbeRes = deleteLocalWorktreeAndBranchIfUnchanged({
    wtPath: '/repo-wt',
    branch: null,
    expectedOid: shaA,
    rootDir: '/repo',
    run: (cmd, args) => {
      detPostProbeCalls.push([cmd, args])
      return { ok: true, out: shaB, err: '' }
    },
  })
  assert.equal(detPostProbeRes.removed, false)
  assert.equal(detPostProbeRes.branchDeleted, false)
  assert.match(detPostProbeRes.reason, /detached/i)
  assert.equal(detPostProbeCalls.length, 0)

  const detMidCalls = []
  let detSymReads = 0
  const detMidRace = deleteLocalWorktreeAndBranchIfUnchanged({
    wtPath: '/repo-wt',
    branch: 'fix/x',
    expectedOid: shaA,
    rootDir: '/repo',
    run: (cmd, args) => {
      detMidCalls.push([cmd, args])
      if (args.includes('worktree') && args.includes('list')) return { ok: true, out: porcelainMainAndWt, err: '' }
      if (args.includes('HEAD') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
      if (args.includes('status')) return { ok: true, out: '', rawOut: '', err: '' }
      if (args.includes('symbolic-ref')) {
        detSymReads += 1
        return detSymReads === 1
          ? { ok: true, status: 0, out: 'refs/heads/fix/x', err: '' }
          : { ok: false, status: 1, out: '', err: '' }
      }
      if (args.includes('refs/heads/fix/x') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
      return { ok: true, out: '', err: '' }
    },
  })
  assert.equal(detMidRace.removed, false)
  assert.equal(detMidRace.branchDeleted, false)
  assert.equal(detMidCalls.filter(([, a]) => a.includes('worktree') && a.includes('move')).length, 2)
  assert.equal(
    detMidCalls.some(([, a]) => a.includes('worktree') && a.includes('remove')),
    false,
  )

  // 5. No local branch deletion means no spurious restore on concurrent post-probe checkouts either
  const idleTmp = fs.mkdtempSync(path.join(os.tmpdir(), 'wtgc-idle-'))
  try {
    const wtFake = path.join(idleTmp, 'wt-active')
    fs.mkdirSync(wtFake, { recursive: true })
    const oldDate = new Date(Date.now() - 24 * 3.6e6)
    fs.utimesSync(wtFake, oldDate, oldDate)
    const idleCalls = []
    const idleRes = deleteLocalWorktreeAndBranchIfUnchanged({
      wtPath: wtFake,
      branch: 'fix/x',
      expectedOid: shaA,
      rootDir: idleTmp,
      minIdleHours: 6,
      run: (cmd, args) => {
        idleCalls.push([cmd, args])
        if (args.includes('worktree') && args.includes('list')) {
          return {
            ok: true,
            out: `worktree ${idleTmp}\nHEAD ${shaB}\nbranch refs/heads/main\n\nworktree ${wtFake}\nHEAD ${shaA}\nbranch refs/heads/fix/x\n`,
            err: '',
          }
        }
        if (args.includes('worktree') && args.includes('move')) {
          const dst = args[args.length - 1]
          if (dst !== wtFake) {
            fs.mkdirSync(dst, { recursive: true })
          }
          return { ok: true, out: '', err: '' }
        }
        if (args.includes('HEAD') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
        if (args.includes('status')) return { ok: true, out: '', rawOut: '', err: '' }
        if (args.includes('symbolic-ref')) return { ok: true, status: 0, out: 'refs/heads/fix/x', err: '' }
        if (args.includes('refs/heads/fix/x') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
        return { ok: true, out: '', err: '' }
      },
    })
    assert.equal(idleRes.removed, false)
    assert.match(idleRes.reason, /闲置时间不足/)
    assert.equal(idleCalls.filter(([, a]) => a.includes('worktree') && a.includes('move')).length, 2)
    assert.equal(
      idleCalls.some(([, a]) => a.includes('worktree') && a.includes('remove')),
      false,
    )
  } finally {
    fs.rmSync(idleTmp, { recursive: true, force: true })
  }
  // 7. Missing/unreadable path under minIdleHours: 6 fails closed before worktree move/remove
  const missingIdleCalls = []
  const missingWtPath = path.join(os.tmpdir(), `wtgc-missing-${Date.now()}-${Math.random().toString(16).slice(2)}`)
  const missingPorcelain = `worktree /repo\nHEAD ${shaB}\nbranch refs/heads/main\n\nworktree ${missingWtPath}\nHEAD ${shaA}\nbranch refs/heads/fix/x\n`
  const missingIdleRes = deleteLocalWorktreeAndBranchIfUnchanged({
    wtPath: missingWtPath,
    branch: 'fix/x',
    expectedOid: shaA,
    rootDir: '/repo',
    minIdleHours: 6,
    run: (cmd, args) => {
      missingIdleCalls.push([cmd, args])
      if (args.includes('worktree') && args.includes('list')) return { ok: true, out: missingPorcelain, err: '' }
      if (args.includes('HEAD') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
      if (args.includes('status')) return { ok: true, out: '', rawOut: '', err: '' }
      if (args.includes('symbolic-ref')) return { ok: true, status: 0, out: 'refs/heads/fix/x', err: '' }
      if (args.includes('refs/heads/fix/x') && args.includes('rev-parse')) return { ok: true, out: shaA, err: '' }
      return { ok: true, out: '', err: '' }
    },
  })
  assert.equal(missingIdleRes.removed, false)
  assert.equal(missingIdleRes.branchDeleted, false)
  assert.match(missingIdleRes.reason, /闲置时间不足/)
  assert.equal(
    missingIdleCalls.some(([, a]) => a.includes('worktree') && (a.includes('move') || a.includes('remove'))),
    false,
  )
})

test('resolveWorktreeGitDir 和 idleHours 基于 worktree 目录解析相对 .git gitdir', () => {
  assert.equal(
    resolveWorktreeGitDir('/tmp/a/worktrees/wt', '../../repo/.git/worktrees/wt', false),
    '/tmp/a/worktrees/wt/../../repo/.git/worktrees/wt',
  )
  assert.equal(
    resolveWorktreeGitDir('C:\\a\\worktrees\\wt', '..\\..\\repo\\.git\\worktrees\\wt', true),
    'C:/a/worktrees/wt/../../repo/.git/worktrees/wt',
  )
  assert.equal(resolveWorktreeGitDir('C:\\a\\wt', '\\repo\\.git', true), 'C:/repo/.git')
  assert.equal(resolveWorktreeGitDir('/tmp/a/wt/', '../repo/.git', false), '/tmp/a/wt/../repo/.git')
  assert.equal(
    resolveWorktreeGitDir('/tmp/a/worktrees/wt', '/abs/repo/.git/worktrees/wt', false),
    '/abs/repo/.git/worktrees/wt',
  )
  assert.equal(
    resolveWorktreeGitDir('/tmp/a/worktrees/wt', 'C:\\repo\\.git\\worktrees\\wt', false),
    '/mnt/c/repo/.git/worktrees/wt',
  )

  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'wtgc-rel-gitdir-'))
  try {
    const wtDir = path.join(tmpRoot, 'worktrees', 'wt')
    const gitAdminDir = path.join(tmpRoot, 'repo', '.git', 'worktrees', 'wt')
    fs.mkdirSync(wtDir, { recursive: true })
    fs.mkdirSync(path.join(gitAdminDir, 'logs'), { recursive: true })
    fs.writeFileSync(path.join(wtDir, '.git'), 'gitdir: ../../repo/.git/worktrees/wt\n', 'utf8')
    const headFile = path.join(gitAdminDir, 'HEAD')
    const logHeadFile = path.join(gitAdminDir, 'logs', 'HEAD')
    fs.writeFileSync(headFile, 'ref: refs/heads/fix/x\n', 'utf8')
    fs.writeFileSync(logHeadFile, '0000000 1111111 test <t@example.com> 0 +0000\n', 'utf8')

    const twelveHoursAgo = new Date(Date.now() - 12 * 3.6e6)
    fs.utimesSync(headFile, twelveHoursAgo, twelveHoursAgo)
    fs.utimesSync(logHeadFile, twelveHoursAgo, twelveHoursAgo)

    const hours = idleHours(wtDir, { failClosed: true, isWin: false })
    assert.ok(hours >= 11, `relative gitdir must resolve against wtDir (got ${hours}h)`)

    // When metadata files are absent at the resolved relative target, failClosed still returns 0
    fs.rmSync(headFile)
    fs.rmSync(logHeadFile)
    assert.equal(idleHours(wtDir, { failClosed: true, isWin: false }), 0)
  } finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true })
  }

  // Symlink + `..` fixtures: preserve kernel symlink traversal rather than lexical path.resolve/path.join
  const symRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'wtgc-symlink-gitdir-'))
  try {
    const twelveHoursAgo = new Date(Date.now() - 12 * 3.6e6)
    const writeMeta = (dir, ts = null) => {
      fs.mkdirSync(path.join(dir, 'logs'), { recursive: true })
      const h = path.join(dir, 'HEAD')
      const lh = path.join(dir, 'logs', 'HEAD')
      fs.writeFileSync(h, 'ref: refs/heads/fix/x\n', 'utf8')
      fs.writeFileSync(lh, '0000000 1111111 test <t@example.com> 0 +0000\n', 'utf8')
      if (ts) {
        fs.utimesSync(h, ts, ts)
        fs.utimesSync(lh, ts, ts)
      }
      return { h, lh }
    }

    // Fixture 1: `local` itself is a symlink; `../../repo` resolves relative to symlink target, not lexical parent
    const realWt1 = path.join(symRoot, 'real', 'a', 'wt')
    const linkDir1 = path.join(symRoot, 'links')
    const wtLink1 = path.join(linkDir1, 'wt_link')
    fs.mkdirSync(realWt1, { recursive: true })
    fs.mkdirSync(linkDir1, { recursive: true })
    fs.symlinkSync(realWt1, wtLink1)
    fs.writeFileSync(path.join(realWt1, '.git'), 'gitdir: ../../repo/.git/worktrees/wt\n', 'utf8')
    const realGit1 = writeMeta(path.join(symRoot, 'real', 'repo', '.git', 'worktrees', 'wt'))
    writeMeta(path.join(symRoot, 'repo', '.git', 'worktrees', 'wt'), twelveHoursAgo)

    assert.ok(idleHours(wtLink1, { failClosed: true, isWin: false }) < 1)
    fs.utimesSync(realGit1.h, twelveHoursAgo, twelveHoursAgo)
    fs.utimesSync(realGit1.lh, twelveHoursAgo, twelveHoursAgo)
    assert.ok(idleHours(wtLink1, { failClosed: true, isWin: false }) >= 11)

    // Fixture 2: relative `rawGitdir` contains `<symlink>/..`
    const wt2 = path.join(symRoot, 'f2', 'wt')
    const sub2 = path.join(symRoot, 'f2', 'other', 'sub')
    fs.mkdirSync(wt2, { recursive: true })
    fs.mkdirSync(sub2, { recursive: true })
    fs.symlinkSync(sub2, path.join(wt2, 'link_to_deep'))
    fs.writeFileSync(path.join(wt2, '.git'), 'gitdir: link_to_deep/../repo/.git/worktrees/wt\n', 'utf8')
    const realGit2 = writeMeta(path.join(symRoot, 'f2', 'other', 'repo', '.git', 'worktrees', 'wt'))
    writeMeta(path.join(wt2, 'repo', '.git', 'worktrees', 'wt'), twelveHoursAgo)

    assert.ok(idleHours(wt2, { failClosed: true, isWin: false }) < 1)
    fs.utimesSync(realGit2.h, twelveHoursAgo, twelveHoursAgo)
    fs.utimesSync(realGit2.lh, twelveHoursAgo, twelveHoursAgo)
    assert.ok(idleHours(wt2, { failClosed: true, isWin: false }) >= 11)

    // Fixture 3: absolute `rawGitdir` contains `<symlink>/..` (idleHours must not lexically normalize gitdir via path.join)
    const nowTs = new Date()
    fs.utimesSync(realGit2.h, nowTs, nowTs)
    fs.utimesSync(realGit2.lh, nowTs, nowTs)
    fs.writeFileSync(path.join(wt2, '.git'), `gitdir: ${wt2}/link_to_deep/../repo/.git/worktrees/wt\n`, 'utf8')
    assert.ok(idleHours(wt2, { failClosed: true, isWin: false }) < 1)
  } finally {
    fs.rmSync(symRoot, { recursive: true, force: true })
  }
})

test('formatApplyActionSummary 对含空格和 shell 元字符的路径/分支使用独立 JSON 字段且不拼接可执行命令', () => {
  const nastyWt = '/tmp/my dir/$(touch pwned); rm -rf /'
  const nastyStage = 'C:\\Program Files\\wt $(id)\\.wt-gc-staging-1-abcd'
  const nastyBranch = 'fix/$(whoami);echo'
  const summary = formatApplyActionSummary({
    path: nastyWt,
    staged: true,
    stagingPath: nastyStage,
    removed: false,
    branchDeleted: false,
    branch: nastyBranch,
    remoteManualCandidate: true,
    remoteRepoSlug: 'example-a/project',
    remoteExpectedOid: 'a'.repeat(40),
    remoteSkipReason: 'manual',
  })
  assert.match(summary, /status=staged_locked/)
  assert.equal(summary.includes(`path=${JSON.stringify(nastyWt)}`), true)
  assert.equal(summary.includes(`stagingPath=${JSON.stringify(nastyStage)}`), true)
  assert.equal(summary.includes(`preservedBranch=${JSON.stringify(nastyBranch)}`), true)
  assert.equal(summary.includes(`branch=${JSON.stringify(nastyBranch)}`), true)
  assert.equal(summary.includes('repo="example-a/project"'), true)
  assert.equal(summary.includes('git worktree unlock '), false)
  assert.equal(summary.includes('git worktree remove '), false)
  assert.equal(summary.includes('git branch -d '), false)
  assert.equal(summary.includes('git push '), false)
})

test('hasEmbeddedUrlCredentials 拒绝内嵌凭据 URL，仅放行无凭据地址与标准 ssh git 用户', () => {
  for (const unsafeUrl of [
    'https://user:pass@github.com/example-a/project.git',
    'https://ghp_secret@github.com/example-a/project.git',
    'https://:pass@github.com/example-a/project.git',
    'https://@github.com/example-a/project.git',
    'http://token@github.com/example-a/project.git',
    'ssh://git:pw@github.com/example-a/project.git',
    'ssh://git:@github.com/example-a/project.git',
    'ssh://token@github.com/example-a/project.git',
    'git://user@github.com/example-a/project.git',
    'git:secret@github.com:example-a/project.git',
    '',
    null,
  ]) {
    assert.equal(hasEmbeddedUrlCredentials(unsafeUrl), true, `should reject ${String(unsafeUrl)}`)
  }
  for (const safeUrl of [
    'https://github.com/example-a/project.git',
    'git@github.com:example-a/project.git',
    'ssh://git@github.com/example-a/project.git',
    'ssh://github.com/example-a/project.git',
    'git://github.com/example-a/project.git',
  ]) {
    assert.equal(hasEmbeddedUrlCredentials(safeUrl), false, `should allow ${safeUrl}`)
  }
})

test('deleteRemoteBranchIfSafe 在调用 git ls-remote 前拒绝内嵌凭据 URL，且 clean HTTPS 绝不泄露 targetUrl', () => {
  const shaA = 'a'.repeat(40)
  const row = { path: '/tmp/wt-cred', branch: 'fix/x', head: shaA, pr: 'merged' }
  const prs = [{ headRefName: 'fix/x', state: 'MERGED', headRefOid: shaA, isCrossRepository: false }]

  for (const [label, secretToken, secretPushUrl] of [
    ['user:pass', 'super-secret-token', 'https://user:super-secret-token@github.com/example-a/project.git'],
    ['token-only', 'ghp_secret_only', 'https://ghp_secret_only@github.com/example-a/project.git'],
  ]) {
    const calls = []
    const rejected = deleteRemoteBranchIfSafe(row, prs, {
      originRepo: 'example-a/project',
      pushRepo: 'example-a/project',
      pushUrl: secretPushUrl,
      prRepo: 'example-a/project',
      cwd: '/repo',
      run: (cmd, args) => {
        calls.push([cmd, args])
        return { ok: true, status: 0, out: '', err: '' }
      },
    })
    assert.equal(rejected.remoteDeleted, false, label)
    assert.equal(rejected.manualDeleteVerified, false, label)
    assert.match(rejected.remoteSkipReason, /credential helper|内嵌凭据/, label)
    assert.equal(calls.length, 0, `${label}: must reject before spawning git/gh`)
    assert.equal('targetUrl' in rejected, false, label)
    assert.equal(JSON.stringify(rejected).includes(secretToken), false, label)
    assert.equal(JSON.stringify(rejected).includes('https://'), false, label)

    const rejAct = buildApplyAction(
      row,
      { staged: true, stagingPath: '/tmp/.wt-gc-staging-1-cred', removed: false, branchDeleted: false, reason: null },
      rejected,
    )
    assert.equal('remoteTargetUrl' in rejAct, false, label)
    const rejJson = JSON.stringify({ rows: [], orphans: [], actions: [rejAct] })
    assert.equal(rejJson.includes(secretToken), false, label)
    assert.equal(rejJson.includes('https://'), false, label)
    const rejHuman = formatApplyActionSummary(rejAct)
    assert.equal(rejHuman.includes(secretToken), false, label)
    assert.equal(rejHuman.includes('https://'), false, label)
  }

  // Live remote URL read via resolveOriginRepoIdentity with embedded token also stops before ls-remote/config/gh.
  const liveToken = 'ghp_live_remote_secret'
  const liveCalls = []
  const rejectedLive = deleteRemoteBranchIfSafe(row, prs, {
    originRepo: 'example-a/project',
    pushRepo: 'example-a/project',
    prRepo: 'example-a/project',
    cwd: '/repo',
    run: (cmd, args) => {
      liveCalls.push([cmd, args])
      if (cmd === 'git' && args[0] === 'remote' && args[1] === 'get-url' && args[2] === '--all') {
        return { ok: true, status: 0, out: 'https://github.com/example-a/project.git\n', err: '' }
      }
      if (cmd === 'git' && args[0] === 'remote' && args[1] === 'get-url' && args[2] === '--push') {
        return { ok: true, status: 0, out: `https://${liveToken}@github.com/example-a/project.git\n`, err: '' }
      }
      throw new Error(`unexpected command: ${cmd} ${args.join(' ')}`)
    },
  })
  assert.equal(rejectedLive.remoteDeleted, false)
  assert.equal(rejectedLive.manualDeleteVerified, false)
  assert.equal(
    liveCalls.some(
      ([cmd, args]) => cmd === 'gh' || (cmd === 'git' && (args[0] === 'ls-remote' || args[0] === 'config')),
    ),
    false,
  )
  assert.equal(JSON.stringify(rejectedLive).includes(liveToken), false)

  // Clean credential-free HTTPS URL verifies normally and emits only repoSlug + expectedOid without URLs.
  const remoteRes = deleteRemoteBranchIfSafe(row, prs, {
    originRepo: 'example-a/project',
    pushRepo: 'example-a/project',
    pushUrl: 'https://github.com/example-a/project.git',
    prRepo: 'example-a/project',
    cwd: '/repo',
    run: (cmd, args) => {
      if (cmd === 'git' && args[0] === 'config') return { ok: false, status: 1, out: '', rawOut: '', err: '' }
      if (cmd === 'git' && args[0] === 'ls-remote') {
        return { ok: true, status: 0, out: `${shaA}\trefs/heads/fix/x`, err: '' }
      }
      if (cmd === 'gh' && args[0] === 'api') {
        return { ok: true, status: 0, out: JSON.stringify({ fork: false }), rawOut: '', err: '' }
      }
      if (cmd === 'gh' && args[0] === 'pr') {
        return { ok: true, status: 0, out: '[]', rawOut: '[]', err: '' }
      }
      return { ok: true, status: 0, out: '', err: '' }
    },
  })

  assert.equal(remoteRes.remoteDeleted, false)
  assert.equal(remoteRes.manualDeleteVerified, true)
  assert.equal(remoteRes.repoSlug, 'example-a/project')
  assert.equal(remoteRes.expectedOid, shaA)
  assert.equal('targetUrl' in remoteRes, false)
  assert.equal(JSON.stringify(remoteRes).includes('https://'), false)

  const act = buildApplyAction(
    row,
    { staged: true, stagingPath: '/tmp/.wt-gc-staging-1-abcd', removed: false, branchDeleted: false, reason: null },
    remoteRes,
  )
  assert.equal('remoteTargetUrl' in act, false)
  assert.equal(act.remoteRepoSlug, 'example-a/project')
  assert.equal(act.remoteExpectedOid, shaA)

  const jsonOut = JSON.stringify({ rows: [], orphans: [], actions: [act] })
  assert.equal(jsonOut.includes('example-a/project'), true)
  assert.equal(jsonOut.includes(shaA), true)
  assert.equal(jsonOut.includes('https://'), false)

  const humanOut = formatApplyActionSummary(act)
  assert.equal(humanOut.includes('repo="example-a/project"'), true)
  assert.equal(humanOut.includes('branch="fix/x"'), true)
  assert.equal(humanOut.includes(`expectedOid=${JSON.stringify(shaA)}`), true)
  assert.equal(humanOut.includes('https://'), false)
})
