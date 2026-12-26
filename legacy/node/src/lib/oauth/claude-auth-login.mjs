import fs from 'node:fs'
import path from 'node:path'
import { inspectContainer } from '../vm/vm-runtime.mjs'
import { execCapture, inspectContainerOrNull } from '../cluster/docker-remote.mjs'
import { pushCragSlot } from '../cluster/remote-slot-files.mjs'
import { guestCragArch } from '../vm/crag-target.mjs'
import { isCustomOsSlot, resolveHostSharedStoreDir, validateReadOnlyNoFollowPath } from '../vm/custom-os-runtime.mjs'
import { resolveActiveCragClaude } from '../vm/slot-engine.mjs'
import { slotExecCmd, slotExecContainer } from '../vm/slot-exec.mjs'
import { slotHost } from '../vm/slot-host.mjs'
import { withVmLock } from '../vm/vm-file.mjs'
import { flattenOauthIdentity } from './oauth-identity.mjs'
import {
  cragSlotArch,
  cragV2PackageRoot,
  ensureStagedAuthCragV2,
  installedCragV2Root,
  resolveSharedStoreCragCurrentDir,
  verifyCragV2Tree,
} from '../vm/wrap-cli-runtime.mjs'

export const AUTH_LOGIN_SOURCE = 'claude-auth-login'
export const AUTH_LOGIN_FLAVOR = 'claude_code'

const SHARED_CURRENT_TARGET_RE = /^versions\/(\d+\.\d+\.\d+(?:-[A-Za-z0-9.]+)?)\/claude$/

function fail(code, message, reason = '') {
  return Object.assign(new Error(message), { code, ...(reason ? { reason } : {}) })
}

function usesCustomOsSharedStore(vm, opts = null) {
  if (slotHost(vm).bakedKernel) return false
  return isCustomOsSlot(vm, opts)
}

function verifyElf64ArchFast(filePath, expectedArch) {
  let fd
  try {
    const flags = fs.constants.O_RDONLY | (fs.constants.O_NOFOLLOW || 0)
    fd = fs.openSync(filePath, flags)
    const head = Buffer.alloc(64)
    const read = fs.readSync(fd, head, 0, 64, 0)
    if (
      read < 64 ||
      head.readUInt32BE(0) !== 0x7f454c46 ||
      head[4] !== 2 ||
      head[5] !== 1 ||
      head[6] !== 1 ||
      ![2, 3].includes(head.readUInt16LE(16))
    ) {
      return {
        ok: false,
        code: 'shared_store_elf_invalid',
        error: `只读共享 store Claude 不是有效的 Linux ELF64 可执行文件: ${filePath}`,
      }
    }
    if (expectedArch === 'amd64' || expectedArch === 'arm64') {
      const expectedMachine = expectedArch === 'arm64' ? 183 : 62
      if (head.readUInt16LE(18) !== expectedMachine) {
        return {
          ok: false,
          code: 'shared_store_arch_mismatch',
          error: `只读共享 store Claude 架构与槽位 ${expectedArch} 不匹配: ${filePath}`,
        }
      }
    }
    return { ok: true }
  } catch (err) {
    return {
      ok: false,
      code: err?.code === 'ELOOP' ? 'shared_store_symlink_rejected' : 'shared_store_open_failed',
      error: `无法打开只读共享 store Claude: ${err?.message || err}`,
    }
  } finally {
    if (fd != null) fs.closeSync(fd)
  }
}

function isUnbundledCragManifest(dir) {
  try {
    const manifest = JSON.parse(fs.readFileSync(path.join(dir, 'manifest.json'), 'utf8'))
    return manifest?.officialClaude?.bundled === false
  } catch {
    return false
  }
}

