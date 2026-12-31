import {
  type ComponentProps,
  type ReactNode,
  memo,
  useRef,
  useState,
} from 'react'
import { Link } from '@tanstack/react-router'
import type { ProxyPoolRow } from '@/types/panel-proxy'
import type { Vm, VmProxySnap } from '@/types/panel-vm'
// 与 vendor-icons.tsx 同一套深导入：Mono 版是 currentColor，能压在品牌色底上。
import AnthropicMark from '@lobehub/icons/es/Anthropic/components/Mono'
import {
  Activity,
  ChevronDown,
  Copy,
  Ellipsis,
  Globe,
  Loader2,
  Lock,
  Network,
  Pencil,
  Power,
  Trash2,
  TriangleAlert,
} from 'lucide-react'
import { fmtAgo } from '@/lib/format'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { StatusMark } from '@/components/status-mark'
import { geminiSeatsOf, type GeminiSeats } from '../import/gemini-operations'
import { anthropicBadgeView } from './proxy-anthropic'
import { codexIds } from './proxy-batch-model'
import { ProxyBindPicker } from './proxy-bind-picker'
import { geminiReferences, proxyTakesGemini } from './proxy-gemini-seats'
import { type ProxyHover, useProxyHovered } from './proxy-hover'
import { proxySchemeText } from './proxy-scheme'
import {
  LOCAL_PROXY_HINT,
  localProxyExitText,
  localProxyFitsNode,
  localProxyProbeText,
  proxyBindLimit,
  proxyBindable,
  proxyBoundIds,
  proxyHealthKey,
  proxyHostText,
  proxyIsInvalid,
  proxyIsLocal,
} from './proxy-sort'
import {
  proxyFieldClass,
  proxyLatencyTone,
  proxySignalBars,
  proxyStatusTone,
} from './proxy-tone'
import { VM_DRAG_TYPE, VmChip } from './vm-chip'

/** 测通 / 测 Anthropic / 测地理 / 启停 / 绑定只有管理员能调；不给对应回调就不显示入口。 */
export type ProxyRowActions = {
  onProbe?: (id: string) => void
  onAnthropicProbe?: (id: string) => void
  onGeo?: (id: string) => void
  onCopy: (id: string) => void
  onEdit: (id: string) => void
  onToggleEnabled?: (proxy: VmProxySnap) => void
  onDelete: (id: string) => void
  onBind?: (id: string, vmId: string) => void
  onUnbind?: (id: string, vmId: string) => void
  onVmDragChange: (vmId: string) => void
}

/** 各类进行中的请求落在哪一行，用于行内转圈而不是整表禁用。 */
export type ProxyRowPending = {
  probe: string
  anthropic: string
  geo: string
  copy: string
  toggle: string
  /** 绑定 / 解绑会重载槽位，进行中时全表的绑定入口一起锁住，避免同一槽位并发换绑。 */
  binding: boolean
}

/**
 * 表头与每一行共用的列模板。列表容器宽于 `@3xl` 才对齐成表格；更窄时行退回
 * 两行的卡片排布，表头隐藏、改用工具条里的排序下拉。
 * Anthropic 列在 `@3xl`–`@5xl` 之间只留 36px 放图标（含偏慢三角）（读数在悬停提示与 aria-label 里），
 * 宽于 `@5xl` 才放开 80px 显示读数；徽章文字的显隐用 `ANTHROPIC_TEXT_CLS` 与之对齐。
 * 表头和每一行是各自独立的网格：最后的操作列必须是定宽（行里是测通 + 菜单两个 28px 按钮），
 * 写成 `auto` 时表头那格是 0 宽、行里约 56px，fr 列分到的宽度不同，整行内容就比表头往左错开。
 */
export const PROXY_ROW_GRID =
  '@3xl/plist:grid @3xl/plist:grid-cols-[minmax(0,1.5fr)_minmax(0,0.9fr)_68px_72px_36px_210px_minmax(0,1.3fr)_56px] @5xl/plist:grid-cols-[minmax(0,1.5fr)_minmax(0,0.9fr)_68px_72px_80px_210px_minmax(0,1.3fr)_56px] @3xl/plist:items-center @3xl/plist:gap-x-3'

export const PROXY_ROW_GRID_SELECT =
  '@3xl/plist:grid @3xl/plist:grid-cols-[20px_minmax(0,1.5fr)_minmax(0,0.9fr)_68px_72px_36px_210px_minmax(0,1.3fr)_56px] @5xl/plist:grid-cols-[20px_minmax(0,1.5fr)_minmax(0,0.9fr)_68px_72px_80px_210px_minmax(0,1.3fr)_56px] @3xl/plist:items-center @3xl/plist:gap-x-3'

