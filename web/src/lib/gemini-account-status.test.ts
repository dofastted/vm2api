import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import { geminiSlot } from '@/features/vm/gemini-slot'
import {
  DEFAULT_GEMINI_TEST_PROMPT,
  defaultGeminiTestModel,
  geminiAccountStatus,
  geminiAuthorizationLabel,
  geminiEligibilityNotice,
  geminiGoogleAccountBadge,
  geminiHostBlocker,
  geminiInferenceErrorAction,
  geminiInferenceErrorLabel,
  geminiInferenceLabel,
  geminiModelAvailability,
  geminiQuotaLabel,
  geminiUnschedulableLabel,
  groupGeminiModels,
  isGeminiQuotaUnprobeable,
} from './gemini-account-status'
import {
  accountStatus,
  accountUsable,
  credentialStatus,
  fleetCounts,
  poolStatus,
  vmCredDead,
} from './vm-status'

type Environment = NonNullable<Vm['gemini']>
type Inference = NonNullable<Environment['last_inference']>

const candidate: Environment = {
  id: 'gemini-01',
  account_health: { status: 'available' },
  availability_state: 'available',
  schedulable: true,
  schedule_state: 'on',
  name: 'Gemini',
  proxy_id: 'proxy-01',
  auth_state: 'authorized',
  auth_method: 'oauth',
  runtime_ready: false,
  billing_ready: false,
  proxy_ready: true,
  kernel_version: '0.3.0',
  created_at: null,
  updated_at: null,
  models_discovered: true,
  models: ['gemini-2.5-pro'],
  account: null,
}

function evidence(
  state: Inference['state'],
  error_code: string | null = null
): Inference {
  return {
    state,
    model: candidate.models[0],
    started_at: '2026-11-22T09:00:00Z',
    finished_at: state === 'running' ? null : '2026-11-22T09:00:05Z',
    error_code,
  }
}

function slot(gemini: Environment): Vm {
  return {
    id: gemini.id,
    gemini,
    has_token: gemini.auth_state === 'authorized',
  }
}

