import { useEffect, useRef, useState, type ReactNode } from 'react'
import type { ApiKeyItem } from '@/types/panel-keys'
import {
  BarChart3,
  Copy,
  Ellipsis,
  Eye,
  ImagePlus,
  Pencil,
  Plus,
  Power,
  RefreshCw,
  RotateCcw,
  Search,
  Trash2,
  type LucideIcon,
} from 'lucide-react'
import { fmtNum, fmtUsd } from '@/lib/format'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Main } from '@/components/layout/main'
import { QueryGate } from '@/components/query-gate'
import { StatusMark } from '@/components/status-mark'
import {
  SCOPE_FILTERS,
  ScopeTags,
  type KeyActions,
  type KeysView,
  type ScopeFilter,
} from '@/features/keys'
import {
  keyExpiryText,
  keyModelsText,
  keyQuotaLabel,
  keyQuotaPct,
  keyStatusTone,
  maskApiKeyItem,
} from '@/features/keys/key-format'
import { VmListSkeleton } from '@/features/vm/list-skeleton'
import { quotaLevel } from '@/features/vm/vm-brief-model'
import { LeftTrack } from '@/features/vm/vm-brief-parts'
import { BottomSheet } from './bottom-sheet'
import { HeaderActions } from './header-slot'

const nameOf = (item: ApiKeyItem) => item.name || 'default'

function expiry(item: ApiKeyItem): string {
  if (!item.expires_at) return '永久有效'
  const { text, expired } = keyExpiryText(item)
  return expired ? text : `${text}到期`
}

/** 次数和金额两种额度各剩多少；都没设返回 null。 */
function leftText(item: ApiKeyItem): string | null {
  const requests = Number(item.quota_requests || 0)
  const usd = Number(item.quota_usd || 0)
  const parts = [
    usd ? fmtUsd(Math.max(0, usd - Number(item.quota_usd_used || 0)), 2) : null,
    requests
      ? `${fmtNum(Math.max(0, requests - Number(item.quota_used || 0)))} 次`
      : null,
  ].filter(Boolean)
  return parts.length ? `剩 ${parts.join('、')}` : null
}

function KeyRow({
  item,
  isAdmin,
  onOpen,
}: {
  item: ApiKeyItem
  isAdmin: boolean
  onOpen: () => void
}) {
  const used = keyQuotaPct(item)
  const left = used == null ? null : 100 - used
  return (
    <li>
      <button
        type='button'
        className='m-key'
        data-key-open={item.id}
        onClick={onOpen}
      >
        <span className='l1'>
          <b>{nameOf(item)}</b>
          <StatusMark tone={keyStatusTone(item)} />
        </span>
        <span className='l2'>
          <ScopeTags item={item} isAdmin={isAdmin} />
          <span className='flex-none'>{expiry(item)}</span>
        </span>
        <span className='l3'>
          {left == null ? (
            `已用 ${fmtUsd(item.quota_usd_used || 0, 2)}，不限额`
          ) : (
            <>
              <LeftTrack left={left} />
              <b data-level={quotaLevel(left)}>{leftText(item)}</b>
            </>
          )}
        </span>
      </button>
    </li>
  )
}