/** 行内最多铺几片槽位，再多折成「+N」，展开后看全。 */
const INLINE_CHIPS = 2

function blockedReasonText(proxy: VmProxySnap): string {
  return proxy.blocked_reason === 'ipv6_disabled'
    ? 'IPv6 出口已关闭'
    : '受策略限制'
}

function TooltipActionButton({
  disabledReason,
  tip,
  children,
  ...btnProps
}: ComponentProps<typeof Button> & {
  disabledReason?: string
  tip: string
  children: ReactNode
}) {
  const button = (
    <Button
      {...btnProps}
      disabled={Boolean(disabledReason) || btnProps.disabled}
    >
      {children}
    </Button>
  )
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        {disabledReason ? (
          <span
            tabIndex={0}
            className='inline-flex rounded-md focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
          >
            {button}
          </span>
        ) : (
          button
        )}
      </TooltipTrigger>
      <TooltipContent>{disabledReason || tip}</TooltipContent>
    </Tooltip>
  )
}

/**
 * 一条代理一行：只放找节点时要扫的东西（名称、地区、状态、延迟、槽位绑定、绑了谁），
 * 单行约 40px。地址细节、错误、地理全文、全部操作在点名称展开的详情里。
 */
export const ProxyRow = memo(function ProxyRow({
  gemini,
  proxy,
  vms,
  vmById,
  ownerOf,
  poolLimit,
  hover,
  dragVm,
  pending,
  actions,
  selected,
  onToggleSelect,
  rowRef,
  dataIndex,
  rowIndex,
}: {
  proxy: ProxyPoolRow
  vms: Vm[]
  vmById: Map<string, Vm>
  ownerOf: Map<string, VmProxySnap>
  poolLimit: number
  hover: ProxyHover
  /** 正在被拖动的槽位 id，空串表示没有拖动。 */
  dragVm: string
  pending: ProxyRowPending
  actions: ProxyRowActions
  selected?: boolean
  onToggleSelect?: (id: string, shiftKey?: boolean) => void
  gemini?: GeminiSeats | null
  rowRef?: (el: HTMLLIElement | null) => void
  dataIndex?: number
  rowIndex?: number
}) {
  const id = proxy.id || ''
  const { onBind, onUnbind, onProbe } = actions
  const lit = useProxyHovered(hover, id)
  const [over, setOver] = useState(false)
  const [open, setOpen] = useState(false)
  const ids = proxyBoundIds(proxy)
  const codex = proxy.bound_codex_count ?? codexIds(proxy, vmById).size
  const claude = proxy.bound_claude_count ?? Math.max(0, ids.length - codex)
  const env = gemini && geminiSeatsOf(id, gemini)
  const limit = proxyBindLimit(proxy, poolLimit)
  const health = proxyHealthKey(proxy)
  const dead = proxyIsInvalid(proxy) && !proxy.blocked_reason
  const local = proxyIsLocal(proxy)
  const bindable = proxyBindable(proxy)
  const free = Math.max(0, limit - ids.length)
  const error =
    proxy.last_error && !proxy.blocked_reason ? proxy.last_error : ''
  // 本地代理只接它所在 VPS 上的槽位。
  const accepts =
    !!onBind &&
    !!dragVm &&
    bindable &&
    free > 0 &&
    !ids.includes(dragVm) &&
    localProxyFitsNode(proxy, vmById.get(dragVm)?.node_id ?? null) &&
    !pending.binding
  const alreadyHere = !!dragVm && ids.includes(dragVm)
  const detailId = `proxy-detail-${id}`
  const name = local
    ? proxyHostText(proxy)
    : proxy.label || proxyHostText(proxy)
  const sub = local
    ? `${LOCAL_PROXY_HINT} · ${localProxyExitText(proxy)}`
    : proxy.label
      ? proxyHostText(proxy)
      : ''
  const hidden = Math.max(0, ids.length - INLINE_CHIPS)
  const shiftPressedRef = useRef(false)

  const selectable = Boolean(onToggleSelect)

  return (
    <li
      ref={rowRef}
      id={`proxy-row-${id}`}
      role='none'
      data-index={dataIndex}
      data-selected={selectable && selected ? 'true' : undefined}
      onMouseEnter={() => hover.set(id)}
      onMouseLeave={() => hover.set('')}
      onDragOver={(e) => {
        if (!accepts || !e.dataTransfer.types.includes(VM_DRAG_TYPE)) return
        e.preventDefault()
        e.dataTransfer.dropEffect = 'move'
        if (!over) setOver(true)
      }}
      onDragLeave={(e) => {
        if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
          setOver(false)
        }
      }}
      onDrop={(e) => {
        setOver(false)
        actions.onVmDragChange('')
        const vmId = e.dataTransfer.getData(VM_DRAG_TYPE)
        if (!accepts || !vmId || !onBind) return
        e.preventDefault()
        onBind(id, vmId)
      }}
      className={cn(
        'scroll-mt-24 transition-[background-color,opacity,box-shadow] duration-200',
        dead && 'bg-red-1/60',
        lit && !dragVm && 'bg-accent/40',
        open && !lit && 'bg-muted/25',
        selectable &&
          selected &&
          !over &&
          'bg-primary/[0.06] shadow-[inset_2px_0_0_var(--primary)]',
        dragVm && !accepts && !alreadyHere && 'opacity-40',
        accepts &&
          'shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--primary)_35%,transparent)]',
        over && 'bg-primary/8 shadow-[inset_0_0_0_2px_var(--primary)]'
      )}
    >
      <div
        role='row'
        aria-rowindex={rowIndex}
        className={cn(
          'flex min-h-10 flex-wrap items-center gap-x-3 gap-y-1.5 px-4 py-1.5 pointer-coarse:min-h-12 pointer-coarse:py-2.5',
          selectable ? PROXY_ROW_GRID_SELECT : PROXY_ROW_GRID
        )}
      >
        {onToggleSelect ? (
          <div
            role='cell'
            className='flex shrink-0 items-center justify-center'
          >
            <Checkbox
              checked={Boolean(selected)}
              aria-label={`选择 ${name}`}
              className='relative after:absolute after:top-1/2 after:left-1/2 after:min-h-6 after:min-w-6 after:-translate-x-1/2 after:-translate-y-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-[55%]'
              onPointerDown={(e) => {
                shiftPressedRef.current = e.shiftKey
              }}
              onKeyDown={(e) => {
                shiftPressedRef.current = e.shiftKey
              }}
              onCheckedChange={() => {
                const shift = shiftPressedRef.current
                shiftPressedRef.current = false
                onToggleSelect(id, shift)
              }}
            />
          </div>
        ) : null}
        <div
          role='cell'
          className={cn(
            'min-w-0 @3xl/plist:basis-auto',
            selectable
              ? 'basis-[calc(100%-32px)] max-md:basis-[calc(100%-136px)]'
              : 'basis-full max-md:basis-[calc(100%-104px)]'
          )}
        >
          <button
            type='button'
            aria-expanded={open}
            aria-controls={open ? detailId : undefined}
            onClick={() => setOpen((v) => !v)}
            title={open ? '收起详情' : '展开详情'}
            className='group/name flex w-full min-w-0 items-center gap-2 rounded-sm text-start focus-visible:outline-2 focus-visible:outline-ring max-md:flex-wrap max-md:content-center max-md:gap-y-0.5'
          >
            <ChevronDown
              aria-hidden='true'
              className={cn(
                'size-3.5 shrink-0 text-muted-foreground/60 transition-transform duration-200 group-hover/name:text-foreground',
                !open && '-rotate-90'
              )}
            />
            <span
              className={cn(
                'min-w-0 shrink truncate text-[13px] font-medium group-hover/name:underline group-hover/name:underline-offset-2 max-md:max-w-[calc(100%-56px)] max-md:text-sm max-md:break-all max-md:whitespace-normal',
                !proxy.label && !local && 'field-host'
              )}
            >
              {name}
            </span>
            {sub ? (
              <span
                className={cn(
                  'min-w-0 flex-1 truncate text-[11px] text-muted-foreground max-md:order-1 max-md:basis-full max-md:ps-[22px]',
                  !local && 'field-host'
                )}
              >
                {sub}
              </span>
            ) : (
              <span className='flex-1' />
            )}
            {proxy.has_auth ? (
              <Lock
                role='img'
                className='size-3 shrink-0 text-muted-foreground'
                aria-label='已配账密'
              />
            ) : null}
            {error ? (
              <TriangleAlert
                role='img'
                className={cn(
                  'size-3.5 shrink-0',
                  dead
                    ? 'text-[color:var(--status-bad)]'
                    : 'text-[color:var(--status-warn)]'
                )}
                aria-label={`最近错误：${error}`}
              />
            ) : null}
          </button>
        </div>

        <div role='cell' className='min-w-0 max-md:order-2 max-md:ps-[22px]'>
          <GeoText proxy={proxy} local={local} />
        </div>

        <div role='cell' className='max-md:order-2'>
          <StatusMark tone={proxyStatusTone(proxy)} />
        </div>

        <div role='cell' className='max-md:order-2'>
          <Latency proxy={proxy} local={local} />
        </div>

        <div role='cell' className='max-md:order-2'>
          <AnthropicBadge proxy={proxy} pending={pending.anthropic === id} />
        </div>

        <div
          role='cell'
          className='grid min-w-[205px] grid-cols-[1fr_auto] items-center gap-x-2 gap-y-1 text-xs tabular-nums max-md:order-3 max-md:basis-full max-md:ps-[22px]'
        >
          <span className='whitespace-nowrap'>
            Claude <b>{claude}</b> · Codex <b>{codex}</b>
          </span>
          <span
            aria-label={`Claude 和 Codex 共用 ${ids.length} / ${limit}`}
            className='text-end whitespace-nowrap text-muted-foreground'
          >
            {ids.length}/{limit} · {bindable ? `余 ${free}` : '不可绑'}
          </span>
          <span>
            Gemini{' '}
            {env && (proxyTakesGemini(proxy) || env.used > 0) ? (
              <b>{env.used}</b>
            ) : null}
          </span>
          <span className='text-end whitespace-nowrap text-muted-foreground'>
            {!proxyTakesGemini(proxy)
              ? '不支持'
              : !env
                ? '占用未知'
                : `${env.used}/${env.limit} · ${bindable && proxy.status !== 'fail' ? `余 ${env.free}` : '不可绑'}`}
          </span>
        </div>

        {/* 空间不够时在格内换行，避免链接被压成 0 宽或解绑覆盖 +N / 绑定按钮。
            手机上不铺槽位，绑了谁和绑定入口都在展开的详情里。 */}
        <div
          role='cell'
          className='flex min-w-[180px] flex-1 flex-wrap items-center gap-1.5 max-md:hidden @3xl/plist:min-w-0 pointer-coarse:gap-5 pointer-coarse:pe-2'
        >
          {ids.slice(0, INLINE_CHIPS).map((vmId) => (
            <VmChip
              key={vmId}
              compact
              vm={vmById.get(vmId)}
              vmId={vmId}
              tone={dead ? 'bad' : 'ok'}
              disabled={pending.binding || !onBind}
              onUnbind={onUnbind ? () => onUnbind(id, vmId) : undefined}
              onDragChange={actions.onVmDragChange}
            />
          ))}
          {env?.ids.slice(0, 1).map((e) => (
            <Link
              key={e}
              to='/import'
              search={{ tab: 'gemini' }}
              className='max-w-full truncate rounded-md border px-1.5 py-0.5 text-xs hover:underline'
            >
              {gemini?.names.get(e) || e}
              {env.ids.length > 1 ? ` +${env.ids.length - 1}` : ''}
            </Link>
          ))}
          {hidden ? (
            <button
              type='button'
              onClick={() => setOpen(true)}
              aria-label={`还有 ${hidden} 台，展开查看`}
              className='relative inline-flex h-6 shrink-0 items-center rounded-md bg-muted px-1.5 text-xs text-muted-foreground tabular-nums transition-colors hover:text-foreground pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'
            >
              +{hidden}
            </button>
          ) : null}
          {over ? (
            <span className='inline-flex h-6 shrink-0 items-center rounded-md border border-dashed border-primary px-2 text-xs text-primary'>
              松开绑定
            </span>
          ) : onBind && bindable && free > 0 ? (
            <ProxyBindPicker
              compact
              vms={vms}
              boundHere={ids}
              ownerOf={ownerOf}
              free={free}
              disabled={pending.binding}
              onBind={(vmId) => onBind(id, vmId)}
            />
          ) : !ids.length ? (
            <span className='truncate text-xs text-muted-foreground'>
              {!bindable ? (health === 'off' ? '已禁用' : '已失效') : '无空位'}
            </span>
          ) : null}
        </div>

        <div
          role='cell'
          className='ms-auto flex shrink-0 items-center gap-0.5 max-md:order-1 max-md:gap-1 @3xl/plist:ms-0 md:pointer-coarse:gap-4'
        >
          {onProbe ? (
            <TooltipActionButton
              size='icon'
              variant='ghost'
              className='size-7'
              onClick={() => onProbe(id)}
              loading={pending.probe === id}
              aria-label={`测通 ${name}`}
              disabledReason={
                proxy.blocked_reason
                  ? `测通不可用：${blockedReasonText(proxy)}`
                  : undefined
              }
              tip='测通：只测 SOCKS TCP，不打 Anthropic'
            >
              <Activity aria-hidden='true' />
            </TooltipActionButton>
          ) : null}
          <RowMenu
            proxy={proxy}
            name={name}
            local={local}
            pending={pending}
            actions={actions}
          />
        </div>
      </div>

      {open ? (
        <div role='row'>
          <div role='cell'>
            <ProxyDetail
              id={detailId}
              proxy={proxy}
              gemini={gemini}
              vms={vms}
              vmById={vmById}
              ownerOf={ownerOf}
              ids={ids}
              free={free}
              bindable={bindable}
              dead={dead}
              local={local}
              error={error}
              pending={pending}
              actions={actions}
            />
          </div>
        </div>
      ) : null}
    </li>
  )
})

