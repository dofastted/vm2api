import { useState, type ReactNode } from 'react'
import { Link } from '@tanstack/react-router'
import {
  CircleCheck,
  CircleX,
  LoaderCircle,
  RefreshCw,
  TriangleAlert,
  X,
} from 'lucide-react'
import { Button } from '@/components/ui/button'
import { SCOPE_LABELS, findRow, type ScopeId } from './registry'
import type { ScopeResult } from './settings-context'
import {
  displayValue,
  serverValue,
  type Draft,
  type ServerDocs,
} from './settings-model'
import { ScopeMark } from './settings-shell'

export type SaveFailure = { message: string; savedCount: number }

function ChangeList({
  id,
  scope,
  docs,
  changes,
}: {
  id: string
  scope: ScopeId
  docs: ServerDocs
  changes: Record<string, unknown>
}) {
  return (
    <ul id={id} className='set-diff'>
      {Object.entries(changes).map(([path, value]) => {
        const row = findRow(scope, path)
        if (!row) return null
        return (
          <li key={path}>
            <span>{row.label}</span>
            <span>{displayValue(row, serverValue(docs, scope, path))}</span>
            <span aria-label='改为'>→</span>
            <b>{displayValue(row, value)}</b>
          </li>
        )
      })}
    </ul>
  )
}

function ResultText({
  scope,
  result,
}: {
  scope: ScopeId
  result: ScopeResult
}) {
  const label = SCOPE_LABELS[scope]
  const { outcome } = result
  const notes = outcome.notes.map((note) => <p key={note}>{note}</p>)
  switch (outcome.kind) {
    case 'applied':
      return (
        <div>
          <strong>{label} 已生效</strong>
          <p>
            {scope === 'system' ? '' : '其他厂牌没有变化。'}
            {outcome.version === null ? '' : `配置版本 ${outcome.version}`}
          </p>
          {notes}
        </div>
      )
    case 'saved':
      return (
        <div>
          <strong>{label} 已保存</strong>
          {notes}
        </div>
      )
    case 'partial':
      return (
        <div>
          <strong>{label} 已保存，但没有完全生效</strong>
          {scope === 'google' && (
            <p>
              {outcome.total
                ? `${outcome.total} 个进程中有 ${outcome.updated ?? 0} 个已更新。`
                : '本地宿主没有更新，还在用原来的设置。'}
            </p>
          )}
          {notes}
        </div>
      )
    case 'stale':
      return (
        <div>
          <strong>{label} 已保存，但没有生效</strong>
          <p>
            {outcome.mismatches.length
              ? '网关还在用原来的设置：'
              : '网关还没有确认用上新设置。'}
          </p>
          {notes}
        </div>
      )
  }
}

/** 保存后逐项列出网关实际在用的值，最多四项。 */
function LiveValues({
  scope,
  docs,
  result,
}: {
  scope: ScopeId
  docs: ServerDocs
  result: ScopeResult
}) {
  const { outcome, submitted } = result
  const items =
    outcome.kind === 'stale'
      ? outcome.mismatches
      : outcome.kind === 'applied'
        ? Object.keys(submitted).map((path) => ({
            path,
            live: serverValue(docs, scope, path),
          }))
        : []
  const known = items.flatMap(({ path, live }) => {
    const row = findRow(scope, path)
    return row && !(row.t === 'text' && (row.secret || row.echo))
      ? [{ row, live }]
      : []
  })
  if (!known.length) return null
  return (
    <ul className='set-results'>
      {known.slice(0, 4).map(({ row, live }) => (
        <li key={row.path}>
          <span>{row.label}</span>
          <b>{displayValue(row, live)}</b>
        </li>
      ))}
      {known.length > 4 ? <li>另外 {known.length - 4} 项</li> : null}
    </ul>
  )
}