function resolveSharedCragTreeDir(projectRoot, vm, storeRoot, slotArch) {
  const installed = installedCragV2Root(projectRoot, vm)
  if (installed && fs.existsSync(path.join(installed, 'manifest.json'))) return installed
  const storeCurrent = resolveSharedStoreCragCurrentDir(storeRoot)
  if (storeCurrent && fs.existsSync(path.join(storeCurrent, 'manifest.json'))) return storeCurrent
  const legacyStoreCrag = path.join(storeRoot, 'crag')
  if (fs.existsSync(path.join(legacyStoreCrag, 'manifest.json'))) return legacyStoreCrag
  try {
    const packaged = cragV2PackageRoot(projectRoot, slotArch)
    if (packaged && isUnbundledCragManifest(packaged)) return packaged
  } catch {}
  return ''
}

function verifySharedStoreAuthClaude(projectRoot, vm, opts = null) {
  const storeRoot = resolveHostSharedStoreDir(projectRoot, opts)
  if (!storeRoot) {
    throw fail('shared_store_missing', 'custom-os 模式缺少只读共享 store 根目录配置')
  }
  const claudeDir = path.join(storeRoot, 'claude')
  const versionsDir = path.join(claudeDir, 'versions')
  const currentLink = path.join(claudeDir, 'current')

  let linkStat
  try {
    linkStat = fs.lstatSync(currentLink)
  } catch {
    throw fail('shared_store_claude_missing', `只读共享 store 缺少 ${currentLink}`)
  }
  if (!linkStat.isSymbolicLink()) {
    throw fail('shared_store_current_invalid', '只读共享 store claude/current 必须是相对符号链接')
  }
  const rawTarget = fs.readlinkSync(currentLink).replaceAll('\\', '/')
  const match = SHARED_CURRENT_TARGET_RE.exec(rawTarget)
  if (!match) {
    throw fail('shared_store_current_invalid', `只读共享 store claude/current 目标非法: ${rawTarget}`)
  }

  const requireReadOnly = opts?.requireReadOnlyExternal ?? process.platform !== 'win32'
  const resolvedBin = path.join(versionsDir, match[1], 'claude')
  const pathCheck = validateReadOnlyNoFollowPath(resolvedBin, versionsDir, {
    requireExecutable: true,
    requireNotWritable: requireReadOnly,
  })
  if (!pathCheck.ok) throw fail(pathCheck.code, pathCheck.error)

  const slotArch = cragSlotArch(projectRoot, vm)
  const elfCheck = verifyElf64ArchFast(pathCheck.path, slotArch)
  if (!elfCheck.ok) throw fail(elfCheck.code, elfCheck.error)

  const cragTree = resolveSharedCragTreeDir(projectRoot, vm, storeRoot, slotArch)
  if (cragTree) {
    const verified = verifyCragV2Tree(cragTree, {
      arch: slotArch,
      allowPreviousClaude: true,
      allowUnbundledStore: true,
      sharedClaudeStoreRoot: storeRoot,
      requireReadOnlyExternal: requireReadOnly,
    })
    if (!verified.ok) throw fail(verified.code, verified.error)
  }

  return { storeRoot, version: match[1], binaryPath: pathCheck.path }
}

/** Login and operations select the same native CLI, never a PATH alias. */
export function resolveAuthLoginClaude(vm, opts = null) {
  const host = slotHost(vm)
  return resolveActiveCragClaude(opts?.projectRoot || '', vm, {
    ...(opts && typeof opts === 'object' ? opts : {}),
    bakedKernel: host.bakedKernel,
  }).bin
}

/** Stage a complete package without selecting CRAG as the slot's inference engine. */
export function stageBundledAuthClaude(projectRoot, vm, opts = null) {
  if (slotHost(vm).bakedKernel) return
  if (usesCustomOsSharedStore(vm, opts)) {
    verifySharedStoreAuthClaude(projectRoot, vm, opts)
    return
  }
  const staged = ensureStagedAuthCragV2(projectRoot, vm, opts && typeof opts === 'object' ? opts : {})
  if (!staged.ok) throw fail(staged.code, staged.error, staged.reason)
}

