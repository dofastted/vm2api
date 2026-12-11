import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { ProtocolPane } from './protocol-pane'
import { outboundProfileQueryOptions } from './queries'

const render = (compat: Record<string, unknown>) =>
  renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <ProtocolPane
        compat={compat}
        inference={{}}
        oauth={{}}
        onCompatChange={() => {}}
        onInferenceChange={() => {}}
        onOauthChange={() => {}}
      />
    </QueryClientProvider>
  )

describe('count_tokens switch wording', () => {
  it('says the entries 404 while off, and names both of them when on', () => {
    expect(render({})).toContain('已关：上述两个入口返回 404')
    const on = render({ count_tokens: true })
    expect(on).toContain('/v1/messages/count_tokens')
    expect(on).toContain('不绑定 sticky、不计费')
  })
})

describe('blocked client wording', () => {
  it('does not claim an unblocked client is answered 400 upstream', () => {
    // relocateThirdPartySystem keys on the content of `system` (78223cdf1), so an
    // official-CLI request with an appended foreign block is served, not refused.
    // Copy saying otherwise would push an operator to switch on a block they do not
    // need -- and the block runs before relocation, giving up a working request.
    const off = render({})
    expect(off).toContain('会被搬到首个 user 轮次后正常服务')
    expect(off).not.toContain('会被上游认成第三方应用而 400')
    expect(render({ blocked_clients: { openclaw: true } })).toContain(
      '这发生在第三方 system 搬移之前'
    )
  })
})

describe('T3 Code blocking switch', () => {
  it('defaults off and describes body markers and rejection before scheduling', () => {
    const off = render({})
    expect(off).toContain('aria-label="拦截 T3 Code"')
    expect(off).toMatch(/data-state="unchecked"[^>]*aria-label="拦截 T3 Code"/)
    expect(off).toContain('T3 Code 按普通请求放行')
    const on = render({ blocked_clients: { t3_code: true, openclaw: false } })
    expect(on).toMatch(/data-state="checked"[^>]*aria-label="拦截 T3 Code"/)
    expect(on).toMatch(/data-state="unchecked"[^>]*aria-label="拦截 OpenClaw"/)
    expect(on).toContain('system 带 T3 Code 运行标记或带 mcp__t3-code__ 工具')
    expect(on).toContain('的 Claude 请求在选号之前一律 403')
  })
})

describe('strict official CC verification scope wording', () => {
  it('explains that multi-signal verification applies to official traffic/passthrough as well as claude_code_only', () => {
    const off = render({ claude_code_only: false })
    expect(off).toContain('官方流量判定与官方透传始终执行严格校验')
    expect(off).toContain('非零 64-hex device_id + UUIDv4 session_id')
    expect(off).toContain('拒绝 cch=00000')
    expect(off).toContain('区分大小写官方 PascalCase / mcp__')
    expect(off).toContain('排除第三方仿冒/克隆')
    expect(off).not.toContain('opacity-55')

    const on = render({ claude_code_only: true })
    expect(on).toContain(
      '官方流量判定、官方透传与「仅允许 Claude Code」共用同一套严格校验'
    )
  })
})

describe('tool call history settings section', () => {
  it('renders switch and 16/32/64/128 MiB options with 32 MiB default', () => {
    const off = render({})
    expect(off).toContain('工具调用历史')
    expect(off).toContain('保护被裁剪的工具调用历史')
    expect(off).toContain('历史缓存上限')
    expect(off).toContain('默认 32 MiB')
    for (const label of ['16 MiB', '32 MiB', '64 MiB', '128 MiB']) {
      expect(off).toContain(label)
    }

    const on = render({
      preserve_pruned_tool_results: true,
      tool_result_prune_cache_mib: 128,
    })
    expect(on).toContain('已开 · 128 MiB')
    expect(on).toContain('精确还原被客户端自动裁剪的旧工具结果原文')
  })
})

describe('preserve_thinking_signatures switch wording', () => {
  it('defaults off (strip) and preserves thinking signatures untouched when enabled', () => {
    const off = render({})
    expect(off).toMatch(/data-state="unchecked"[^>]*aria-label="保留思考签名"/)
    expect(off).toContain('关（默认）：按目标账号与会话隔离规则自动剥离')

    const on = render({ preserve_thinking_signatures: true })
    expect(on).toMatch(/data-state="checked"[^>]*aria-label="保留思考签名"/)
    expect(on).toContain(
      '开：原样保留请求中的 thinking 签名与 redacted_thinking'
    )
  })
})

describe('official_cc_passthrough locked version wording', () => {
  it('never hardcodes stale 2.1.321 and reflects loaded outbound cli_version dynamically', () => {
    const offFallback = render({ official_cc_passthrough: false })
    expect(offFallback).not.toContain('2.1.321')
    expect(offFallback).toContain('当前锁定版本官方提示词')

    const onFallback = render({ official_cc_passthrough: true })
    expect(onFallback).not.toContain('2.1.321')
    expect(onFallback).toContain('固定替换为当前锁定版本官方提示词')

    const seededClient = new QueryClient()
    seededClient.setQueryData(outboundProfileQueryOptions().queryKey, {
      profile: {
        preset: 'official_full',
        cli_version: '2.1.337',
        user_agent: 'claude-cli/2.1.337 (external, cli)',
        cc_entrypoint: 'cli',
        anthropic_beta: 'claude-code-20250219',
        beta_sample_model: 'claude-opus-5-5',
      },
    })
    const dynamicHtml = renderToStaticMarkup(
      <QueryClientProvider client={seededClient}>
        <ProtocolPane
          compat={{ official_cc_passthrough: true }}
          inference={{}}
          oauth={{}}
          onCompatChange={() => {}}
          onInferenceChange={() => {}}
          onOauthChange={() => {}}
        />
      </QueryClientProvider>
    )
    expect(dynamicHtml).toContain('当前锁定版本（2.1.337）官方提示词')
    expect(dynamicHtml).not.toContain('2.1.321')
  })
})