describe('Gemini account presentation', () => {
  it('separates credential provenance from model discovery and host verification', () => {
    const imported: Environment = {
      ...candidate,
      oauth_imported: true,
      availability_state: 'unavailable',
      account_health: { status: 'initializing' },
      unschedulable_reason: 'oauth_imported',
    }
    const apiKey: Environment = { ...candidate, auth_method: 'api_key' }
    expect(geminiAuthorizationLabel(imported)).toBe('已导入 OAuth 凭证')
    expect(geminiAuthorizationLabel(candidate)).toBe('已完成官方 Google 授权')
    expect(geminiAuthorizationLabel(apiKey)).toBe('已停用，请改用 API 渠道')
    expect(
      geminiAccountStatus({
        ...apiKey,
        operator_disabled: true,
        unschedulable_reason: 'api_key_retired',
      })
    ).toMatchObject({
      blocker: '已停用，请改用 API 渠道',
      tone: { cls: 'off', text: '已停用，请改用 API 渠道' },
    })
    expect(geminiAccountStatus(imported)).toMatchObject({
      blocker: 'oauth_imported',
      group: 'unavailable',
      modelsLabel: '已发现 1 个模型',
    })
    expect(vmCredDead(slot(imported))).toBe(false)
    for (const environment of [candidate]) {
      expect(geminiAccountStatus(environment)).toMatchObject({
        blocker: null,
        group: 'available',
        tone: { cls: 'ok', text: '可用' },
        modelsLabel: '已发现 1 个模型',
      })
      expect(geminiInferenceLabel(environment)).toBe('尚无测试或推理记录')
      expect(accountUsable(slot(environment))).toBe(false)
    }
  })

  it('projects model health independently of the runtime and operator switch', () => {
    const environment = {
      ...candidate,
      availability_state: 'unavailable' as const,
      schedulable: false,
      schedule_state: 'unschedulable' as const,
      runtime_ready: true,
    }
    for (const [status, text] of [
      ['initializing', '初始化中'],
      ['restricted', '受限'],
      ['reauth_required', '需重新登录'],
    ] as const) {
      const vm = geminiSlot({ ...environment, account_health: { status } })
      expect(vm.schedulable).toBe(false)
      expect(vm.status).toBe('running')
      expect(poolStatus(vm).text).toBe(text)
    }
    expect(
      geminiAccountStatus({ ...environment, operator_disabled: true }).tone.text
    ).toBe('调度关')
    expect(
      geminiInferenceErrorLabel('gemini_inference_failed', 'PERMISSION_DENIED')
    ).not.toContain('地区')
  })

  it('shows the Chinese label for a reauth reason code and keeps unknown codes raw', () => {
    const status = geminiAccountStatus({
      ...candidate,
      availability_state: 'unavailable',
      unschedulable_reason: 'gemini_oauth_required',
      account_health: { status: 'reauth_required', reason: 'NEW_CODE' },
    })
    expect(status.tone.text).toBe('需重新登录')
    expect(status.blocker).toBe('Google 登录状态无效，需要重新授权')
    expect(status.restrictReason).toBe('NEW_CODE')
  })

  it('shows known host blockers without treating them as credential failures', () => {
    expect(
      geminiHostBlocker(candidate, {
        available: true,
        payload_state: 'install_on_create',
      })
    ).toBe('宿主尚未安装签名载荷')
    expect(
      geminiHostBlocker(candidate, {
        available: true,
        payload_state: 'awaiting_redemption',
      })
    ).toBe('请先兑换 CRAGGemini 内核')
    expect(
      geminiHostBlocker(
        candidate,
        { available: true, payload_state: 'invalid' },
        '载荷校验失败'
      )
    ).toBe('载荷校验失败')
    const inventory = {
      available: true,
      payload_state: 'installed',
      oauth_runtime_issue: 'gemini_egress_unavailable',
    }
    const hostBlocker = geminiHostBlocker(candidate, inventory)
    expect(
      geminiAccountStatus(
        { ...candidate, availability_state: 'unavailable' },
        hostBlocker
      )
    ).toMatchObject({
      blocker: '宿主缺少可用的 kin-egress',
      group: 'unavailable',
    })
    expect(geminiHostBlocker({ auth_method: 'api_key' }, inventory)).toBeNull()
    const blocked = { ...slot(candidate), unschedulable_text: hostBlocker }
    expect(vmCredDead(blocked)).toBe(false)
    expect(credentialStatus(blocked).text).toBe('已完成官方 Google 授权')
    expect(
      geminiHostBlocker(candidate, {
        available: true,
        payload_state: 'installed',
        oauth_runtime_issue: 'gemini_sandbox_apparmor_restricted',
      })
    ).toBe('宿主 AppArmor 限制了 Gemini 沙箱')
    expect(
      geminiHostBlocker(candidate, {
        available: true,
        payload_state: 'installed',
        oauth_runtime_issue: 'gemini_sandbox_unavailable',
      })
    ).toBe('宿主非特权沙箱（bwrap）不可用')
    expect(
      geminiInferenceErrorLabel('gemini_sandbox_apparmor_restricted')
    ).toBe('宿主 AppArmor 限制了 Gemini 沙箱')
    expect(
      geminiInferenceErrorAction('gemini_sandbox_apparmor_restricted')
    ).toContain('prepare-gemini')
    expect(geminiInferenceErrorLabel('gemini_sandbox_unavailable')).toBe(
      '宿主非特权沙箱不可用'
    )
    expect(geminiInferenceErrorAction('gemini_sandbox_unavailable')).toContain(
      'bubblewrap'
    )
    expect(
      geminiHostBlocker(candidate, {
        available: true,
        payload_state: 'installed',
        oauth_runtime_issue: 'gemini_crag_host_dir_permission_denied',
      })
    ).toBe('宿主沙箱无权访问 CRAGGemini 公共授权目录')
    expect(
      geminiInferenceErrorLabel('gemini_crag_host_dir_permission_denied')
    ).toBe('宿主沙箱无权访问 CRAGGemini 公共授权目录')
    expect(
      geminiInferenceErrorAction('gemini_crag_host_dir_permission_denied')
    ).toContain('0700')
    expect(geminiInferenceErrorLabel('gemini_crag_host_dir_missing')).toBe(
      '宿主 CRAGGemini 公共授权目录缺失'
    )
  })

  it('keeps the persisted model result when host inference expires', () => {
    const account_health = {
      status: 'available' as const,
      last_test: {
        model: 'gemini-flash',
        observed_at_ms: 75000,
        http_status: 200,
      },
    }
    for (const last_inference of [evidence('failed'), null]) {
      const environment = { ...candidate, account_health, last_inference }
      expect(geminiAccountStatus(environment)).toMatchObject({
        tone: { text: '可用' },
        lastInference: { state: 'completed', model: 'gemini-flash' },
      })
      expect(geminiInferenceLabel(environment)).toBe('最近连通测试通过')
    }
  })

  it('does not mistake a failed host request for an invalidated credential', () => {
    const failed = slot({
      ...candidate,
      last_inference: evidence('failed', 'gemini_api_key_invalid'),
    })
    expect(credentialStatus(failed)).toMatchObject({
      cls: 'none',
      text: '已完成官方 Google 授权',
    })
    expect(accountStatus(failed)).toMatchObject({
      cls: 'ok',
      text: '可用',
    })
    expect(vmCredDead(failed)).toBe(false)
    expect(
      vmCredDead(
        slot({ ...candidate, account_health: { status: 'reauth_required' } })
      )
    ).toBe(true)
    expect(geminiInferenceErrorLabel('gemini_location_unsupported')).toBe(
      'Google 403：地区不受支持或账号受限'
    )
    expect(
      geminiInferenceErrorLabel('gemini_account_verification_required')
    ).toBe('Google 账号需完成身份验证')
    expect(geminiInferenceErrorLabel('gemini_account_ineligible')).toBe(
      'Google 账号不符合资格或可能已停用'
    )
    expect(geminiInferenceErrorLabel('license_required')).toBe(
      '未绑定 CRAGGemini 订阅授权名额'
    )
    expect(geminiInferenceErrorLabel('gemini_native_worker_unavailable')).toBe(
      'CRAGGemini 常驻内核未就绪'
    )
    expect(geminiInferenceErrorLabel('gemini_authorization_unavailable')).toBe(
      'Google 授权服务暂不可用'
    )
    expect(geminiInferenceErrorLabel('gemini_native_tty_unavailable')).toBe(
      '宿主机虚拟终端资源不足'
    )
    expect(geminiInferenceErrorLabel('gemini_native_bridge_timeout')).toBe(
      'CRAGGemini 通道握手超时'
    )
    expect(geminiInferenceErrorLabel('gemini_inference_start_failed')).toBe(
      '本地运行进程启动失败'
    )
    expect(geminiInferenceErrorLabel('gemini_host_unavailable')).toBe(
      'Gemini 宿主服务暂不可用'
    )
    expect(geminiInferenceErrorLabel('gemini_host_protocol_error')).toBe(
      'Gemini 宿主服务协议不兼容'
    )
    expect(geminiInferenceErrorLabel('gemini_terminal_unavailable')).toBe(
      '宿主机终端服务不可用'
    )
    expect(geminiInferenceErrorLabel('gemini_host_socket_missing')).toBe(
      '找不到 Gemini 控制 socket'
    )
    expect(geminiUnschedulableLabel('env_not_ready')).toBe(
      '宿主环境未就绪 · 已暂停调度'
    )
    expect(geminiUnschedulableLabel('quota_restricted')).toBe(
      '配额受限 · 已暂停调度'
    )
    expect(geminiUnschedulableLabel('client_unsupported')).toBe(
      '客户端版本不受支持 · 已暂停调度'
    )
    expect(geminiUnschedulableLabel('error')).toBe('账号检查失败 · 已暂停调度')
    expect(geminiUnschedulableLabel('partial')).toBe(
      '账号信息不完整 · 已暂停调度'
    )
    expect(geminiInferenceErrorLabel('gemini_inference_failed')).toBe(
      '上游请求失败'
    )
    expect(geminiInferenceErrorLabel('gemini_upstream_unavailable')).toBe(
      'Google 上游暂时不可用（503）'
    )
    expect(geminiInferenceErrorLabel('gemini_pool_overloaded')).toBe(
      'Google 号池暂无可用账号（429）'
    )
    expect(geminiInferenceErrorLabel('raw upstream failure or secret')).toBe(
      '未知原因'
    )
    expect(geminiInferenceErrorLabel(null)).toBe('未知原因')

    // A legacy error cannot override the current test verdict.
    const parked502 = geminiSlot({
      ...candidate,
      unschedulable: {
        reason: 'upstream_502',
        detail: '502 bad gateway',
        at: '2026-11-26T12:00:00Z',
        upstream_status: 502,
      },
    })
    expect(parked502.schedule_state).toBe('on')
    expect(parked502.unschedulable_reason).toBeUndefined()
  })

  it('uses only current inventory evidence after a rebind or restart', () => {
    const verified = slot({
      ...candidate,
      last_inference: evidence('completed'),
    })
    const rebound: Environment = {
      ...candidate,
      proxy_id: 'proxy-02',
      availability_state: 'unavailable',
      account_health: { status: 'initializing' },
      last_inference: null,
    }
    expect(poolStatus(verified)).toMatchObject({ cls: 'ok', text: '可用' })
    expect(poolStatus(slot(rebound))).toMatchObject({
      cls: 'none',
      text: '初始化中',
    })
    expect(geminiInferenceLabel(rebound)).toBe('尚无测试或推理记录')
    expect(accountUsable(verified)).toBe(false)
    const claude: Vm = { id: 'vm-01', has_token: true }
    const codex: Vm = { id: 'vm-02', platform: 'openai', has_token: true }
    expect(fleetCounts([claude, codex, verified, slot(rebound)])).toEqual({
      all: 4,
      available: 3,
      unavailable: 1,
    })
    expect([claude, codex].map(accountUsable)).toEqual([true, true])
  })

  it('defaults test prompt to hello and selects Gemini 4 neon when available', () => {
    expect(DEFAULT_GEMINI_TEST_PROMPT).toBe('hello')
    expect(
      defaultGeminiTestModel([
        'gemini-3-flash',
        'gemini-4-neon-high',
        'gemini-3.8-flash-high',
      ])
    ).toBe('gemini-4-neon')
    expect(
      defaultGeminiTestModel([
        'gemini-4-neon-high',
        'gemini-4-neon',
        'gemini-3-flash',
      ])
    ).toBe('gemini-4-neon')
    expect(
      defaultGeminiTestModel(['gemini-3-flash', 'gemini-4-neon-medium'])
    ).toBe('gemini-4-neon')
    expect(
      defaultGeminiTestModel([
        'gemini-4-neon-disabled',
        'tab_flash_lite_preview',
        'gemini-3.8-flash-medium',
      ])
    ).toBe('gemini-3.8-flash')
    expect(
      defaultGeminiTestModel([
        'gemini-4-neon-disabled',
        'gemini-4-hydrogen-tiered-high',
        'gemini-4-hydrogen-high',
      ])
    ).toBe('gemini-4-hydrogen')
    expect(
      defaultGeminiTestModel([
        'gemini-3.8-flash-medium',
        'gemini-helium-high',
        'gemini-4-hydrogen-high',
      ])
    ).toBe('gemini-helium')
    expect(defaultGeminiTestModel(['gemini-3-flash', 'gemini-2.5-pro'])).toBe(
      'gemini-3-flash'
    )
    expect(defaultGeminiTestModel([])).toBe('')
  })

  it('provides actionable remediation copy for upstream errors and validates Google verification links', () => {
    expect(
      geminiInferenceErrorAction('gemini_account_verification_required')
    ).toContain('验证链接')
    expect(geminiInferenceErrorAction('gemini_location_unsupported')).toContain(
      '实际对话'
    )
    expect(geminiInferenceErrorAction('gemini_location_unsupported')).toContain(
      '代理'
    )
    expect(geminiInferenceErrorAction('gemini_account_ineligible')).toContain(
      'TOS_VIOLATION'
    )
    expect(geminiInferenceErrorAction('gemini_account_ineligible')).toContain(
      '申诉'
    )
    expect(geminiInferenceErrorAction('gemini_quota_exhausted')).toContain(
      '配额'
    )
    expect(geminiInferenceErrorAction('gemini_oauth_required')).toContain(
      '重新完成官方 Google 授权'
    )
    // #4392: AGY "not logged in" maps here even when the RT refresh succeeded,
    // so the copy must not claim the grant was revoked.
    expect(geminiInferenceErrorAction('gemini_oauth_required')).not.toContain(
      'invalid_grant'
    )
    expect(geminiInferenceErrorAction('gemini_oauth_required')).toContain(
      'unified'
    )
    expect(geminiInferenceErrorLabel('gemini_oauth_required')).not.toContain(
      'invalid_grant'
    )
    expect(geminiInferenceErrorAction('gemini_proxy_error')).toContain('SOCKS5')
    expect(geminiInferenceErrorAction('gemini_inference_failed')).toContain(
      '测试模型'
    )
    expect(geminiInferenceErrorAction('gemini_inference_failed')).not.toContain(
      '身份验证'
    )
    expect(geminiInferenceErrorAction('gemini_inference_failed')).not.toContain(
      '风控'
    )
    expect(
      geminiInferenceErrorAction('gemini_native_worker_unavailable')
    ).toContain('设置 › Google › 宿主')
    expect(
      geminiInferenceErrorAction('gemini_authorization_unavailable')
    ).toContain('授权进程')
    expect(geminiInferenceErrorAction('license_unconfigured')).toContain(
      '订阅 CRAG'
    )
    expect(geminiInferenceErrorAction('license_unconfigured')).not.toContain(
      '设置 → CRAG 订阅'
    )
    expect(geminiInferenceErrorAction('unknown_raw_code')).toBeNull()

    const validUrl =
      'https://accounts.google.com/v3/signin/continue?plt=abc&sarp=1'
    expect(
      geminiEligibilityNotice({
        status: 'restricted',
        reason: 'VALIDATION_REQUIRED',
        action_url: validUrl,
      })
    ).toMatchObject({
      label: expect.stringContaining('VALIDATION_REQUIRED'),
      validationUrl: validUrl,
    })
    expect(
      geminiEligibilityNotice({
        status: 'restricted',
        reason: 'VALIDATION_REQUIRED',
        action_url: 'https://evil.example/phish',
      })?.validationUrl
    ).toBeNull()
    expect(
      geminiEligibilityNotice({
        status: 'restricted',
        reason: 'UNSUPPORTED_CLIENT',
      })
    ).toMatchObject({
      label: expect.stringContaining('UNSUPPORTED_CLIENT'),
      action: expect.stringContaining('设置 › Google › 宿主'),
      validationUrl: null,
      advisory: false,
    })
    expect(geminiInferenceErrorLabel('gemini_client_unsupported')).toContain(
      'UNSUPPORTED_CLIENT'
    )
    expect(geminiInferenceErrorAction('gemini_client_unsupported')).toContain(
      'UNSUPPORTED_CLIENT'
    )
    expect(geminiEligibilityNotice({ status: 'available' })).toBeNull()
  })

  it('groups Antigravity models into Google Gemini vs anti- prefixed folded Anthropic and ag- prefixed OpenAI', () => {
    const groups = groupGeminiModels(
      [
        'claude-sonnet-4-6-high',
        'claude-sonnet-4-6-low',
        'claude-opus-4-6-thinking',
        'gemini-4-neon',
        'gemini-4-argon',
        'gpt-oss-120b-medium',
      ],
      [
        {
          id: 'claude-sonnet-4-6-high',
          provider: 'anthropic',
          quota_group: '3p',
        },
        {
          id: 'claude-opus-4-6-thinking',
          provider: 'anthropic',
          quota_group: '3p',
        },
        { id: 'gemini-4-neon', provider: 'google', quota_group: 'gemini' },
        {
          id: 'gemini-4-argon',
          provider: 'google',
          quota_group: 'gemini-argon-wtu',
        },
        { id: 'gpt-oss-120b-medium', provider: 'openai', quota_group: '3p' },
      ]
    )
    expect(groups.map((g) => g.provider)).toEqual([
      'google',
      'anthropic',
      'openai',
    ])
    expect(groups[0].models.map((m) => m.publicId)).toEqual([
      'gemini-4-neon',
      'gemini-4-argon',
    ])
    expect(groups[1].models).toEqual([
      {
        rawId: 'claude-sonnet-4-6',
        publicId: 'anti-claude-sonnet-4-6',
        provider: 'anthropic',
        quotaGroup: '3p',
        efforts: ['low', 'high'],
      },
      {
        rawId: 'claude-opus-4-6',
        publicId: 'anti-claude-opus-4-6',
        provider: 'anthropic',
        quotaGroup: '3p',
        efforts: [],
      },
    ])
    expect(groups[2].models[0]).toMatchObject({
      rawId: 'gpt-oss-120b-medium',
      publicId: 'ag-gpt-oss-120b-medium',
      quotaGroup: '3p',
    })
  })
})