export async function assertAuthLoginReady(
  projectRoot,
  vm,
  { inspect = inspectContainer, cliExists = null, pushRemoteCrag = pushCragSlot, ...storeOpts } = {},
) {
  const host = slotHost(vm)
  const container = slotExecContainer(vm)
  let running
  if (host.bakedKernel) {
    const info = await inspectContainerOrNull(host.dockerApi(), container)
    running = info?.State?.Running === true && info.State.Restarting !== true
  } else {
    running = inspect(container)?.running
  }
  if (!running) throw fail('container_not_ready', '虚拟机尚未运行，请先启动再打开终端')

  const lockKey = projectRoot && vm?.id ? path.join(projectRoot, 'vms', `${vm.id}.json`) : null
  if (lockKey) {
    await withVmLock(lockKey, () => stageBundledAuthClaude(projectRoot, vm, storeOpts))
  } else {
    stageBundledAuthClaude(projectRoot, vm, storeOpts)
  }
  const bin = resolveAuthLoginClaude(vm, { ...storeOpts, projectRoot })
  const checkPresent = async () => {
    const { Cmd, User } = slotExecCmd(vm, ['sh', '-c', 'test -f "$1" && test -x "$1"', 'auth-cli', bin], {
      user: host.execUser(vm),
    })
    return cliExists
      ? await cliExists(bin, vm)
      : (await execCapture(host.dockerApi(), container, Cmd, { user: User, timeoutMs: 30_000 })).exitCode === 0
  }
  let present = await checkPresent()
  let missing = null
  if (!present && host.bakedKernel && !host.native && projectRoot && typeof pushRemoteCrag === 'function') {
    const refreshRemote = async () => {
      if (await checkPresent()) return { present: true }
      // The node is the only place this binary can come from, so the push outcome is the diagnosis.
      let outcome
      try {
        const pushed = await pushRemoteCrag(vm, projectRoot, null, { required: false })
        outcome = pushed?.skipped === 'missing' ? missingPackageOutcome(vm) : null
      } catch (error) {
        outcome = pushFailedOutcome(error)
      }
      if (await checkPresent()) return { present: true }
      return { present: false, missing: outcome || stillMissingOutcome(bin) }
    }
    ;({ present, missing = null } = lockKey ? await withVmLock(lockKey, refreshRemote) : await refreshRemote())
  }
  if (!present) {
    const base = 'CRAG 包内原生 Claude Code 不存在或不可执行'
    if (!missing) throw fail('claude_cli_missing', `${base}，请先同步客户端`)
    throw fail('claude_cli_missing', `${base}：${missing.detail}`, missing.reason)
  }
  return bin
}

const PUSH_ERROR_DETAIL_MAX = 200

/** One line, bounded: node SSH/SFTP errors can be multi-line and are shown verbatim in the terminal. */
function pushErrorDetail(error) {
  const text = String(error?.message || error || 'unknown error')
    .replace(/\s+/g, ' ')
    .trim()
  const clipped = text.length > PUSH_ERROR_DETAIL_MAX ? `${text.slice(0, PUSH_ERROR_DETAIL_MAX)}…` : text
  const code = typeof error?.code === 'string' && /^[A-Za-z0-9_.-]{1,64}$/.test(error.code) ? error.code : ''
  return code ? `${code}: ${clipped}` : clipped
}

function pushFailedOutcome(error) {
  return {
    reason: 'remote_push_failed',
    detail: `自动同步到节点失败（${pushErrorDetail(error)}），请检查节点 SSH 连通与磁盘空间后重试`,
  }
}

function missingPackageOutcome(vm) {
  const arch = guestCragArch(vm, { remote: true })
  return {
    reason: 'crag_package_missing_for_arch',
    detail: `控制面没有 ${arch} 架构的 CRAG v2 包，无法同步到该节点，请先安装对应架构的 CRAG 包`,
  }
}

function stillMissingOutcome(bin) {
  return {
    reason: 'remote_cli_still_missing',
    detail: `已同步 CRAG 包，但槽位内仍找不到 ${bin}，请检查节点 slot-bin 挂载后重试`,
  }
}