function ProxyMenuItems({
  proxy,
  id,
  local,
  actions,
  includeAnthropic = false,
  includeCopy = false,
}: {
  proxy: VmProxySnap
  id: string
  local: boolean
  actions: ProxyRowActions
  includeAnthropic?: boolean
  includeCopy?: boolean
}) {
  const { onGeo, onAnthropicProbe, onToggleEnabled } = actions
  const safeTop =
    (includeAnthropic && !!onAnthropicProbe) ||
    !!onGeo ||
    !local ||
    (!!onToggleEnabled && proxy.enabled === false)
  return (
    <>
      {includeAnthropic && onAnthropicProbe ? (
        <DropdownMenuItem
          disabled={!anthropicCheckable(proxy)}
          onSelect={() => onAnthropicProbe(id)}
        >
          <Network />测 Anthropic
        </DropdownMenuItem>
      ) : null}
      {onGeo ? (
        <DropdownMenuItem
          disabled={!!proxy.blocked_reason}
          onSelect={() => onGeo(id)}
        >
          <Globe />
          测地理
        </DropdownMenuItem>
      ) : null}
      {local ? null : (
        <>
          {includeCopy ? (
            <DropdownMenuItem onSelect={() => actions.onCopy(id)}>
              <Copy />
              复制地址（含账密）
            </DropdownMenuItem>
          ) : null}
          <DropdownMenuItem onSelect={() => actions.onEdit(id)}>
            <Pencil />
            编辑 / 改名
          </DropdownMenuItem>
        </>
      )}
      {onToggleEnabled && proxy.enabled === false ? (
        <DropdownMenuItem onSelect={() => onToggleEnabled(proxy)}>
          <Power />
          启用代理
        </DropdownMenuItem>
      ) : null}
      {safeTop ? <DropdownMenuSeparator /> : null}
      {onToggleEnabled && proxy.enabled !== false ? (
        <DropdownMenuItem
          variant='destructive'
          onSelect={() => onToggleEnabled(proxy)}
        >
          <Power />
          禁用代理
        </DropdownMenuItem>
      ) : null}
      <DropdownMenuItem
        variant='destructive'
        onSelect={() => actions.onDelete(id)}
      >
        <Trash2 />
        删除代理
      </DropdownMenuItem>
    </>
  )
}

