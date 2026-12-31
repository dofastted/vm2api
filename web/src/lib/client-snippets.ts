export type ClientSnippetId = 'claude' | 'codex' | 'curl'

export type ClientSnippet = {
  id: ClientSnippetId
  label: string
  file: string
  hint: string
  code: string
  envCommand?: string
}

export function buildClientSnippets({
  baseUrl,
  apiKey,
}: {
  baseUrl: string
  apiKey?: string
}): ClientSnippet[] {
  const base = baseUrl.replace(/\/$/, '')
  const key = apiKey || 'sk-vm-xxxx'
  return [
    {
      id: 'claude',
      label: 'Claude Code',
      file: 'shell',
      hint: 'ANTHROPIC_BASE_URL 是主机，不要带 /v1',
      code: [
        `export ANTHROPIC_BASE_URL=${base}`,
        `export ANTHROPIC_AUTH_TOKEN=${key}`,
        'claude',
      ].join('\n'),
    },
    {
      id: 'codex',
      label: 'Codex',
      file: '~/.codex/config.toml',
      hint: 'env_key 指向 VM2API_KEY，不是 Master 的 VM2API_API_KEY',
      code: [
        'model = "gpt-5.4"',
        'model_provider = "vm2api"',
        '',
        '[model_providers.vm2api]',
        'name = "vm2api"',
        `base_url = "${base}/v1"`,
        'env_key = "VM2API_KEY"',
        'wire_api = "responses"',
      ].join('\n'),
      envCommand: apiKey ? `export VM2API_KEY=${apiKey}` : undefined,
    },
    {
      id: 'curl',
      label: 'curl',
      file: 'POST /v1/messages',
      hint: '鉴权通过且有可调度槽位时返回 content',
      code: [
        `curl -sS ${base}/v1/messages \\`,
        `  -H "Authorization: Bearer ${key}" \\`,
        '  -H "content-type: application/json" \\',
        "  -d '{",
        '    "model": "claude-sonnet-5",',
        '    "max_tokens": 1024,',
        '    "messages": [{"role": "user", "content": "hello"}]',
        "  }'",
      ].join('\n'),
    },
  ]
}