export function nativeLoginLaunch(bin, configDir) {
  return {
    // A private config directory prevents failed or cancelled login from overwriting the active grant.
    cmd: [
      '/bin/sh',
      '-c',
      // User-paced: no wall clock on the login itself. The panel's 180 s commit
      // deadline covers the credential write, and closing the terminal ends it.
      'umask 077; mkdir -- "$CLAUDE_CONFIG_DIR" || exit; ' + '"$1" auth login && : > "$CLAUDE_CONFIG_DIR/complete"',
      'auth-login',
      bin,
    ],
    env: [
      `CLAUDE_CONFIG_DIR=${configDir}`,
      'KIN_AUTH_LOGIN=1',
      'BROWSER=true',
      'CLAUDE_CODE_FULL_SIGN_IN_LINK=1',
      'CLAUDE_CODE_USE_BEDROCK=0',
      'CLAUDE_CODE_USE_VERTEX=0',
      'CLAUDE_CODE_USE_FOUNDRY=0',
      'ANTHROPIC_BASE_URL=',
      'ANTHROPIC_API_KEY=',
      'ANTHROPIC_AUTH_TOKEN=',
      'CLAUDE_CODE_OAUTH_TOKEN=',
      'CLAUDE_CODE_OAUTH_REFRESH_TOKEN=',
    ],
  }
}

export async function readNativeLoginOauth(run, configDir) {
  const result = await run([
    '/bin/sh',
    '-c',
    'read_json() { [ -f "$1" ] && dd if="$1" iflag=nofollow,nonblock bs=65537 count=1 status=none; }; ' +
      '[ ! -L "$1" ] && [ -f "$1/complete" ] && read_json "$1/.credentials.json" || exit 1; ' +
      'printf "\\n\\036\\n"; if [ -f "$1/.claude.json" ]; then read_json "$1/.claude.json"; fi',
    'native-oauth-result',
    configDir,
  ])
  let doc
  let profile
  if (result.exitCode === 0) {
    const [credential, settings] = result.stdout.split('\x1e')
    try {
      doc = JSON.parse(credential)
      profile = settings?.trim() ? JSON.parse(settings)?.oauthAccount : null
    } catch {
      throw fail('auth_login_incomplete', '无法读取原生 Claude Code 写入的授权凭证')
    }
  }
  return officialLoginCredentialToOauth(doc, profile)
}

/** Full OAuth written by official login, not an inference-only setup token. */
export function officialLoginCredentialToOauth(doc, profile) {
  const oauth = doc?.claudeAiOauth ?? doc ?? {}
  const access = String(oauth.accessToken || oauth.access_token || '').trim()
  const refresh = String(oauth.refreshToken || oauth.refresh_token || '').trim()
  if (!access || !refresh) throw fail('auth_login_incomplete', '官方登录未写入完整 OAuth 凭证')
  const scopes = Array.isArray(oauth.scopes)
    ? oauth.scopes
    : String(oauth.scope || '')
        .trim()
        .split(/\s+/)
  if (!scopes.includes('user:profile') || !scopes.includes('user:inference')) {
    throw fail('auth_login_scope', '官方登录没有拿到完整 OAuth 权限')
  }
  const expiresAt = Number(oauth.expiresAt || oauth.expires_at || 0)
  const expiryMs = expiresAt < 10_000_000_000 ? expiresAt * 1000 : expiresAt
  if (!Number.isFinite(expiryMs) || expiryMs <= Date.now()) {
    throw fail('auth_login_expired', '官方登录未写入有效期内的 OAuth 凭证')
  }
  const identity = flattenOauthIdentity({
    ...oauth,
    email: profile?.emailAddress || oauth.email || oauth.emailAddress || oauth.email_address,
    account_uuid: profile?.accountUuid || oauth.accountUuid || oauth.account_uuid,
    org_uuid: profile?.organizationUuid || oauth.orgUuid || oauth.org_uuid,
    subscription_type: oauth.subscriptionType || oauth.subscription_type,
    rate_limit_tier: oauth.rateLimitTier || oauth.rate_limit_tier,
  })
  return {
    access_token: access,
    refresh_token: refresh,
    token_type: 'Bearer',
    expires_at: Math.floor(expiryMs / 1000),
    scope: scopes.join(' '),
    ...identity,
    type: 'oauth',
    mode: 'oauth',
    source: AUTH_LOGIN_SOURCE,
    flavor: AUTH_LOGIN_FLAVOR,
  }
}
