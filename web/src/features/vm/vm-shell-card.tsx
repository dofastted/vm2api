import { useCallback, useMemo, useRef, useState } from 'react'
import { useMutation } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import type { SlashCommand } from '@/components/ws-terminal-lazy'
import { useVmWrite } from './use-vm-write'
import { VmDialogPending } from './vm-dialog-actions'
import type { shellBindings } from './vm-shell-bindings'

const RED = '\x1b[31m'
const GREEN = '\x1b[32m'
const YELLOW = '\x1b[33m'
const DIM = '\x1b[2m'
const RESET = '\x1b[0m'
const BAR = 20

type UsageWindow =
  | {
      /** 0–1 比例；后端已把官方 0–100 归一。 */
      utilization?: number | null
      resets_at?: string | number | null
      status?: string | null
    }
  | null
  | undefined

type UsageProbe = {
  ok?: boolean
  error?: string | null
  source?: string
  via?: string | null
  probed_at?: string
  subscription_type?: string | null
  five_hour?: UsageWindow
  seven_day?: UsageWindow
  seven_day_oi?: UsageWindow
  seven_day_sonnet?: UsageWindow
  extra_usage?: (NonNullable<UsageWindow> & { is_enabled?: boolean }) | null
}

type Step = {
  ok?: boolean
  skipped?: boolean
  reason?: string
  error?: string
} | null

type UsageFormat = typeof shellBindings.format

function windowRow(label: string, w: UsageWindow, format: UsageFormat): string {
  const head = `  ${label.padEnd(8)}`
  const ratio = Number(w?.utilization)
  if (w?.utilization == null || !Number.isFinite(ratio)) {
    return `${head}${DIM}—${RESET}`
  }
  const used = Math.max(0, Math.round(ratio * 100))
  const fill = Math.min(BAR, Math.round((used / 100) * BAR))
  const tone = used >= 90 ? RED : used >= 70 ? YELLOW : GREEN
  const bar = `${tone}${'█'.repeat(fill)}${DIM}${'░'.repeat(BAR - fill)}${RESET}`
  const reset = format.fmtResetClock(w.resets_at)
  const left = format.resetCountdown(w.resets_at)
  const tail = reset
    ? `  ${DIM}重置 ${reset}${left ? `（${left}）` : ''}${RESET}`
    : ''
  const status =
    w.status && w.status !== 'allowed' ? `  ${RED}${w.status}${RESET}` : ''
  return `${head}${bar} ${tone}${String(used).padStart(3)}%${RESET}${tail}${status}`
}

function usageLines(p: UsageProbe, format: UsageFormat): string[] {
  const meta = [
    p.subscription_type ? `套餐 ${p.subscription_type}` : null,
    `来源 ${format.probeSourceLabel(p.source)}${p.via ? ` · ${p.via}` : ''}`,
    format.fmtResetClock(p.probed_at),
  ]
    .filter(Boolean)
    .join(' · ')
  const lines = [
    `${DIM}${meta}${RESET}`,
    windowRow('5h', p.five_hour, format),
    windowRow('7d', p.seven_day, format),
  ]
  if (p.seven_day_oi) lines.push(windowRow('Fable', p.seven_day_oi, format))
  if (p.seven_day_sonnet)
    lines.push(windowRow('Sonnet', p.seven_day_sonnet, format))
  if (p.extra_usage?.is_enabled)
    lines.push(windowRow('Extra', p.extra_usage, format))
  if (p.ok === false || p.error) {
    lines.push(`${RED}✗ ${p.error || '探测失败'}${RESET}`)
  }
  return lines
}

function stepText(s: Step | undefined): string {
  if (!s) return `${DIM}—${RESET}`
  if (s.skipped) return `${DIM}跳过（${s.reason || '—'}）${RESET}`
  if (s.ok === false) return `${RED}✗ ${s.error || s.reason || '失败'}${RESET}`
  return `${GREEN}✓${RESET}${s.reason ? ` ${DIM}${s.reason}${RESET}` : ''}`
}

function flag(name: string, on?: boolean) {
  return `${name} ${on ? `${GREEN}✓${RESET}` : `${DIM}—${RESET}`}`
}

function postVm<T>(id: string, path: string) {
  return api<T>(`/api/panel/vms/${encodeURIComponent(id)}${path}`, {
    method: 'POST',
    body: '{}',
  })
}

/**
 * 运维 tab 的实例容器终端。默认不连：每次打开都会在容器里起一个 bash，
 * 只在运维真要用时才建。快捷指令走面板接口，与按钮同一条后端路径。
 */
