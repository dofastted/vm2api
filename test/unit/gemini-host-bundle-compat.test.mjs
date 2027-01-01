import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import test from 'node:test'

// The panel lets a host keep its old maintenance bundle across control plane upgrades (#4964).
// Which bundles still work is written down by hand in maintenance.rs; this test notices when the
// bundled files change and nobody looked at those two versions.
const root = path.resolve(import.meta.dirname, '../..')
const RUST = 'crates/control-plane/vm2-gemini-admin/src/gemini_host/maintenance.rs'
const PAYLOAD = 'deploy/payload.json'

// The bundle content as of release `latestChange`.
const RECORDED = {
  latestChange: '2.0.295',
  digests: {
    'config/capacity-defaults.json': '97bc72e36c5ab6b9b39265f141dbbccfceec57dfca69fc6ae35806f150225ab2',
    'deploy/gemini-host.service.example': 'dee23b2fa1d21ff6b9f9aa313e0e31d0d05efb5c270e1874b4241bbb689d0ac9',
    'deploy/gemini-maintenance.service.example': 'c6529ee42c714a28edb2115ed64bb093b0455370a5f7c8ca0ebe829b64690080',
    'deploy/payload.json': '3773cb7762aa29ce024f2e059ddba6ec37e0c6b492cda34ad4f9dc85468c7631',
    'scripts/fetch-default-gemini.py': '216249938773e1cbeea2db04927f257b8465ae81f7a2a7f341f01a663a6842e0',
    'scripts/gemini-host-egress.sh': 'a25938a104b3769b57ba4ba8785ac5998d080a6e4083974e0527f49a60d723a2',
    'scripts/gemini-host.py': '1b125ac4c8d93dda74fdbcf86f0f58a145c3696f66866f5a2ec1590d281ebebd',
    'scripts/gemini-maintenance.py': '30cce84d880d99a25361c6278f0eac04256c939f8a3d2fa3936975a6735641ef',
    'scripts/gemini_agy_patch.py': '18180ed95a0c052a3c39f47d38dc6f30870ce8a85572b21ab5bc2e26fec3b06e',
    'scripts/gemini_host_account.py': 'ce0024fd9c133628358ccf4607549ab50f298921019714ab27f8c0a8aa967aa3',
    'scripts/gemini_host_apparmor.py': 'c8ce77d7c6e391018f2cfa262f1f149a10824a0749eb551123c9cfee13ab89b0',
    'scripts/gemini_host_inference.py': 'e08b1712e24cc5791ab7e76dff36752725b22ebacc93e2b561925ad0e8c07349',
    'scripts/gemini_host_native.py': 'e7fafb3c550f525647e68e94ed0dac3a94be4ce4e095cb71920aeb1501d613f9',
  },
}

const HOW_TO_FIX = `
宿主维护组件（deploy/install.sh 复制到宿主的文件）变了，请处理 ${RUST} 里的两个版本号：
1. LATEST_HOST_BUNDLE_CHANGE 改成会带上这次改动的发行版本，按 VERSION 和同系列最新正式标签中较新者推算；
   这个版本若已在合并前发布，要再往后改一个。
2. 判断 MIN_HOST_BUNDLE_VERSION 要不要提高。没同步的旧宿主配上新控制面时，只要安装、修复、
   更新 CLI 或更新 CRAGGemini 会失败或换错文件，就提高到同一个版本。例如：
   - kin-egress 校验值、公钥或默认载荷变了：旧宿主会校验失败，必须提高；
   - 新载荷依赖新的 agy 配对规则、补丁或维护流程：必须提高；
   - 只改了提示、日志、注释或与换载荷无关的运行逻辑：不提高，面板只提示“宿主脚本有更新”。
3. 把本文件的 RECORDED 改成新的 latestChange 和下面的摘要：
`

function bashArray(script, declaration) {
  const start = script.indexOf(declaration)
  assert.ok(start >= 0, `deploy/install.sh 里找不到 ${declaration}`)
  const body = script.slice(start + declaration.length, script.indexOf(')', start))
  return body.split(/\s+/).filter(Boolean)
}

function bundledFiles() {
  const script = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
  const prepare = script.slice(script.indexOf('prepare_gemini_maintenance() ('))
  const files = bashArray(prepare, 'local -a files=(').flatMap((entry) =>
    entry === '"${GEMINI_DEFAULT_FETCH_FILES[@]}"' ? bashArray(script, '\nGEMINI_DEFAULT_FETCH_FILES=(') : [entry],
  )
  assert.ok(files.includes('scripts/gemini-maintenance.py') && files.includes(PAYLOAD), files.join(' '))
  for (const file of files) assert.match(file, /^[\w./-]+$/, `无法识别 install.sh 清单里的 ${file}`)
  return files.sort()
}

