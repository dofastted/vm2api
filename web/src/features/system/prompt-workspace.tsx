import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { PersonaPreset } from '@/types/panel-routing'
import { Check } from 'lucide-react'
import {
  personaPresetFromCompat,
  presetFlagEnabled,
  setPresetFlag,
} from '@/lib/persona-template'
import { isCodexVm } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import { Switch } from '@/components/ui/switch'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { PromptFields } from './prompt-fields'
import {
  ANTHROPIC_MODE_OPTIONS,
  anthropicPresetLabel,
} from './prompt-presentation'
import { personaPreviewVarsQueryOptions } from './queries'
import { SlidingTabs } from './sliding-tabs'
import { SystemPreview } from './system-preview'
import { ZeroInjectConfirmDialog } from './zero-inject-warning'

type Compat = Record<string, unknown>

export function SystemPromptWorkspace({
  compat,
  server,
  onChange,
}: {
  compat: Compat
  server: Compat | undefined
  onChange: (next: Compat) => void
}) {
  const active = personaPresetFromCompat(compat)
  const [picked, setViewing] = useState<PersonaPreset | null>(null)
  const viewing = picked ?? active
  const [zeroConfirmOpen, setZeroConfirmOpen] = useState(false)
  const [previewModel, setPreviewModel] = useState('claude-sonnet-5-5')
  const dash = useQuery(dashboardQueryOptions())
  const defaultTimezone =
    (dash.data?.vms || [])
      .filter((vm) => !isCodexVm(vm))
      .map((vm) => String(vm.timezone || '').trim() || 'UTC')
      .sort()[0] || 'UTC'
  const previewVarsQuery = useQuery({
    ...personaPreviewVarsQueryOptions(defaultTimezone, previewModel),
    enabled: !dash.isLoading,
  })

  if (!Object.keys(compat).length) {
    return <p className='text-sm text-muted-foreground'>读取中…</p>
  }

  const modeTabs = ANTHROPIC_MODE_OPTIONS.map((option) => ({
    value: option.value,
    label: option.label,
    description: option.summary,
    badge:
      option.value === active ? (
        <span className='inline-flex items-center gap-1 rounded-full bg-ok-1 px-2 py-0.5 text-[10px] font-medium text-ok-5 dark:bg-ok-1/80'>
          <Check className='size-2.5' aria-hidden />
          生效中
        </span>
      ) : null,
  }))

  return (
    <div className='space-y-5'>
      <SlidingTabs
        variant='cards'
        idPrefix='system-mode'
        ariaLabel='Anthropic 提示词模式'
        items={modeTabs}
        value={viewing}
        onChange={setViewing}
        className='grid-cols-2 xl:grid-cols-4'
      />

      <div
        role='tabpanel'
        id={`system-mode-panel-${viewing}`}
        aria-labelledby={`system-mode-tab-${viewing}`}
        className='grid items-start gap-5 xl:grid-cols-[minmax(0,25.5rem)_minmax(0,1fr)]'
      >
        <aside aria-label='注入控制' className='min-w-0 space-y-4'>
          <div className='overflow-hidden rounded-2xl border border-border/75 bg-card'>
            <div className='flex flex-wrap items-center gap-2 border-b border-border/60 px-5 py-4'>
              <div className='min-w-0 flex-1'>
                <h3 className='text-base font-semibold tracking-tight'>
                  {anthropicPresetLabel(viewing)}
                </h3>
                {viewing !== active ? (
                  <p className='mt-0.5 text-xs text-muted-foreground'>
                    预览中 · 当前生效「{anthropicPresetLabel(active)}」
                  </p>
                ) : null}
              </div>
              <div className='flex shrink-0 items-center gap-1.5'>
                {viewing !== active ? (
                  <Button
                    type='button'
                    size='sm'
                    className='h-8 cursor-pointer text-xs'
                    onClick={() => {
                      if (viewing === 'zero') {
                        setZeroConfirmOpen(true)
                        return
                      }
                      onChange({ ...compat, persona_preset: viewing })
                    }}
                  >
                    设为生效
                  </Button>
                ) : null}
              </div>
            </div>

            <div
              key={viewing}
              className='animate-prompt-pane-in space-y-4 px-5 py-4'
            >
              <PromptFields
                preset={viewing}
                compat={compat}
                server={server}
                previewVars={previewVarsQuery.data?.vars}
                onCompatChange={onChange}
              />

              <div className='border-t border-border/70 pt-4'>
                <div className='flex items-start gap-3'>
                  <div className='min-w-0 flex-1'>
                    <label
                      htmlFor={`usage-passthrough-${viewing}`}
                      className='text-sm font-medium'
                    >
                      打开隐藏system提示词回传,同时扣除计费
                    </label>
                    <p className='pt-0.5 text-xs leading-5 text-muted-foreground'>
                      关闭无动作；开启后隐藏回包中的系统提示词（替换为 0
                      注入样板），同时在对外 usage 与计费统计中扣除系统注入
                      token。
                    </p>
                  </div>
                  <Switch
                    id={`usage-passthrough-${viewing}`}
                    aria-label='打开隐藏system提示词回传,同时扣除计费'
                    checked={presetFlagEnabled(
                      compat,
                      'usage_passthrough_presets',
                      viewing
                    )}
                    onCheckedChange={(enabled) =>
                      onChange(
                        setPresetFlag(
                          compat,
                          'usage_passthrough_presets',
                          viewing,
                          enabled,
                          server
                        )
                      )
                    }
                  />
                </div>
              </div>
            </div>
          </div>
        </aside>

        <section aria-label='出站预览' className='min-w-0 xl:sticky xl:top-20'>
          <SystemPreview
            preset={viewing}
            compat={compat}
            previewModel={previewModel}
            onPreviewModelChange={setPreviewModel}
          />
        </section>
      </div>

      <ZeroInjectConfirmDialog
        open={zeroConfirmOpen}
        onOpenChange={setZeroConfirmOpen}
        onConfirm={() =>
          onChange({
            ...compat,
            persona_preset: 'zero',
            craggemini_persona_preset: 'zero',
          })
        }
      />

      {ANTHROPIC_MODE_OPTIONS.filter((opt) => opt.value !== viewing).map(
        (opt) => (
          <div
            key={opt.value}
            role='tabpanel'
            id={`system-mode-panel-${opt.value}`}
            aria-labelledby={`system-mode-tab-${opt.value}`}
            hidden
          />
        )
      )}
    </div>
  )
}