describe('gemini_native_config_invalid status copy', () => {
  it('renders dedicated label and alignment action', () => {
    expect(geminiInferenceErrorLabel('gemini_native_config_invalid')).toBe(
      'CRAGGemini 配置校验未通过'
    )
    expect(
      geminiInferenceErrorAction('gemini_native_config_invalid')
    ).toContain('对齐宿主脚本与签名载荷版本')
  })

  it('aligns CRAGGemini license mismatch, sync pending, and invalid guidance with real UI actions', () => {
    expect(geminiInferenceErrorLabel('license_payload_key_mismatch')).toBe(
      'CRAGGemini 许可与当前载荷版本不匹配'
    )
    expect(
      geminiInferenceErrorAction('license_payload_key_mismatch')
    ).toContain('重新绑定 CRAG 授权名额')
    expect(geminiInferenceErrorLabel('gemini_subscription_sync_pending')).toBe(
      'CRAGGemini 宿主订阅同步中'
    )
    expect(
      geminiInferenceErrorAction('gemini_subscription_sync_pending')
    ).toContain('继续同步订阅')
    expect(geminiInferenceErrorAction('license_invalid')).toContain(
      '重新绑定 CRAG 授权名额'
    )
    expect(geminiInferenceErrorAction('license_invalid')).not.toContain(
      '释放后重新绑定'
    )
    expect(
      geminiAccountStatus({
        ...candidate,
        crag_license: {
          product: 'craggemini',
          status: 'invalid',
          valid: false,
          code: 'license_payload_key_mismatch',
        },
        availability_state: 'unavailable',
        unschedulable_reason: 'license_payload_key_mismatch',
      })
    ).toMatchObject({
      group: 'unavailable',
      blocker: 'CRAGGemini 许可与当前载荷版本不匹配',
    })
  })

  it('distinguishes TOS_VIOLATION and suspended accounts with safe Google appeal links', () => {
    expect(
      geminiInferenceErrorLabel('gemini_account_ineligible', 'TOS_VIOLATION')
    ).toContain('违反服务条款')
    expect(
      geminiInferenceErrorAction('gemini_account_ineligible', 'TOS_VIOLATION')
    ).toContain('TOS_VIOLATION')
    expect(geminiInferenceErrorLabel('gemini_account_suspended')).toContain(
      '已停用'
    )
    expect(geminiInferenceErrorAction('gemini_account_suspended')).toContain(
      '申诉'
    )
    expect(geminiInferenceErrorLabel('gemini_auth_failed')).toContain('403')

    const tosNotice = geminiEligibilityNotice({
      status: 'restricted',
      reason: 'TOS_VIOLATION',
      action_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
    })
    expect(tosNotice).toMatchObject({
      label: expect.stringContaining('TOS_VIOLATION'),
      validationUrl: null,
      appealUrl: 'https://forms.gle/hGzM9MEUv2azZsrb9',
      advisory: false,
    })

    const unsafeAppeal = geminiEligibilityNotice({
      status: 'restricted',
      reason: 'TOS_VIOLATION',
      action_url: 'https://evil.example/forms',
    })
    expect(unsafeAppeal?.appealUrl).toBeNull()
  })
})