function RowMenu({
  proxy,
  name,
  local,
  pending,
  actions,
}: {
  proxy: VmProxySnap
  name: string
  local: boolean
  pending: ProxyRowPending
  actions: ProxyRowActions
}) {
  const id = proxy.id || ''
  return (
    <DropdownMenu>
      <Tooltip>
        <TooltipTrigger asChild>
          <DropdownMenuTrigger asChild>
            <Button
              size='icon'
              variant='ghost'
              className='size-7'
              aria-label={`更多操作 ${name}`}
              loading={
                pending.geo === id ||
                pending.anthropic === id ||
                pending.copy === id ||
                pending.toggle === id
              }
            >
              <Ellipsis aria-hidden='true' />
            </Button>
          </DropdownMenuTrigger>
        </TooltipTrigger>
        <TooltipContent>更多操作</TooltipContent>
      </Tooltip>
      <DropdownMenuContent align='end' className='w-44'>
        <ProxyMenuItems
          proxy={proxy}
          id={id}
          local={local}
          actions={actions}
          includeAnthropic
          includeCopy
        />
      </DropdownMenuContent>
    </DropdownMenu>
  )
}

/**
 * 展开详情：行里省掉的全部信息与绑定管理。不重复行内已有的状态 / 延迟 / 槽位绑定读数。
 * 导出只为让测试在不点开行的情况下直接渲染它。
 */
