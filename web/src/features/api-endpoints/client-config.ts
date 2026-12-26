import type { Protocol } from './channel-model'

export type ClientConfig = {
  id: string
  label: string
  where: string
  code: string
}

/** 各客户端照抄就能用的配置。`secret` 为空时用占位。 */
export function clientConfigs(input: {
  protocol: Protocol
  gateway: string
  secret: string
  model: string
}): ClientConfig[] {
  const { protocol, gateway } = input
  const key = input.secret || 'sk-vm-…'
  const model = input.model || '模型名'
  const curl = (path: string, auth: string, body: unknown): ClientConfig => ({
    id: 'curl',
    label: 'curl',
    where: '粘贴到终端，看有没有回复',
    code: [
      `curl -sS ${gateway}${path} \\`,
      `  -H "${auth}" \\`,
      '  -H "content-type: application/json" \\',
      `  -d '${JSON.stringify(body)}'`,
    ].join('\n'),
  })
  const other = (base: string): ClientConfig => ({
    id: 'other',
    label: '其他客户端',
    where: '在客户端设置里填这三项',
    code: `地址：${base}\n密钥：${key}\n模型：${model}`,
  })
  if (protocol === 'openai')
    return [
      {
        id: 'codex',
        label: 'Codex',
        where: '写进 ~/.codex/config.toml；最后一行在终端执行',
        code: [
          `model = "${model}"`,
          'model_provider = "vm2api"',
          '',
          '[model_providers.vm2api]',
          'name = "vm2api"',
          `base_url = "${gateway}/v1"`,
          'env_key = "VM2API_KEY"',
          'wire_api = "responses"',
          '',
          '# 终端里执行：',
          `export VM2API_KEY=${key}`,
        ].join('\n'),
      },
      curl('/v1/responses', `Authorization: Bearer ${key}`, {
        model,
        input: 'Hi',
      }),
      other(`${gateway}/v1`),
    ]
  if (protocol === 'gemini')
    return [
      curl(
        `/v1beta/models/${model}:generateContent`,
        `x-goog-api-key: ${key}`,
        { contents: [{ role: 'user', parts: [{ text: 'Hi' }] }] }
      ),
      other(gateway),
    ]
  return [
    {
      id: 'claude',
      label: 'Claude Code',
      where: '粘贴到终端，回车',
      code: [
        `export ANTHROPIC_BASE_URL=${gateway}`,
        `export ANTHROPIC_AUTH_TOKEN=${key}`,
        'claude',
      ].join('\n'),
    },
    curl('/v1/messages', `Authorization: Bearer ${key}`, {
      model,
      max_tokens: 256,
      messages: [{ role: 'user', content: 'Hi' }],
    }),
    other(gateway),
  ]
}
