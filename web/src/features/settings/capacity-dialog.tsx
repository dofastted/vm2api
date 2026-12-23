import { useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { ConfirmDialog } from '@/components/confirm-dialog'

const plans = {
  anthropic_pro: 'Anthropic Pro',
  anthropic_max: 'Anthropic Max（5x）',
  anthropic_ultra: 'Anthropic Ultra（20x）',
  openai_plus: 'OpenAI Plus / Business',
  openai_pro_lite: 'OpenAI Pro Lite（$100）',
  openai_pro: 'OpenAI Pro（$200）',
  openai_pro_ultra: 'OpenAI Pro Ultra（$500）',
  gemini_starter: 'Gemini Starter 等基础套餐',
  gemini_pro: 'Gemini Pro',
  gemini_ultra_100: 'Gemini Ultra（$100）',
  gemini_ultra_200: 'Gemini Ultra（$200）',
}
const fields = {
  max_concurrency: '并发',
  session_slots: '会话位',
  max_sessions: '会话位',
  max_subagents_per_session: '每会话子代理上限',
}
type Field = keyof typeof fields
type Plan = keyof typeof plans
export type CapacityTable = Record<Plan, Partial<Record<Field, number>>>
type Action = 'save' | 'reset' | 'apply'
type Result = {
  capacity_defaults: CapacityTable
  capacity_stats: {
    updated: number
    skipped: number
    failed: number
    gemini_synced: boolean
  }
}

function counts(stats: Result['capacity_stats']) {
  return `${stats.updated} 个槽位，保留 ${stats.skipped} 个手动自定义槽位。${stats.failed ? `${stats.failed} 个槽位处理失败。` : ''}${stats.gemini_synced ? '' : 'Gemini 宿主未同步，统计仅含 Anthropic 和 OpenAI。'}`
}

export default function CapacityDialog({
  initial,
  close,
}: {
  initial: CapacityTable
  close: () => void
}) {
  const client = useQueryClient()
  const [reset, setReset] = useState(false)
  const [saved, setSaved] = useState<Result>()
  const mutation = useMutation({
    mutationFn: ({
      action,
      table,
    }: {
      action: Action
      table?: CapacityTable
    }) =>
      api<Result>('/api/panel/routing', {
        method: 'PUT',
        body: JSON.stringify({
          capacity_action: action,
          capacity_defaults: table,
          expected_defaults: saved?.capacity_defaults ?? initial,
        }),
      }),
    onSuccess: (result, { action }) => {
      for (const key of [
        'routing',
        'vms',
        'vm',
        'gemini-environments',
        'gemini-stats',
      ]) {
        void client.invalidateQueries({ queryKey: ['panel', key] })
      }
      setReset(false)
      if (action !== 'apply') {
        setSaved(result)
        return
      }
      const stats = result.capacity_stats
      const notify =
        stats.failed || !stats.gemini_synced ? toast.warning : toast.success
      notify(`已更新 ${counts(stats)}`)
      close()
    },
    onError: (err: Error) => toast.error(err.message),
  })
  const pending = mutation.isPending
  const keys = Object.keys(plans) as Plan[]
  return (
    <>
      <Dialog
        open={!saved}
        onOpenChange={(open) => {
          if (!open && !pending) close()
        }}
      >
        <DialogContent className='max-h-[90dvh] overflow-y-auto sm:max-w-3xl'>
          <DialogHeader>
            <DialogTitle>套餐默认值</DialogTitle>
            <DialogDescription>
              OpenAI 和 Gemini
              都受并发上限约束。新会话还受会话数上限约束，OpenAI 设为 0
              时不限会话数。单账号自定义项始终优先。
            </DialogDescription>
          </DialogHeader>
          <form
            autoComplete='off'
            id='capacity-defaults'
            className='space-y-3'
            onSubmit={(event) => {
              event.preventDefault()
              const data = new FormData(event.currentTarget)
              const table = structuredClone(initial)
              for (const plan of keys) {
                for (const key of Object.keys(table[plan]) as Field[]) {
                  table[plan][key] = Number(data.get(`${plan}.${key}`))
                }
              }
              mutation.mutate({ action: 'save', table })
            }}
          >
            {keys.map((plan) => (
              <fieldset
                key={plan}
                disabled={pending}
                className='grid grid-cols-3 items-end gap-2 border-b pb-3 sm:grid-cols-[2fr_1fr_1fr_1.5fr]'
              >
                <legend className='sr-only'>{plans[plan]}</legend>
                <span className='col-span-3 self-center text-sm font-medium sm:col-span-1'>
                  {plans[plan]}
                </span>
                {(Object.keys(initial[plan]) as Field[]).map((key) => (
                  <label
                    key={key}
                    className='space-y-1 text-xs text-muted-foreground'
                  >
                    {fields[key]}
                    <Input
                      type='number'
                      name={`${plan}.${key}`}
                      aria-label={`${plans[plan]} ${fields[key]}`}
                      required
                      step={1}
                      min={key === 'max_subagents_per_session' ? 0 : 1}
                      max={
                        key === 'max_sessions'
                          ? 256
                          : key !== 'max_concurrency'
                            ? 20
                            : plan.startsWith('gemini_')
                              ? 64
                              : 256
                      }
                      defaultValue={initial[plan][key]}
                    />
                  </label>
                ))}
              </fieldset>
            ))}
          </form>
          <DialogFooter>
            <Button
              variant='destructive-outline'
              disabled={pending}
              onClick={() => setReset(true)}
            >
              一键恢复默认值
            </Button>
            <Button variant='outline' disabled={pending} onClick={close}>
              取消
            </Button>
            <Button form='capacity-defaults' type='submit' disabled={pending}>
              保存默认值
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
      <ConfirmDialog
        open={reset}
        onOpenChange={setReset}
        title='恢复全部套餐默认值？'
        desc='将三个平台的套餐参数恢复为出厂值，保留单账号自定义配置。'
        destructive
        isLoading={pending}
        confirmText='恢复默认值'
        handleConfirm={() => mutation.mutate({ action: 'reset' })}
      />
      {saved && (
        <ConfirmDialog
          open
          onOpenChange={(open) => {
            if (!open) close()
          }}
          title='是否应用到全部槽位？'
          desc={`默认值已保存，跟随默认和新建的槽位将使用新配置。批量应用预计更新 ${counts(saved.capacity_stats)}`}
          cancelBtnText='否，仅保存默认值'
          confirmText='是，应用到全部槽位'
          isLoading={pending}
          handleConfirm={() => mutation.mutate({ action: 'apply' })}
        />
      )}
    </>
  )
}