export function ProxyDetail({
  id,
  proxy,
  gemini,
  vms,
  vmById,
  ownerOf,
  ids,
  free,
  bindable,
  dead,
  local,
  error,
  pending,
  actions,
}: {
  id: string
  proxy: VmProxySnap
  gemini?: GeminiSeats | null
  vms: Vm[]
  vmById: Map<string, Vm>
  ownerOf: Map<string, VmProxySnap>
  ids: string[]
  free: number
  bindable: boolean
  dead: boolean
  local: boolean
  error: string
  pending: ProxyRowPending
  actions: ProxyRowActions
}) {
  const pxId = proxy.id || ''
  const environments = geminiReferences(pxId, gemini)
  const inactive = new Set(gemini?.inactive.get(pxId))
  const { onBind, onUnbind, onGeo, onAnthropicProbe } = actions
  const geo = proxy.geo
  const anthropic = anthropicBadgeView(proxy)
  // 本地代理一台 VPS 一条：绑定入口只列这台机器上的槽位。
  const pickable = local
    ? vms.filter((vm) => localProxyFitsNode(proxy, vm.node_id ?? null))
    : vms
  const chip = (vmId: string) => (
    <VmChip
      key={vmId}
      vm={vmById.get(vmId)}
      vmId={vmId}
      tone={dead ? 'bad' : 'ok'}
      disabled={pending.binding || !onBind}
      onUnbind={onUnbind ? () => onUnbind(pxId, vmId) : undefined}
      onDragChange={actions.onVmDragChange}
    />
  )
  return (
    <div
      id={id}
      className='mx-4 mb-2.5 space-y-3 rounded-lg border bg-background/60 px-4 py-3 text-xs'
    >
      <dl className='grid gap-x-6 gap-y-2.5 sm:grid-cols-[auto_minmax(0,1fr)]'>
        {environments.length > 0 && (
          <DetailField label='Gemini'>
            <ul className='flex flex-wrap gap-x-4 gap-y-1'>
              {environments.map((envId) => (
                <li key={envId} className='break-all'>
                  <Link
                    to='/import'
                    search={{ tab: 'gemini' }}
                    className='underline'
                  >
                    {gemini?.names.get(envId) || envId}
                  </Link>
                  {inactive.has(envId) && (
                    <span className='text-muted-foreground'>
                      （已停用，不占名额）
                    </span>
                  )}
                </li>
              ))}
            </ul>
          </DetailField>
        )}
        <DetailField label='地址'>
          <span className='field-host'>{proxyHostText(proxy)}</span>
          {local ? (
            <span className='text-muted-foreground'>
              {' '}
              · {LOCAL_PROXY_HINT}，{localProxyExitText(proxy)}
              ，绑定额度按这台 VPS 单独计
            </span>
          ) : null}
          <span className='text-muted-foreground'>
            {local ? '' : ` · ${proxySchemeText(proxy.scheme)}`}
            {proxy.has_auth ? ' · 有账密' : ' · 无账密'}
            {proxy.address_family === 6 ? ' · IPv6' : ''}
          </span>
        </DetailField>
        <DetailField label='出口'>
          {geo?.country || geo?.timezone ? (
            <span>
              {[geo.country || geo.country_code, geo.city, geo.timezone]
                .filter(Boolean)
                .join(' · ')}
              <span className='text-muted-foreground'>
                {[geo.isp, geo.ip].filter(Boolean).length
                  ? ` · ${[geo.isp, geo.ip].filter(Boolean).join(' · ')}`
                  : ''}
                {local ? ` · ${localProxyProbeText(proxy)}` : ''}
              </span>
            </span>
          ) : (
            <span className='text-muted-foreground'>
              {geo?.error ? `地理检测失败：${geo.error}` : '地理未检测'}
            </span>
          )}
        </DetailField>
        <DetailField label='探测'>
          <span className='text-muted-foreground'>
            {proxy.last_probe_at
              ? `${fmtAgo(proxy.last_probe_at)}探测`
              : '还没探测过'}
          </span>
          {error ? (
            <span
              className={cn(
                'field-host block break-all',
                dead
                  ? 'text-[color:var(--status-bad)]'
                  : 'text-[color:var(--status-warn)]'
              )}
            >
              {error}
              {Number(proxy.consecutive_failures) > 1
                ? ` · 连续 ${proxy.consecutive_failures} 次`
                : ''}
            </span>
          ) : null}
        </DetailField>
        <DetailField label='Anthropic'>
          <span
            className={cn(
              anthropic.kind === 'failed'
                ? 'text-red-3'
                : 'text-muted-foreground'
            )}
          >
            {anthropic.title}
          </span>
        </DetailField>
        <DetailField label='已绑槽位'>
          <div className='space-y-1.5 pointer-coarse:space-y-4'>
            <div className='flex flex-wrap items-center gap-1.5 max-md:gap-2 md:pointer-coarse:gap-5'>
              {ids.map(chip)}
              {!ids.length ? (
                <span className='text-muted-foreground'>还没有绑定槽位</span>
              ) : null}
            </div>
            {!onBind ? null : bindable && free > 0 ? (
              <ProxyBindPicker
                vms={pickable}
                boundHere={ids}
                ownerOf={ownerOf}
                free={free}
                disabled={pending.binding}
                onBind={(vmId) => onBind(pxId, vmId)}
              />
            ) : (
              <p className='text-muted-foreground'>
                {!bindable
                  ? proxyHealthKey(proxy) === 'off'
                    ? '已禁用，不接新槽位'
                    : '已失效，不接新槽位'
                  : '已满，不接新槽位；把槽位拖到别的代理行可以换绑'}
              </p>
            )}
          </div>
        </DetailField>
      </dl>
      <div className='flex flex-wrap items-center gap-1.5'>
        {onAnthropicProbe ? (
          anthropicCheckable(proxy) ? (
            <Button
              size='sm'
              variant='outline'
              className='h-7 text-xs'
              onClick={() => onAnthropicProbe(pxId)}
              loading={pending.anthropic === pxId}
            >
              <Network aria-hidden='true' />测 Anthropic
            </Button>
          ) : (
            <TooltipActionButton
              size='sm'
              variant='outline'
              className='h-7 text-xs'
              disabledReason={`暂不支持测 Anthropic：${blockedReasonText(proxy)}`}
              tip=''
            >
              <Network aria-hidden='true' />测 Anthropic
            </TooltipActionButton>
          )
        ) : null}
        {!local ? (
          <Button
            size='sm'
            variant='outline'
            className='h-7 text-xs'
            onClick={() => actions.onCopy(pxId)}
            loading={pending.copy === pxId}
          >
            <Copy aria-hidden='true' />
            复制地址
          </Button>
        ) : onGeo ? (
          proxy.blocked_reason ? (
            <TooltipActionButton
              size='sm'
              variant='outline'
              className='h-7 text-xs'
              disabledReason={`测地理不可用：${blockedReasonText(proxy)}`}
              tip=''
            >
              <Globe aria-hidden='true' />
              测地理
            </TooltipActionButton>
          ) : (
            <Button
              size='sm'
              variant='outline'
              className='h-7 text-xs'
              onClick={() => onGeo(pxId)}
              loading={pending.geo === pxId}
            >
              <Globe aria-hidden='true' />
              测地理
            </Button>
          )
        ) : null}
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button
              size='sm'
              variant='outline'
              className='h-7 text-xs'
              aria-label={`更多操作 ${proxy.label || proxyHostText(proxy)}`}
              loading={
                pending.geo === pxId ||
                pending.toggle === pxId ||
                (!onAnthropicProbe && pending.copy === pxId)
              }
            >
              <Ellipsis aria-hidden='true' />
              更多
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align='end' className='w-44'>
            <ProxyMenuItems
              proxy={proxy}
              id={pxId}
              local={local}
              actions={{
                ...actions,
                onGeo: local ? undefined : onGeo,
              }}
            />
          </DropdownMenuContent>
        </DropdownMenu>
      </div>
    </div>
  )
}

