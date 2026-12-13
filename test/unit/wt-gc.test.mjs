// node --test test/unit/wt-gc.test.mjs
// 每个“不可删”条件各配一个只违反它自己的反例（code-standards §2.15）。
import assert from 'node:assert/strict'
import test from 'node:test'
import { classify, parsePorcelain, prStateFor, registrarGit, sideOf, toLocal } from '../../scripts/wt-gc.mjs'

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
  assert.equal(st({ exists: false }), 'missing')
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
