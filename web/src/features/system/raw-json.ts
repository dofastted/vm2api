import type { PersonaPreset } from '@/types/panel-routing'
import type { SystemPreviewBlock } from '@/lib/persona-template'

export function canShowRawJson(mode: string): boolean {
  return mode !== 'zero'
}

export function resolveRawJsonOpen(
  openForMode: string | null,
  currentMode: string
): boolean {
  return canShowRawJson(currentMode) && openForMode === currentMode
}

export function buildAnthropicRawJsonPayload(
  preset: PersonaPreset,
  rendered: readonly SystemPreviewBlock[]
) {
  const system = rendered
    .filter((block) => block.region === 'system')
    .map((block) => ({
      id: block.id,
      type: 'text',
      text: block.text,
      ...(block.ttl || block.scope
        ? {
            cache_control: {
              type: 'ephemeral',
              ...(block.ttl ? { ttl: block.ttl } : {}),
              ...(block.scope ? { scope: block.scope } : {}),
            },
          }
        : {}),
    }))
  const environmentMessages = rendered
    .filter((block) => block.region === 'messages · role=system')
    .map((block) => ({
      id: block.id,
      role: 'system',
      type: 'text',
      text: block.text,
    }))
  const callerReminder = rendered
    .filter((block) => block.region === 'messages · 首条 user')
    .map((block) => ({
      id: block.id,
      placement: 'first_user_message',
      type: 'text',
      text: block.text,
    }))
  return {
    provider: 'anthropic',
    mode: preset,
    system,
    ...(environmentMessages.length
      ? { environment_messages: environmentMessages }
      : {}),
    ...(callerReminder.length ? { caller_reminder: callerReminder } : {}),
  }
}