describe('Gemini quota and business completion evidence', () => {
  const success = () => ({
    model: 'gemini-4-neon-high',
    source: 'business' as const,
    finished_at: new Date(Date.now() - 1000).toISOString(),
    expires_at: new Date(Date.now() + 60000).toISOString(),
    valid: true,
  })
  const quota = (state: 'available' | 'partial' | 'exhausted' | 'unknown') => ({
    state,
    model_count: 2,
    exhausted_models: state === 'partial' ? ['gemini-4-neon-high'] : [],
    unknown_count: 0,
    reset_at: null,
    checked_at: null,
  })
  it('only the model test releases a restriction, including after business success', () => {
    const env: Environment = {
      ...candidate,
      last_business_success: success(),
      account_health: {
        status: 'restricted',
        reason: 'HTTP_429',
        next_probe_at_ms: 1,
      },
      schedulable: false,
      availability_state: 'unavailable',
      restricted: true,
      schedule_state: 'unschedulable',
    }
    expect(geminiAccountStatus(env).tone.text).toBe('受限')
    expect(geminiSlot(env).schedulable).toBe(false)
  })
  it('preserves missing request count as unknown and projects exhausted quota as available + restricted', () => {
    expect(
      geminiSlot({ ...candidate, max_concurrency: 10 }).seats_used
    ).toBeNull()
    expect(
      geminiSlot({
        ...candidate,
        max_concurrency: 10,
        inflight: 0,
        active_slots: 7,
      }).seats_used
    ).toBe(0)
    expect(
      geminiSlot({
        ...candidate,
        max_concurrency: 10,
        inflight: 4,
        active_slots: 0,
      }).seats_used
    ).toBe(4)
    expect(
      geminiSlot({
        ...candidate,
        max_concurrency: 10,
        inflight: -1,
        active_slots: -2,
      }).seats_used
    ).toBeNull()
    const vm = geminiSlot({ ...candidate, quota_status: quota('exhausted') })
    expect(vm.main_pool).toBe('google')
    expect(vm.availability_state).toBe('available')
    expect(vm.restricted).toBe(false)
    expect(vm.schedule_state).toBe('on')
    expect(fleetCounts([vm])).toEqual({ all: 1, available: 1, unavailable: 0 })
  })
})