function KeySheet({
  item,
  isAdmin,
  actions,
  onClose,
}: {
  item: ApiKeyItem | null
  isAdmin: boolean
  actions: KeyActions | null
  onClose: () => void
}) {
  // 关闭动画期间还要画着最后那把。
  const [last, setLast] = useState(item)
  if (item && item !== last) setLast(item)
  const shown = item ?? last
  const footRef = useRef<HTMLButtonElement>(null)
  if (!shown) return null
  const active = shown.status !== 'disabled'
  const busy = !actions || actions.busy
  const models = keyModelsText(shown)
  const act = (
    label: string,
    Icon: LucideIcon,
    run: ((el: HTMLElement) => void) | undefined,
    bad = false
  ) => (
    <li>
      <button
        type='button'
        className={bad ? 'bad' : undefined}
        disabled={busy}
        onClick={(e) => run?.(e.currentTarget)}
      >
        <Icon aria-hidden />
        {label}
      </button>
    </li>
  )
  const facts: [string, ReactNode][] = [
    ['状态', <StatusMark key='s' tone={keyStatusTone(shown)} />],
    ['密钥', <code key='k'>{maskApiKeyItem(shown)}</code>],
    ['额度', keyQuotaLabel(shown)],
    [
      '请求',
      `${fmtNum(shown.requests || 0)} 次${shown.inflight ? `，${shown.inflight} 进行中` : ''}`,
    ],
    ['并发', shown.max_concurrency ? String(shown.max_concurrency) : '不限'],
    ['RPM', shown.rpm ? String(shown.rpm) : '不限'],
    ['有效期', expiry(shown)],
  ]
  return (
    <BottomSheet
      open={item != null}
      onOpenChange={(open) => {
        if (!open) onClose()
      }}
      title={<span className='break-words'>{nameOf(shown)}</span>}
      onCloseAutoFocus={(e) => {
        e.preventDefault()
        document
          .querySelector<HTMLElement>(
            `[data-key-open="${CSS.escape(shown.id)}"]`
          )
          ?.focus({ preventScroll: true })
      }}
      footer={
        shown.revealable ? (
          <Button
            type='button'
            loading={actions?.copying}
            disabled={busy}
            onClick={() => actions?.onCopy()}
          >
            <Copy aria-hidden />
            复制密钥
          </Button>
        ) : (
          <Button
            ref={footRef}
            type='button'
            loading={actions?.rotating}
            disabled={busy}
            onClick={() => actions?.onRotate(footRef.current)}
          >
            <RefreshCw aria-hidden />
            换新密钥
          </Button>
        )
      }
    >
      <div className='m-body'>
        <ScopeTags item={shown} isAdmin={isAdmin} />
        <dl className='m-facts'>
          {facts.map(([label, value]) => (
            <div key={label}>
              <dt>{label}</dt>
              <dd>{value}</dd>
            </div>
          ))}
          {shown.key_mode === 'image_only' ? null : (
            <div>
              <dt>模型</dt>
              <dd className='whitespace-pre-line'>
                {models.title || models.text}
              </dd>
            </div>
          )}
        </dl>
        <ul className='m-acts mt-3'>
          {act('查看统计', BarChart3, actions?.onStats)}
          {shown.revealable ? act('查看密钥', Eye, actions?.onView) : null}
          {act('编辑密钥', Pencil, actions?.onEdit)}
          {shown.revealable
            ? act('换新密钥', RefreshCw, actions?.onRotate)
            : null}
          {act(active ? '停用密钥' : '启用密钥', Power, actions?.onToggle)}
          {act('清零配额', RotateCcw, actions?.onReset, true)}
          {act('删除密钥', Trash2, actions?.onDelete, true)}
        </ul>
      </div>
    </BottomSheet>
  )
}

/** 手机版密钥。数据、操作和确认弹窗都在 `KeysPage`，这里只管排版。 */
export function MobileKeys({
  loading,
  error,
  onRetry,
  isAdmin,
  total,
  shown,
  search,
  onSearch,
  filter,
  onFilter,
  onCreate,
  actionsFor,
}: KeysView) {
  const [openId, setOpenId] = useState<string | null>(null)
  const opened = shown.find((item) => item.id === openId) ?? null
  useEffect(() => {
    document.title = '密钥 · vm2api'
  }, [])
  return (
    <Main fluid className='vm-ed ve-page m-page m-keys grow'>
      <h1 className='sr-only'>密钥</h1>
      <HeaderActions>
        <button type='button' className='m-act main' onClick={() => onCreate()}>
          <Plus aria-hidden />
          创建密钥
        </button>
        {isAdmin ? (
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <button type='button' className='m-x' aria-label='更多操作'>
                <Ellipsis aria-hidden />
              </button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align='end'>
              <DropdownMenuItem
                className='min-h-11'
                onSelect={() => onCreate(true)}
              >
                <ImagePlus aria-hidden />
                创建生图密钥
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        ) : null}
      </HeaderActions>
      <QueryGate
        loading={loading}
        error={error}
        onRetry={onRetry}
        skeleton={<VmListSkeleton />}
      >
        {total ? (
          <search aria-label='筛选密钥' className='m-stick'>
            <div className='flex gap-2'>
              <label className='m-find'>
                <Search aria-hidden />
                <input
                  type='search'
                  value={search}
                  autoComplete='off'
                  aria-label='搜索密钥'
                  placeholder='搜索名称'
                  onChange={(e) => onSearch(e.target.value)}
                />
              </label>
              <Select
                value={filter}
                onValueChange={(next) => onFilter(next as ScopeFilter)}
              >
                <SelectTrigger aria-label='按可用范围筛选'>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {SCOPE_FILTERS.map(([value, label]) => (
                    <SelectItem key={value} value={value}>
                      {label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
          </search>
        ) : null}
        {shown.length ? (
          <ul>
            {shown.map((item) => (
              <KeyRow
                key={item.id}
                item={item}
                isAdmin={isAdmin}
                onOpen={() => setOpenId(item.id)}
              />
            ))}
          </ul>
        ) : (
          <div className='m-empty'>
            <p>
              {total
                ? '没有符合条件的密钥。'
                : '还没有密钥。客户端用密钥调用本项目的模型，填个名称就能创建。'}
            </p>
            {total ? (
              <Button
                type='button'
                variant='outline'
                onClick={() => {
                  onSearch('')
                  onFilter('any')
                }}
              >
                清除筛选条件
              </Button>
            ) : (
              <Button type='button' onClick={() => onCreate()}>
                创建密钥
              </Button>
            )}
          </div>
        )}
        <KeySheet
          item={opened}
          isAdmin={isAdmin}
          actions={opened ? actionsFor(opened) : null}
          onClose={() => setOpenId(null)}
        />
      </QueryGate>
    </Main>
  )
}