export function VmShellCard({
  vm,
  onChanged,
  Terminal,
  format,
}: typeof shellBindings & {
  vm: Vm
  onChanged: () => void
}) {
  const [open, setOpen] = useState(false)
  const [connected, setConnected] = useState(false)
  const closeRef = useRef<HTMLButtonElement>(null)
  const id = vm.id
  const container = String(
    (vm.runtime as Record<string, unknown> | undefined)?.container ||
      vm.container ||
      ''
  )

  // 票据由共享终端发起。只观察本次请求，避免回调变化触发重连。
  const { mutate: trackTicket, isPending: ticketPending } = useMutation({
    meta: { vmWrite: id },
    mutationFn: (ticket: Promise<void>) => ticket,
  })
  const beginTicket = useCallback(
    (action: string) => {
      let settle!: () => void
      trackTicket(
        new Promise<void>((resolve) => {
          settle = resolve
        })
      )
      return (result: 'success' | 'error', disposed: boolean) => {
        settle()
        if (disposed)
          toast[result](
            `${id} · ${action}${result === 'success' ? '成功' : '失败'}`
          )
      }
    },
    [id, trackTicket]
  )
  type Command = Extract<SlashCommand, { run: () => Promise<string[]> }>
  const command = useVmWrite(id, (cmd: Command) => cmd.desc, {
    mutationFn: (cmd: Command) => cmd.run(),
  })
  const commands = useMemo<SlashCommand[]>(
    () => [
      {
        name: '/sync',
        desc: '将面板凭证同步给当前实例 Claude Code',
        run: async () => {
          await postVm(id, '/credentials/sync')
          onChanged()
          return ['  凭证已同步；新启动的 Claude Code 将使用当前凭证']
        },
      },
      {
        name: '/usage',
        desc: '查看当前实例 Claude Code 的实时额度用量',
        input: 'usage',
      },
      {
        name: '/probe',
        desc: '查看用量（同「探测」）',
        run: async () => {
          const probe = await postVm<UsageProbe>(id, '/probe')
          onChanged()
          return usageLines(probe, format)
        },
      },
      {
        name: '/wrap',
        desc: '重装 kernel 与 cli-node 并重启（API：/wrap-cli/repair）',
        run: async () => {
          const r = await postVm<{
            wrap?: {
              kernel_bin?: boolean
              wrapper?: boolean
              glibc_shim?: boolean
            }
            kernel?: Step
          }>(id, '/wrap-cli/repair')
          onChanged()
          return [
            `  runtime   ${GREEN}✓${RESET} ${[
              flag('kin-kernel', r.wrap?.kernel_bin),
              flag('wrapper', r.wrap?.wrapper),
              flag('glibc shim', r.wrap?.glibc_shim),
            ].join(' · ')}`,
            `  kernel    ${stepText(r.kernel)}`,
          ]
        },
      },
      {
        name: '/reload',
        desc: '重载内核进程',
        run: async () => {
          const r = await postVm<{ reload?: { rust?: Step } }>(id, '/reload')
          onChanged()
          return [
            `  worker    ${GREEN}✓${RESET}`,
            `  kernel    ${stepText(r.reload?.rust)}`,
          ]
        },
      },
    ],
    [id, onChanged, format]
  )

  return (
    <Card className='min-w-0 overflow-hidden'>
      <VmDialogPending pending={ticketPending || command.isPending} />
      <CardHeader className='flex flex-row items-center justify-between space-y-0 pb-2'>
        <CardTitle className='text-sm'>终端</CardTitle>
        {open ? (
          <Button
            ref={closeRef}
            size='sm'
            variant='ghost'
            className='h-7'
            onClick={() => setOpen(false)}
          >
            关闭终端
          </Button>
        ) : null}
      </CardHeader>
      <CardContent className='pt-0'>
        {open ? (
          <div
            data-shell-connected={connected || undefined}
            className='h-[320px] max-w-full min-w-0 overflow-hidden sm:h-[420px]'
            onKeyDownCapture={(event) => {
              if (
                event.ctrlKey &&
                event.altKey &&
                event.shiftKey &&
                event.code === 'KeyF'
              ) {
                event.preventDefault()
                event.stopPropagation()
                closeRef.current?.focus()
              }
            }}
          >
            <Terminal
              key={id}
              beginWrite={beginTicket}
              onConnectionChange={setConnected}
              ticketPath={`/api/panel/vms/${encodeURIComponent(id)}/shell-ticket`}
              socketPath={`/api/panel/vms/${encodeURIComponent(id)}/shell`}
              commands={commands.map((cmd) =>
                cmd.run ? { ...cmd, run: () => command.mutateAsync(cmd) } : cmd
              )}
            />
          </div>
        ) : (
          <div className='flex flex-wrap items-center gap-3'>
            <Button size='sm' variant='outline' onClick={() => setOpen(true)}>
              打开终端
            </Button>
            <span className='text-xs text-muted-foreground'>
              进入 <span className='font-mono'>{container || id}</span>{' '}
              容器，终端运行 CRAG 内置官方 Claude Code。凭证自动同步，也可输入
              /sync 手动刷新凭证。空行输入{' '}
              <span className='font-mono'>/help</span> 查看快捷指令
            </span>
          </div>
        )}
        {connected && (
          <p className='mt-2 text-xs text-muted-foreground'>
            Esc 发送给终端。按 Ctrl + Alt + Shift + F 移出终端，再按 Esc
            隐藏窗口并保留会话。
          </p>
        )}
      </CardContent>
    </Card>
  )
}