export function SettingsBar({
  scope,
  docs,
  draft,
  wrongCount,
  wrongPage,
  blocked,
  saving,
  result,
  failure,
  others,
  onSave,
  onDiscard,
  onClose,
  onRecheck,
  onReload,
}: {
  scope: ScopeId
  docs: ServerDocs
  draft: Draft
  wrongCount: number
  /** 填错的内容在哪一页。 */
  wrongPage: string | undefined
  /** 几项设置之间互相矛盾的原因。 */
  blocked: string | undefined
  saving: ScopeId | null
  result: ScopeResult | undefined
  failure: SaveFailure | undefined
  others: { scope: ScopeId; count: number; tab: string }[]
  onSave: () => void
  onDiscard: () => void
  onClose: () => void
  onRecheck: () => void
  onReload: () => void
}) {
  const [open, setOpen] = useState(false)
  const label = SCOPE_LABELS[scope]
  const changes = draft[scope] ?? {}
  const count = Object.keys(changes).length
  const elsewhere = others.length ? (
    <p>
      另有未保存：
      {others.map((item, i) => (
        <span key={item.scope}>
          {i ? '、' : ''}
          <Link
            to='/settings/$tab'
            params={{ tab: item.tab }}
            className='set-link'
          >
            {SCOPE_LABELS[item.scope]} {item.count} 项
          </Link>
        </span>
      ))}
    </p>
  ) : null

  let bar: ReactNode = null
  if (saving === scope) {
    bar = (
      <div className='set-savebar' role='status'>
        <div className='set-savebar-text'>
          <LoaderCircle className='motion-safe:animate-spin' aria-hidden />
          <strong>正在保存 {label}</strong>
        </div>
      </div>
    )
  } else if (result && !failure && !count && !wrongCount) {
    const good =
      (result.outcome.kind === 'applied' || result.outcome.kind === 'saved') &&
      !result.outcome.notes.length
    const canRecheck =
      result.outcome.kind === 'stale' || result.outcome.kind === 'partial'
    bar = (
      <div
        className='set-savebar'
        data-tone={good ? 'ok' : 'warn'}
        role={good ? 'status' : 'alert'}
      >
        <div className='set-savebar-text'>
          {good ? <CircleCheck aria-hidden /> : <TriangleAlert aria-hidden />}
          <ResultText scope={scope} result={result} />
        </div>
        <LiveValues scope={scope} docs={docs} result={result} />
        <div className='set-savebar-actions'>
          {canRecheck ? (
            <Button variant='outline' onClick={onRecheck}>
              <RefreshCw aria-hidden />
              {result.outcome.kind === 'partial' ? '重新同步' : '重新检查'}
            </Button>
          ) : null}
          <Button
            variant='outline'
            size='icon'
            data-close
            aria-label='关闭保存结果'
            onClick={onClose}
          >
            <X aria-hidden />
          </Button>
        </div>
        {elsewhere}
      </div>
    )
  } else if (count || wrongCount) {
    const reason = wrongCount
      ? `「${wrongPage}」里有 ${wrongCount} 项填写有误。`
      : (blocked ??
        (saving ? `正在保存 ${SCOPE_LABELS[saving]}，稍等。` : undefined))
    bar = (
      <div
        className='set-savebar'
        data-tone={failure ? 'bad' : undefined}
        role={failure ? 'alert' : 'status'}
      >
        <div className='set-savebar-text'>
          {failure ? <CircleX aria-hidden /> : <ScopeMark scope={scope} />}
          <div>
            <strong>
              {failure
                ? failure.savedCount
                  ? `${label} 只保存了 ${failure.savedCount} 项，还有 ${count} 项没有保存`
                  : `${label} 没有保存`
                : `${label} · 改了 ${count} 项`}
            </strong>
            {failure ? <p>{failure.message}</p> : null}
            {reason ? <p>{reason}</p> : null}
            {count ? (
              <button
                type='button'
                className='set-link'
                aria-expanded={open}
                aria-controls='set-changes'
                onClick={() => setOpen(!open)}
              >
                {open ? '收起' : '查看改动'}
              </button>
            ) : null}
          </div>
        </div>
        <div className='set-savebar-actions'>
          <Button variant='outline' onClick={onDiscard}>
            放弃
          </Button>
          <Button data-main disabled={!!reason || !count} onClick={onSave}>
            {failure ? '重试' : `保存 ${label}`}
          </Button>
        </div>
        {open && count ? (
          <ChangeList
            id='set-changes'
            scope={scope}
            docs={docs}
            changes={changes}
          />
        ) : null}
        {elsewhere}
      </div>
    )
  } else if (docs.routing?.applied === false) {
    // 刷新页面后没有保存结果，靠读取接口判断；这时显示的是网关在用的旧值。
    bar = (
      <div className='set-savebar' data-tone='warn' role='alert'>
        <div className='set-savebar-text'>
          <TriangleAlert aria-hidden />
          <div>
            <strong>最近保存的设置还没有生效</strong>
            <p>页面显示的是网关正在使用的设置。</p>
          </div>
        </div>
        <div className='set-savebar-actions'>
          <Button variant='outline' onClick={onReload}>
            <RefreshCw aria-hidden />
            重新检查
          </Button>
        </div>
        {elsewhere}
      </div>
    )
  } else if (elsewhere) {
    bar = <div className='set-savebar'>{elsewhere}</div>
  }
  return bar ? <div className='set-savebar-wrap'>{bar}</div> : null
}