it('labels account checks separately without inventing inference success', () => {
  const status = geminiAccountStatus({
    ...candidate,
    account: {
      ...candidate.account!,
      state: 'ok',
      checked_at: '2026-11-29T12:00:00Z',
    },
  })
  expect(status.accountCheck).toContain('账号检查：正常')
  expect(status.group).toBe('available')
  expect(status.tone.text).toBe('可用')
})

it('promotes authorized slot with fresh available/partial quota to available and summarizes per-model availability', () => {
  const freshAvailable = geminiAccountStatus({
    ...candidate,
    quota_status: {
      state: 'available',
      snapshot_state: 'fresh',
      model_count: 2,
      unknown_count: 0,
      checked_at: '2026-11-29T12:00:00Z',
      exhausted_models: [],
      reset_at: null,
    },
  })
  expect(freshAvailable.group).toBe('available')
  expect(freshAvailable.restricted).toBe(false)
  expect(freshAvailable.tone).toMatchObject({
    key: 'pool',
    cls: 'ok',
    text: '可用',
  })

  const freshPartial = geminiAccountStatus({
    ...candidate,
    quota_status: {
      state: 'partial',
      snapshot_state: 'fresh',
      model_count: 2,
      unknown_count: 0,
      checked_at: '2026-11-29T12:00:00Z',
      exhausted_models: ['gemini-4-neon'],
      reset_at: '2030-01-01T00:00:00Z',
    },
  })
  expect(freshPartial.group).toBe('available')
  expect(freshPartial.tone.text).toBe('可用')

  expect(
    geminiQuotaLabel({
      ...candidate,
      quota_status: {
        state: 'available',
        snapshot_state: 'stale',
        model_count: 2,
        unknown_count: 0,
        checked_at: '2026-11-29T10:00:00Z',
        exhausted_models: [],
        reset_at: null,
      },
    })
  ).toBe('额度快照已过期，待刷新')

  const avail = geminiModelAvailability(
    {
      models: [
        'gemini-4-neon-high',
        'gemini-4-neon-low',
        'gemini-3-flash',
        'claude-sonnet-4-6-high',
        'claude-opus-4-6-thinking',
      ],
      account: {
        model_catalog: [
          {
            id: 'claude-sonnet-4-6-high',
            provider: 'anthropic',
            quota_group: '3p',
          },
          {
            id: 'claude-opus-4-6-thinking',
            provider: 'anthropic',
            quota_group: '3p',
          },
        ],
        quotas: [
          {
            model: 'gemini-4-neon-high',
            remaining_fraction: 0,
            reset_at: '2030-01-02T00:00:00Z',
          },
          {
            model: 'gemini-3-flash',
            remaining_fraction: 0.75,
            reset_at: '2030-01-02T00:00:00Z',
          },
          {
            model: 'claude-opus-4-6',
            remaining_fraction: 0.5,
            reset_at: '2030-01-02T00:00:00Z',
          },
        ],
      },
      quota_status: {
        exhausted_models: ['gemini-4-neon'],
      },
    },
    Date.parse('2026-11-29T12:00:00Z')
  )
  expect(avail.total).toBe(4)
  expect(avail.availableCount).toBe(3)
  expect(avail.exhaustedCount).toBe(1)
  expect(avail.models.map((m) => m.publicId)).toEqual([
    'gemini-4-neon',
    'gemini-3-flash',
    'anti-claude-sonnet-4-6',
    'anti-claude-opus-4-6',
  ])
  expect(avail.models[0]).toMatchObject({
    exhausted: true,
    available: false,
    remainingFraction: 0,
  })
  expect(avail.models[1]).toMatchObject({
    exhausted: false,
    available: true,
    remainingFraction: 0.75,
  })
  expect(avail.models[3]).toMatchObject({
    exhausted: false,
    available: true,
    remainingFraction: 0.5,
  })
})