function DetailField({
  label,
  children,
}: {
  label: string
  children: React.ReactNode
}) {
  return (
    <>
      <dt className='pt-px text-muted-foreground'>{label}</dt>
      <dd className='min-w-0'>{children}</dd>
    </>
  )
}

/** 地区：国家代码 · 城市，一行。时区、ISP 在悬停提示和展开详情里。 */
export function GeoText({
  proxy,
  local = false,
}: {
  proxy: VmProxySnap
  local?: boolean
}) {
  const geo = proxy.geo
  const country = geo?.country_code || geo?.country
  const title =
    [
      geo?.timezone,
      geo?.isp,
      geo?.ip,
      local ? localProxyProbeText(proxy) : null,
    ]
      .filter(Boolean)
      .join(' · ') || undefined
  return (
    <p className='min-w-0 truncate text-xs' title={title}>
      {country ? (
        <>
          <span className='font-medium tracking-[0.02em]'>{country}</span>
          {geo?.city ? (
            <span className='text-muted-foreground'> · {geo.city}</span>
          ) : null}
        </>
      ) : (
        <span className='text-muted-foreground'>
          {geo?.error ? '检测失败' : '未测地理'}
        </span>
      )}
    </p>
  )
}

/** 与 PROXY_ROW_GRID 的 36px / 80px 两档对齐：表格排布且容器不足 `@5xl` 时只留图标。 */
export const ANTHROPIC_TEXT_CLS = '@3xl/plist:@max-5xl/plist:sr-only'

