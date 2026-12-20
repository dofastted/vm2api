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
    const imported: Environment = { ...candidate, oauth_imported: true }
    const apiKey: Environment = { ...candidate, auth_method: 'api_key' }
    expect(geminiAuthorizationLabel(imported)).toBe('已导入 OAuth 凭证')
    expect(geminiAuthorizationLabel(candidate)).toBe('已完成官方 Google 授权')
    expect(geminiAuthorizationLabel(apiKey)).toBe('已配置 API Key')
    expect(geminiAccountStatus(imported)).toMatchObject({
      blocker: '需完成官方 Google 授权',
      group: 'unavailable',
      modelsLabel: '已发现 1 个模型',
    })
    expect(vmCredDead(slot(imported))).toBe(false)
    for (const environment of [candidate, apiKey]) {
      expect(geminiAccountStatus(environment)).toMatchObject({
        blocker: null,
        group: 'available',
        tone: { cls: 'none', text: '待验证' },
        modelsLabel: '已发现 1 个模型',
      })
      expect(geminiInferenceLabel(environment)).toBe('尚无测试或推理记录')
      expect(accountUsable(slot(environment))).toBe(false)
    }
  })

  it('does not mistake undiscovered account model metadata for callable models', () => {
    expect(
      geminiAccountStatus({ ...candidate, models_discovered: false })
    ).toMatchObject({
      group: 'unavailable',
      modelsLabel: '尚未拉取模型',
    })
    expect(geminiAccountStatus({ ...candidate, models: [] })).toMatchObject({
      group: 'unavailable',
      modelsLabel: '未发现可调用模型',
    })
    expect(
      geminiAccountStatus({ ...candidate, proxy_ready: false })
    ).toMatchObject({
      group: 'unavailable',
      blocker: '绑定代理不可用',
    })
    expect(
      geminiAccountStatus({
        ...candidate,
        crag_license: {
          product: 'craggemini',
          status: 'unlicensed',
          valid: false,
          code: 'license_required',
        },
      })
    ).toMatchObject({
      group: 'unavailable',
      blocker: '未绑定 CRAGGemini 订阅授权名额',
    })
    expect(
      geminiAccountStatus({
        ...candidate,
        crag_license: {
          product: 'craggemini',
          status: 'valid',
          valid: true,
          seat: 1,
        },
      })
    ).toMatchObject({
      group: 'available',
      blocker: null,
    })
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
    expect(geminiAccountStatus(candidate, hostBlocker)).toMatchObject({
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
  })

  it.each([
    ['running', 'available', '连通推理进行中', '连通推理进行中'],
    ['completed', 'available', '最近连通测试通过', '可用'],
    ['failed', 'available', '最近连通测试失败', '最近连通测试失败'],
    ['cancelled', 'available', '最近连通测试已取消', '待验证'],
  ] as const)(
    'projects %s as %s with scoped evidence',
    (state, group, text, toneText) => {
      const last_inference = evidence(state)
      const environment = { ...candidate, last_inference }
      expect(geminiAccountStatus(environment)).toMatchObject({
        group,
        availability: 'available',
        restricted: false,
        tone: { text: toneText },
        inference: { text },
        lastInference: last_inference,
      })
      expect(geminiInferenceLabel(environment)).toBe(text)
    }
  )

  it('does not mistake a failed host request for an invalidated credential', () => {
    const failed = slot({
      ...candidate,
      auth_method: 'api_key',
      last_inference: evidence('failed', 'gemini_api_key_invalid'),
    })
    expect(credentialStatus(failed)).toMatchObject({
      cls: 'none',
      text: '已配置 API Key',
    })
    expect(accountStatus(failed)).toMatchObject({
      cls: 'caution',
      text: '最近连通测试失败',
    })
    expect(vmCredDead(failed)).toBe(false)
    expect(
      vmCredDead(slot({ ...candidate, auth_state: 'reauth_required' }))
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

    // 502 persisted unschedulable state projects to unschedulable schedule_state and accurate error text.
    const parked502 = geminiSlot({
      ...candidate,
      unschedulable: {
        reason: 'upstream_502',
        detail: '502 bad gateway',
        at: '2026-11-26T12:00:00Z',
        upstream_status: 502,
      },
    })
    expect(parked502.schedule_state).toBe('unschedulable')
    expect(parked502.unschedulable_reason).toBe('upstream_502')
    expect(parked502.unschedulable_text).toBe('上游 502 异常 · 已暂停调度')
    expect(parked502.unschedulable_detail).toMatchObject({
      message: '502 bad gateway',
      upstream_status: 502,
    })
  })

  it('uses only current inventory evidence after a rebind or restart', () => {
    const verified = slot({
      ...candidate,
      last_inference: evidence('completed'),
    })
    const rebound: Environment = {
      ...candidate,
      proxy_id: 'proxy-02',
      last_inference: null,
    }
    expect(poolStatus(verified)).toMatchObject({ cls: 'ok', text: '可用' })
    expect(poolStatus(slot(rebound))).toMatchObject({
      cls: 'none',
      text: '待验证',
    })
    expect(geminiInferenceLabel(rebound)).toBe('尚无测试或推理记录')
    expect(accountUsable(verified)).toBe(false)
    const claude: Vm = { id: 'vm-01', has_token: true }
    const codex: Vm = { id: 'vm-02', platform: 'openai', has_token: true }
    expect(fleetCounts([claude, codex, verified, slot(rebound)])).toEqual({
      all: 4,
      available: 4,
      unavailable: 0,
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
      '切号重试'
    )
    expect(geminiInferenceErrorAction('gemini_inference_failed')).not.toContain(
      '身份验证'
    )
    expect(geminiInferenceErrorAction('gemini_inference_failed')).not.toContain(
      '风控'
    )
    expect(
      geminiInferenceErrorAction('gemini_native_worker_unavailable')
    ).toContain('Gemini 维护')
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
        eligibility: 'verification_required',
        validation_url: validUrl,
      })
    ).toMatchObject({
      label: expect.stringContaining('VALIDATION_REQUIRED'),
      validationUrl: validUrl,
    })
    expect(
      geminiEligibilityNotice({
        eligibility: 'verification_required',
        validation_url: 'https://evil.example/phish',
      })?.validationUrl
    ).toBeNull()
    expect(
      geminiEligibilityNotice({
        eligibility: 'client_unsupported',
      })
    ).toMatchObject({
      label: expect.stringContaining('UNSUPPORTED_CLIENT'),
      action: expect.stringContaining('设置 → Gemini 维护'),
      validationUrl: null,
      advisory: false,
    })
    expect(geminiInferenceErrorLabel('gemini_client_unsupported')).toContain(
      'UNSUPPORTED_CLIENT'
    )
    expect(geminiInferenceErrorAction('gemini_client_unsupported')).toContain(
      'UNSUPPORTED_CLIENT'
    )
    expect(geminiEligibilityNotice({ eligibility: null })).toBeNull()

    const stale = {
      eligibility: 'verification_required',
      checked_at: '2026-11-24T01:00:00Z',
    }
    const run = (state: 'completed' | 'failed', finished_at: string) => ({
      state,
      finished_at,
    })
    // 验证后重新推理成功：旧资格结论不再提示。
    expect(
      geminiEligibilityNotice(stale, run('completed', '2026-11-24T02:00:00Z'))
    ).toBeNull()
    // 推理早于这次账号检查，或推理失败：仍要提示。
    expect(
      geminiEligibilityNotice(stale, run('completed', '2026-11-24T00:00:00Z'))
    ).not.toBeNull()
    expect(
      geminiEligibilityNotice(stale, run('failed', '2026-11-24T02:00:00Z'))
    ).not.toBeNull()
    // 账号没有检查时间戳（面板的 checked_at 无兜底，缺字段就下发 null）时，
    // 无法证明这次推理比资格结论更新，必须保留提示——否则后端仍按
    // eligibility 冷却该账号，面板却不再显示验证入口。
    expect(
      geminiEligibilityNotice(
        { eligibility: 'verification_required' },
        run('completed', '2026-11-24T02:00:00Z')
      )
    ).not.toBeNull()
    expect(
      geminiEligibilityNotice(
        { eligibility: 'verification_required', checked_at: null },
        run('completed', '2026-11-24T02:00:00Z')
      )
    ).not.toBeNull()
    expect(
      geminiEligibilityNotice(
        { eligibility: 'verification_required', checked_at: 'not-a-date' },
        run('completed', '2026-11-24T02:00:00Z')
      )
    ).not.toBeNull()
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
      eligibility: 'ineligible',
      upstream_reason: 'TOS_VIOLATION',
      error_message:
        'This service has been disabled in this account for violation of Terms of Service.',
      appeal_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
    })
    expect(tosNotice).toMatchObject({
      label: expect.stringContaining('TOS_VIOLATION'),
      validationUrl: null,
      appealUrl: 'https://forms.gle/hGzM9MEUv2azZsrb9',
      detail: expect.stringContaining('Terms of Service'),
      advisory: false,
    })

    const unsafeAppeal = geminiEligibilityNotice({
      eligibility: 'ineligible',
      upstream_reason: 'TOS_VIOLATION',
      appeal_url: 'https://evil.example/forms',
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
  it('keeps restricted states inside available and maps hard blockers to unavailable', () => {
    const environment = {
      ...candidate,
      last_business_success: success(),
      last_inference: evidence('failed'),
    }
    expect(geminiAccountStatus(environment)).toMatchObject({
      group: 'available',
      restricted: false,
      tone: { key: 'pool', cls: 'ok', text: '可用' },
    })
    expect(
      geminiAccountStatus({ ...environment, quota_status: quota('partial') })
    ).toMatchObject({ group: 'available', restricted: false })
    expect(
      geminiAccountStatus({ ...environment, quota_status: quota('exhausted') })
    ).toMatchObject({
      group: 'available',
      restricted: true,
      restrictReason: '额度耗尽，等待恢复',
    })
    expect(
      geminiAccountStatus({ ...environment, auth_state: 'reauth_required' })
        .group
    ).toBe('unavailable')
    expect(
      geminiAccountStatus({ ...environment, proxy_ready: false }).group
    ).toBe('unavailable')
    expect(
      geminiAccountStatus({
        ...environment,
        schedulable: false,
        auth_state: 'reauth_required',
      }).group
    ).toBe('unavailable')
    expect(
      geminiAccountStatus({
        ...environment,
        restriction: {
          reason: 'rate_limit',
          text: '冷却',
          until: Date.now() + 60000,
        },
      })
    ).toMatchObject({
      group: 'available',
      restricted: true,
      restrictReason: '冷却',
    })
  })
  it('puts a banned account in unavailable (unschedulable) even when the backend reports schedulable=false', () => {
    const banned: Environment = {
      ...candidate,
      schedulable: false,
      unschedulable: { reason: 'permanent_ban' },
    }
    expect(geminiAccountStatus(banned).group).toBe('unavailable')
    expect(geminiSlot(banned).schedule_state).toBe('unschedulable')
    const off: Environment = { ...candidate, schedulable: false }
    expect(geminiAccountStatus(off).group).toBe('unavailable')
    expect(geminiSlot(off).schedule_state).toBe('off')
  })
  it('keeps 关闭调用 unless the account is authorized and the stored mark carries a reason', () => {
    const mark = { reason: 'permanent_ban' }
    const cases: Array<[string, Partial<Environment>]> = [
      [
        'reauth_required',
        {
          auth_state: 'reauth_required',
          schedulable: false,
          unschedulable: mark,
        },
      ],
      [
        'unverified',
        { auth_state: 'unverified', schedulable: false, unschedulable: mark },
      ],
      ['empty reason', { schedulable: false, unschedulable: { reason: '' } }],
      [
        'detail only',
        { schedulable: false, unschedulable: { detail: 'x' } as never },
      ],
    ]
    for (const [label, patch] of cases) {
      const env: Environment = { ...candidate, ...patch }
      expect(geminiAccountStatus(env).group, `${label}: status group`).toBe(
        'unavailable'
      )
      expect(
        geminiSlot(env).schedule_state,
        `${label}: slot schedule_state`
      ).toBe('off')
    }
    const banned: Environment = {
      ...candidate,
      schedulable: false,
      unschedulable: mark,
    }
    expect(geminiAccountStatus(banned).group).toBe('unavailable')
    expect(geminiSlot(banned).schedule_state).toBe('unschedulable')
  })
  it('keeps expired evidence or unknown quota as available with pending tone (no false success)', () => {
    for (const proof of [
      { ...success(), valid: false },
      { ...success(), expires_at: new Date(0).toISOString() },
    ]) {
      expect(
        geminiAccountStatus({ ...candidate, last_business_success: proof })
      ).toMatchObject({ group: 'available', tone: { text: '待验证' } })
    }
    expect(
      geminiAccountStatus({ ...candidate, quota_status: quota('unknown') })
    ).toMatchObject({ group: 'available', tone: { text: '待验证' } })
    expect(
      geminiAccountStatus({
        ...candidate,
        account: { ...candidate.account!, state: 'ok' },
      })
    ).toMatchObject({ group: 'available', tone: { text: '待验证' } })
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
    expect(vm.restricted).toBe(true)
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
  expect(status.tone.text).toBe('待验证')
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

it('does not mark account unavailable on retryable proxy/timeout inference errors, while confirmed account/model failures still block', () => {
  const freshQuota = {
    state: 'available' as const,
    snapshot_state: 'fresh' as const,
    model_count: 2,
    exhausted_models: [],
    unknown_count: 0,
    reset_at: null,
    checked_at: '2026-12-03T04:00:00Z',
  }

  // Proxy error or timeout during inference is retryable -> account stays available with ok tone (not failed).
  for (const code of [
    'gemini_proxy_error',
    'gemini_proxy_unavailable',
    'gemini_inference_timeout',
    'gemini_upstream_unavailable',
  ]) {
    const status = geminiAccountStatus({
      ...candidate,
      quota_status: freshQuota,
      last_inference: evidence('failed', code),
    })
    expect(status.group, code).toBe('available')
    expect(status.tone, code).toEqual({ key: 'pool', cls: 'ok', text: '可用' })
    expect(status.lastInference?.error_code, code).toBe(code)
  }

  // Confirmed upstream account-type error or real model inference failure still surfaces failed tone inside available.
  for (const code of [
    'gemini_account_suspended',
    'gemini_account_ineligible',
    'gemini_account_verification_required',
    'gemini_inference_failed',
  ]) {
    const status = geminiAccountStatus({
      ...candidate,
      quota_status: freshQuota,
      last_inference: evidence('failed', code),
    })
    expect(status.group, code).toBe('available')
    expect(status.tone.key, code).toBe('failed')
  }

  // Contract A5: backend real unschedulable reason keys map to Chinese labels.
  expect(geminiUnschedulableLabel('account_suspended')).toContain('封禁')
  expect(geminiUnschedulableLabel('account_tos_disabled')).toContain('服务条款')
  expect(geminiUnschedulableLabel('permanent_ban')).toContain('永久封禁')
  expect(geminiUnschedulableLabel('verification_required')).toBe('需验证')
  expect(geminiUnschedulableLabel('quota_exhausted_paused')).toContain(
    '配额耗尽'
  )
})

describe('geminiGoogleAccountBadge and verification/ban blocking', () => {
  it('returns 需验证 badge with sanitized Google validation link and marks unavailable', () => {
    const env: Environment = {
      ...candidate,
      schedulable: false,
      google_account_status: 'verification_required',
      validation_url: 'https://accounts.google.com/v3/signin/challenge?id=xyz',
      unschedulable: {
        reason: 'verification_required',
        detail: '需要浏览器验证',
        upstream_reason: 'VALIDATION_REQUIRED',
        validation_url:
          'https://accounts.google.com/v3/signin/challenge?id=xyz',
      },
    }
    const badge = geminiGoogleAccountBadge(env)
    expect(badge?.kind).toBe('verification_required')
    expect(badge?.label).toBe('需验证')
    expect(badge?.url).toBe(
      'https://accounts.google.com/v3/signin/challenge?id=xyz'
    )
    expect(badge?.urlLabel).toBe('去验证')

    const status = geminiAccountStatus(env)
    expect(status.group).toBe('unavailable')
    expect(status.tone.text).toBe('需验证')

    const slot = geminiSlot(env)
    expect(slot.schedule_state).toBe('unschedulable')

    // Reject untrusted phishing URLs
    const evilBadge = geminiGoogleAccountBadge({
      ...env,
      validation_url: 'https://evil.example/phish',
      unschedulable: {
        reason: 'verification_required',
        validation_url: 'https://evil.example/phish',
      },
    })
    expect(evilBadge?.kind).toBe('verification_required')
    expect(evilBadge?.url).toBeNull()
  })

  it('returns 已封禁 badge with sanitized appeal link and TOS detail and marks unavailable', () => {
    const tosDetail =
      'Google 因违反服务条款已停用该账号的 Antigravity 服务（403 TOS_VIOLATION），请通过申诉链接提交复核或更换其他健康账号 (gemini_account_ineligible)'
    const env: Environment = {
      ...candidate,
      schedulable: false,
      google_account_status: 'banned',
      appeal_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
      unschedulable: {
        reason: 'account_tos_disabled',
        detail: tosDetail,
        upstream_reason: 'TOS_VIOLATION',
        appeal_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
      },
    }
    const badge = geminiGoogleAccountBadge(env)
    expect(badge?.kind).toBe('banned')
    expect(badge?.label).toBe('已封禁')
    expect(badge?.url).toBe('https://forms.gle/hGzM9MEUv2azZsrb9')
    expect(badge?.urlLabel).toBe('申诉')
    expect(badge?.title).toContain('403 TOS_VIOLATION')

    const status = geminiAccountStatus(env)
    expect(status.group).toBe('unavailable')

    const okEnv: Environment = { ...candidate, schedulable: true }
    expect(geminiGoogleAccountBadge(okEnv)).toBeNull()
  })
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
    })
    expect(revokedStatus.availability).toBe('unavailable')
  })
})