it('only displays sanitized links attached to a restricted test result', () => {
  const action_url = 'https://accounts.google.com/signin/continue?sarp=1'
  expect(
    geminiGoogleAccountBadge({
      ...candidate,
      account_health: { status: 'restricted', action_url },
    })?.url
  ).toBe(action_url)
  expect(
    geminiGoogleAccountBadge({
      ...candidate,
      account_health: {
        status: 'restricted',
        action_url: 'https://invalid.example',
      },
    })
  ).toBeNull()
  expect(
    geminiGoogleAccountBadge({ ...candidate, validation_url: action_url })
  ).toBeNull()
})

describe('Workspace / Business Team unprobeable reactive quota', () => {
  it('treats healthy ws-gemini-teams-premium-tier as 可用 with reactive quota label, never blocking or masking reauth_required', () => {
    const wsQuota = {
      state: 'unprobeable' as const,
      probe_supported: false,
      model_count: 2,
      exhausted_models: [],
      unknown_count: 0,
      reset_at: null,
      checked_at: '2026-12-20T05:55:35Z',
      snapshot_state: 'fresh' as const,
    }
    const wsEnv = {
      ...candidate,
      account: {
        state: 'ok' as const,
        plan: 'Gemini Teams Premium',
        plan_id: 'ws-gemini-teams-premium-tier',
        quotas: [
          {
            model: 'tab_flash_lite_preview',
            remaining_fraction: 1,
            reset_at: null,
          },
        ],
        quota_groups: [],
        usage_source: 'agy_usage',
        usage_groups: [
          { name: 'Gemini Models', description: 'Admin managed', buckets: [] },
        ],
      },
      quota_status: wsQuota,
    }
    expect(isGeminiQuotaUnprobeable(wsEnv)).toBe(true)
    expect(geminiQuotaLabel(wsEnv)).toContain('不支持额度探测')

    const status = geminiAccountStatus(wsEnv)
    expect(status.availability).toBe('available')
    expect(status.restricted).toBe(false)
    expect(status.tone).toEqual({ key: 'pool', cls: 'ok', text: '可用' })

    // Fallback detection without quota_status still recognizes ws-* plan and empty usage_groups.
    expect(
      isGeminiQuotaUnprobeable({
        auth_method: 'oauth',
        account: wsEnv.account,
      })
    ).toBe(true)
    // Consumer g1-pro-tier without buckets yet is NOT unprobeable.
    expect(
      isGeminiQuotaUnprobeable({
        auth_method: 'oauth',
        account: {
          plan: 'Google AI Pro',
          plan_id: 'g1-pro-tier',
          quotas: [],
          quota_groups: [],
        },
      })
    ).toBe(false)

    // Revoked Workspace account still surfaces reauth_required as unavailable.
    const revokedStatus = geminiAccountStatus({
      ...wsEnv,
      auth_state: 'reauth_required',
      availability_state: 'unavailable',
      account_health: { status: 'reauth_required' },
    })
    expect(revokedStatus.availability).toBe('unavailable')
  })
})