// payload.json changes with almost every release; the host bundle reads only these fields.
function hostPins(raw) {
  const payload = JSON.parse(raw)
  const egress = payload.files.filter((f) => f.path === 'bin/kin-egress' && f.asset === 'kin-egress')
  assert.equal(egress.length, 1, 'payload.json 应当只有一条 kin-egress')
  return JSON.stringify([
    egress[0].size,
    egress[0].sha256,
    payload.geminiDefaultLinuxAmd64 ?? null,
    payload.geminiPublicKeyPin ?? null,
  ])
}

function digests(files, read) {
  return Object.fromEntries(
    files.map((file) => {
      const raw = read(file)
      const content = file === PAYLOAD ? hostPins(raw) : raw
      return [file, createHash('sha256').update(content).digest('hex')]
    }),
  )
}

const git = (...args) => spawnSync('git', ['-C', root, ...args], { maxBuffer: 64 * 1024 * 1024 })
const parts = (version) => version.split('.').map(Number)
const compare = (a, b) => {
  const [x, y] = [parts(a), parts(b)]
  return x[0] - y[0] || x[1] - y[1] || x[2] - y[2]
}

function nextBundleVersion(version, tags) {
  const [major, minor, patch] = parts(version)
  const prefix = `v${major}.${minor}.`
  const released = tags.filter((tag) => tag.startsWith(prefix) && /^v\d+\.\d+\.\d+$/.test(tag))
  const newest = released.reduce((max, tag) => Math.max(max, Number(tag.slice(prefix.length))), patch)
  return `${major}.${minor}.${newest + 1}`
}

test('the next bundle follows the latest stable patch even when dev lags main', () => {
  assert.equal(nextBundleVersion('2.0.9', ['v2.0.10', 'v2.0.11-rc.1', 'v2.1.0']), '2.0.11')
  assert.equal(nextBundleVersion('2.0.11', ['v2.0.10']), '2.0.12')
  assert.equal(nextBundleVersion('2.0.9', []), '2.0.10')
})

test('a changed Gemini host bundle comes with a decision on its two versions', (t) => {
  const rust = fs.readFileSync(path.join(root, RUST), 'utf8')
  const constant = (name) => {
    const found = rust.match(new RegExp(`^(?:pub\\(super\\) )?const ${name}: &str = "(\\d+\\.\\d+\\.\\d+)";$`, 'm'))
    assert.ok(found, `${RUST} 里找不到 ${name}`)
    return found[1]
  }
  const minimum = constant('MIN_HOST_BUNDLE_VERSION')
  const latest = constant('LATEST_HOST_BUNDLE_CHANGE')
  const files = bundledFiles()
  const current = digests(files, (file) => fs.readFileSync(path.join(root, file)))
  const expected = `${HOW_TO_FIX}${JSON.stringify(current, null, 2)}`

  assert.deepEqual(current, RECORDED.digests, expected)
  assert.equal(RECORDED.latestChange, latest, `RECORDED.latestChange 与 LATEST_HOST_BUNDLE_CHANGE 不一致。${expected}`)

  assert.ok(compare(minimum, latest) <= 0, '最低可用版本不能高于最新变更版本')
  // A version nobody can install yet would refuse every host after the next release.
  const version = fs.readFileSync(path.join(root, 'VERSION'), 'utf8').trim()
  const tags = git('tag', '--list', 'v*')
  const next = nextBundleVersion(version, tags.status === 0 ? tags.stdout.toString().split('\n') : [])
  assert.ok(compare(latest, next) <= 0, `LATEST_HOST_BUNDLE_CHANGE ${latest} 超过了下一个发行版本 ${next}`)

  // Once that release exists it must hold exactly this content; otherwise only the digests were
  // updated, or the change missed the release it was meant for. CI fetches the tags.
  const tag = `v${latest}`
  if (git('rev-parse', '--verify', '--quiet', `refs/tags/${tag}`).status !== 0) {
    t.diagnostic(`没有 ${tag} 标签，跳过与已发布内容的比对`)
    return
  }
  const released = digests(files, (file) => {
    const shown = git('show', `${tag}:${file}`)
    return shown.status === 0 ? shown.stdout : Buffer.from('missing')
  })
  assert.deepEqual(current, released, `内容与已发布的 ${tag} 不同，LATEST_HOST_BUNDLE_CHANGE 需要提高。${expected}`)
})
