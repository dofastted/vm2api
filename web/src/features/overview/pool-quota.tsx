import { useEffect, useState } from 'react'
import type { Vm } from '@/types/panel-vm'
import { statusColorForPct } from '@/lib/fable-status'
import { fmtCountdown, fmtUsd } from '@/lib/format'
import { poolQuota, type PoolWindow } from '@/lib/pool-quota'
import { useIsMobile } from '@/hooks/use-mobile'
import { useNow } from '@/hooks/use-now'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { BottomSheet } from '@/features/mobile/bottom-sheet'
import { PanelCard } from '@/features/overview/panel-card'

/**
 * 单凭证竖条：高度 = 已用比例，颜色走 `statusColorForPct` 三档阈值
 * （健康是默认绿，异常才升 caution/warn/bad）。未探测的凭证画虚线空段——
 * 计容量但不冒充「确认可用」。
 */
function SegBar({
  usedPct,
  probed,
  name,
  lifetimeCost,
  live,
  delayMs,
}: {
  usedPct: number
  probed: boolean
  name: string
  lifetimeCost: number
  live: boolean
  delayMs: number
}) {
  const [open, setOpen] = useState(false)
  const cost =
    lifetimeCost > 0 ? ` · 全周期总消耗 ${fmtUsd(lifetimeCost, 2)}` : ''
  const label = probed
    ? `${name} · 已用 ${usedPct.toFixed(0)}%${cost}`
    : `${name} · 未探测${cost}`
  if (!probed) {
    return (
      <Tooltip open={open} onOpenChange={setOpen}>
        <TooltipTrigger asChild>
          <button
            type='button'
            aria-label={label}
            onClick={() => setOpen((o) => !o)}
            className='relative h-full min-w-1 flex-1 cursor-pointer rounded-[2px] border border-dashed border-[color:var(--status-none)] opacity-60 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:inset-x-0 pointer-coarse:after:-inset-y-1'
            style={{ maxWidth: 18 }}
          />
        </TooltipTrigger>
        <TooltipContent className='text-xs'>{label}</TooltipContent>
      </Tooltip>
    )
  }
  const scale = Math.max(0, Math.min(1, usedPct / 100))
  return (
    <Tooltip open={open} onOpenChange={setOpen}>
      <TooltipTrigger asChild>
        <button
          type='button'
          aria-label={label}
          onClick={() => setOpen((o) => !o)}
          className='relative h-full min-w-1 flex-1 cursor-pointer overflow-hidden rounded-[2px] bg-muted focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:inset-x-0 pointer-coarse:after:-inset-y-1'
          style={{ maxWidth: 18 }}
        >
          <i
            aria-hidden='true'
            className='absolute inset-x-0 bottom-0 block h-full origin-bottom transition-transform duration-200 ease-[cubic-bezier(0.16,1,0.3,1)] motion-reduce:transition-none'
            style={{
              transform: `scaleY(${live ? scale : 0})`,
              background: statusColorForPct(usedPct),
              transitionDelay: `${delayMs}ms`,
            }}
          />
        </button>
      </TooltipTrigger>
      <TooltipContent className='text-xs'>{label}</TooltipContent>
    </Tooltip>
  )
}

/**
 * 手机上的分段条：一根条只有几像素宽，手指点不准，所以整组是一个按钮，
 * 点开按账号列出用量和重置时间。
 */
function MobileSegs({ win, now }: { win: PoolWindow; now: number }) {
  const [open, setOpen] = useState(false)
  return (
    <>
      <button
        type='button'
        className='mt-2 flex w-full flex-col gap-1 text-[color:var(--primary)]'
        onClick={() => setOpen(true)}
      >
        <span
          aria-hidden
          className='flex h-9 w-full items-stretch gap-[2px] overflow-hidden'
        >
          {win.segs.map((s) => (
            <i
              key={s.id}
              className={
                s.probed
                  ? 'relative min-w-0.5 flex-1 overflow-hidden rounded-[2px] bg-muted'
                  : 'min-w-0.5 flex-1 rounded-[2px] border border-dashed border-[color:var(--status-none)]'
              }
              style={{ maxWidth: 18 }}
            >
              {s.probed ? (
                <i
                  className='absolute inset-x-0 bottom-0'
                  style={{
                    height: `${Math.max(0, Math.min(100, s.usedPct))}%`,
                    background: statusColorForPct(s.usedPct),
                  }}
                />
              ) : null}
            </i>
          ))}
        </span>
        <span className='py-1 text-start text-xs font-medium'>
          看每个账号的用量
          <span className='sr-only'>：{win.label}</span>
        </span>
      </button>
      <BottomSheet
        open={open}
        onOpenChange={setOpen}
        title={win.label}
        description={`${win.capacity} 个账号，用得多的排前面`}
      >
        <ul className='m-body divide-y'>
          {win.segs.map((s) => (
            <li key={s.id} className='py-2.5 text-sm'>
              <div className='flex items-baseline justify-between gap-3'>
                <b className='min-w-0 font-medium break-all'>{s.name}</b>
                <span
                  className='shrink-0 font-semibold tabular-nums'
                  style={
                    s.probed
                      ? { color: statusColorForPct(s.usedPct) }
                      : undefined
                  }
                >
                  {s.probed ? `已用 ${s.usedPct.toFixed(0)}%` : '未探测'}
                </span>
              </div>
              <p className='mt-0.5 text-xs text-muted-foreground tabular-nums'>
                {[
                  s.resetAt > now && `${fmtCountdown(s.resetAt - now)} 后重置`,
                  s.lifetimeCost > 0 &&
                    `全周期总消耗 ${fmtUsd(s.lifetimeCost, 2)}`,
                ]
                  .filter(Boolean)
                  .join(' · ') || '没有重置时间'}
              </p>
            </li>
          ))}
        </ul>
      </BottomSheet>
    </>
  )
}