/** 只有被策略屏蔽的行（如 IPv6 已关闭）不能检测；节点本机行经节点出口照常检测。 */
function anthropicCheckable(proxy: VmProxySnap): boolean {
  return !proxy.blocked_reason
}

const ANTHROPIC_TONE = {
  ok: 'bg-brand-anthropic text-brand-anthropic-fg',
  failed: 'bg-muted text-red-3 ring-1 ring-red-3/70 ring-inset',
  idle: 'bg-muted/60 text-muted-foreground',
  unsupported: 'bg-muted/60 text-muted-foreground',
} as const

/**
 * 到 api.anthropic.com 的检测结果：Anthropic 图标 + 延迟。纯信息，和左边那个
 * 「到代理本身」的延迟分开看。四种状态靠文字区分（—、NNms、失败），不只靠颜色；
 * 偏慢另加三角标记。检测中保留上一次的读数，把图标换成转圈。
 */
function AnthropicBadge({
  proxy,
  pending,
}: {
  proxy: VmProxySnap
  pending: boolean
}) {
  const view = anthropicBadgeView(proxy)
  return (
    <span
      role='img'
      aria-label={pending ? `${view.aria}（检测中）` : view.aria}
      aria-busy={pending || undefined}
      title={view.title}
      data-anthropic-state={view.kind}
      data-slow={view.slow ? 'true' : undefined}
      data-pending={pending ? 'true' : undefined}
      className={cn(
        'inline-flex h-5 w-fit shrink-0 items-center gap-[3px] rounded-md px-1 text-[11px] leading-none font-medium whitespace-nowrap tabular-nums',
        ANTHROPIC_TONE[view.kind]
      )}
    >
      {pending ? (
        <Loader2 className='size-3 animate-spin' aria-hidden='true' />
      ) : (
        <AnthropicMark className='size-3' aria-hidden='true' />
      )}
      <span className={ANTHROPIC_TEXT_CLS}>{view.text}</span>
      {view.slow ? (
        <TriangleAlert className='size-2.5' aria-hidden='true' />
      ) : null}
    </span>
  )
}

/**
 * 表头里的 Anthropic 单元格。窄档（36px）只留图标，文字降级为读屏专用；
 * 但 `sr-only` 是绝对定位，直接挂在网格子项上会让这个单元格退出网格流，
 * 后面的表头整体左移一格。所以外层始终是占位的网格子项，只降级里面的文字。
 */
export function AnthropicHeader({ label }: { label: string }) {
  return (
    <span data-anthropic-head className='inline-flex items-center'>
      <AnthropicMark
        className='hidden size-3 @3xl/plist:@max-5xl/plist:block'
        aria-hidden='true'
      />
      <span className={ANTHROPIC_TEXT_CLS}>{label}</span>
    </span>
  )
}

const BAR_H = [5, 8, 11]

export function Latency({
  proxy,
  local,
}: {
  proxy: VmProxySnap
  local: boolean
}) {
  const tone = proxyLatencyTone(proxy)
  const bars = proxySignalBars(proxy)
  const color =
    tone === 'caution'
      ? 'var(--status-caution-solid)'
      : 'var(--status-ok-solid)'
  const ago = fmtAgo(proxy.last_probe_at)
  return (
    <div
      className='flex shrink-0 items-end gap-1.5'
      title={`${ago ? `${ago}探测` : '未探测'}${local ? ` · ${localProxyProbeText(proxy)}` : ''}`}
    >
      <span aria-hidden='true' className='flex items-end gap-[2px] pb-px'>
        {BAR_H.map((h, i) => (
          <span
            key={h}
            className={cn(
              'w-[3px] rounded-[1px]',
              i < bars ? null : 'track-recessed'
            )}
            style={{
              height: h,
              backgroundColor: i < bars ? color : undefined,
            }}
          />
        ))}
      </span>
      <span
        className={cn(
          'field-metric text-xs leading-none',
          proxyFieldClass(tone)
        )}
      >
        {proxy.latency_ms != null ? `${proxy.latency_ms}ms` : '—'}
      </span>
    </div>
  )
}