function WindowCell({
  win,
  live,
  now,
}: {
  win: PoolWindow
  live: boolean
  now: number
}) {
  const [resetTipOpen, setResetTipOpen] = useState(false)
  const isMobile = useIsMobile()
  const usedPoolPct = 100 - win.remainPct
  // 最早的未来重置 = 池容量下一次回血的时刻。已到点未刷新的不选，
  // 免得倒计时钉死在 0；后端刷新窗口后自然跳到下一张。
  const next = win.segs.reduce<{ at: number; name: string } | null>(
    (best, s) =>
      s.resetAt > now && (!best || s.resetAt < best.at)
        ? { at: s.resetAt, name: s.name }
        : best,
    null
  )
  // 池级数字只在逼近耗尽时着色——健康是默认，不需要颜色。
  const valueColor =
    win.capacity && usedPoolPct >= 85
      ? statusColorForPct(usedPoolPct)
      : undefined
  const resetText = next ? `最早重置 ${fmtCountdown(next.at - now)}` : ''
  const resetDetail = next
    ? `${next.name} · ${new Date(next.at).toLocaleString()}`
    : ''
  return (
    <div className='min-w-0 bg-card px-4 py-3'>
      <div className='flex items-baseline justify-between gap-2'>
        <span className='text-xs text-muted-foreground'>{win.label}</span>
        {win.capacity ? (
          <span
            className='text-sm font-semibold tabular-nums'
            style={{ color: valueColor }}
          >
            剩余 {win.remainPct.toFixed(0)}%
          </span>
        ) : null}
      </div>
      <div
        className='mt-0.5 text-[20px] leading-tight font-semibold tracking-tight tabular-nums'
        style={valueColor ? { color: valueColor } : undefined}
      >
        {win.capacity ? (
          <>
            {win.remainAccounts.toFixed(1)}
            <small className='ml-1 text-[13px] font-medium text-muted-foreground'>
              / {win.capacity} 账号
            </small>
          </>
        ) : (
          '—'
        )}
      </div>
      {win.capacity ? (
        <>
          <div className='mt-0.5 flex flex-wrap items-baseline justify-between gap-x-2 text-xs text-muted-foreground tabular-nums'>
            <span>已耗 {win.usedAccounts.toFixed(1)} 账号当量</span>
            {next ? (
              <Tooltip open={resetTipOpen} onOpenChange={setResetTipOpen}>
                <TooltipTrigger asChild>
                  <button
                    type='button'
                    onClick={() => setResetTipOpen((o) => !o)}
                    aria-label={`${resetText}（${resetDetail}）`}
                    className='relative cursor-help rounded-xs underline decoration-dotted underline-offset-2 hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:inset-x-0 pointer-coarse:after:-inset-y-2'
                  >
                    {resetText}
                  </button>
                </TooltipTrigger>
                <TooltipContent
                  side='bottom'
                  collisionPadding={8}
                  className='max-w-[calc(100vw-1rem)] text-xs break-words'
                >
                  {resetDetail}
                </TooltipContent>
              </Tooltip>
            ) : null}
          </div>
          {isMobile ? (
            <MobileSegs win={win} now={now} />
          ) : (
            <div
              role='group'
              aria-label={`${win.label} 剩余 ${win.remainPct.toFixed(0)}%，已耗 ${win.usedAccounts.toFixed(1)} / ${win.capacity} 账号`}
              className='mt-2 flex h-9 items-stretch gap-[2px]'
            >
              {win.segs.map((s, i) => (
                <SegBar
                  key={s.id}
                  usedPct={s.usedPct}
                  probed={s.probed}
                  lifetimeCost={s.lifetimeCost}
                  name={
                    s.resetAt > now
                      ? `${s.name} · 重置 ${fmtCountdown(s.resetAt - now)}`
                      : s.name
                  }
                  live={live}
                  delayMs={Math.min(i * 5, 50)}
                />
              ))}
            </div>
          )}
        </>
      ) : (
        <>
          <div className='mt-0.5 text-[11px] text-muted-foreground'>
            {win.key === 'fable' ? '无 Fable 窗口数据' : '暂无有效凭证'}
          </div>
          <div aria-hidden className='mt-2 h-9' />
        </>
      )}
    </div>
  )
}

/**
 * 号池三窗口（5h / 7d / Fable）总额度。容量按「有效凭证」全量计
 * （每张 = 1 个满窗口，含调度关 / 冷却 / 限制中——额度真实存在），
 * 消耗逐凭证相加；无效 / 过期 / revoke 不计入。口径与 KPI「可用账号」
 * 同源（都走 accountUsable，凭证有效=可用）；Fable 按套餐窗口或上游返回的窗口计入。
 * 竖条一凭证一段、按已用降序——风险集中在最左侧，值班扫一眼即得。
 */
export function PoolQuota({ vms }: { vms: Vm[] }) {
  const { windows, eligible, withToken } = poolQuota(vms)
  const now = useNow()
  // 首帧后再放开高度，让分段条从 0 涨到实际用量；数据刷新时同一 transition 平滑跟随。
  const [live, setLive] = useState(false)
  useEffect(() => {
    const id = requestAnimationFrame(() => setLive(true))
    return () => cancelAnimationFrame(id)
  }, [])
  return (
    <PanelCard
      title='号池额度'
      meta={`${eligible} 张有效凭证 / 共 ${withToken} · 无效与 revoke 不计`}
    >
      <div className='grid gap-px bg-border/60 sm:grid-cols-3'>
        {windows.map((w) => (
          <WindowCell key={w.key} win={w} live={live} now={now} />
        ))}
      </div>
    </PanelCard>
  )
}
