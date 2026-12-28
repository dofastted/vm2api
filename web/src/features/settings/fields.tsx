import { useId, useState, type CSSProperties, type ReactNode } from 'react'
import { ChevronRight } from 'lucide-react'
import {
  NO_AUTOFILL_INPUT_PROPS,
  NO_AUTOFILL_MASKED_PROPS,
} from '@/lib/autofill'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Switch } from '@/components/ui/switch'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { handleRovingKeyDown } from './int-input'
import {
  CAPACITY_ROOT,
  capacityView,
  type ChoiceRow,
  type DurationRow,
  type LinesRow,
  type NumRow,
  type SettingGroup,
  type SettingRow,
  type SwitchRow,
  type TableRow,
  type TextRow,
  type VendorId,
} from './registry'
import { useSettings } from './settings-context'
import {
  DURATION_UNITS,
  capacityScale,
  capacityTable,
  closedParent,
  currentPreset,
  displayValue,
  durationUnit,
  getIn,
  isOn,
  parseNumber,
  planWarmHint,
  switchValue,
  tidy,
  type CapacityPresetId,
  type ClosedParent,
} from './settings-model'
import { SettingSlot } from './slots'

type ControlProps<T extends SettingRow> = {
  row: T
  id: string
  disabled: boolean
  describedBy?: string
}

function SwitchControl({
  row,
  id,
  disabled,
  describedBy,
}: ControlProps<SwitchRow>) {
  const store = useSettings()
  const [confirming, setConfirming] = useState(false)
  const set = (on: boolean) => store.change(row.path, switchValue(row, on))
  return (
    <>
      <Switch
        id={id}
        aria-label={row.label}
        aria-describedby={describedBy}
        checked={isOn(row, store.value(row.path))}
        disabled={disabled}
        onCheckedChange={(on) =>
          !on && row.confirmOff ? setConfirming(true) : set(on)
        }
      />
      {row.confirmOff ? (
        <ConfirmDialog
          open={confirming}
          onOpenChange={setConfirming}
          className='set-ed'
          title='关闭 Google 清洗？'
          desc='保存后，Google 订阅账号的请求会全部失败，重新打开后恢复。API Key 账号不受影响。'
          cancelBtnText='保持开启'
          confirmText='仍要关闭'
          destructive
          isLoading={false}
          handleConfirm={() => {
            set(false)
            setConfirming(false)
          }}
        />
      ) : null}
    </>
  )
}

function NumberControl({
  row: base,
  id,
  disabled,
  describedBy,
}: ControlProps<NumRow>) {
  const store = useSettings()
  const limit = base.maxAt
    ? getIn(store.docs.routing, base.maxAt.split('.'))
    : undefined
  const row =
    typeof limit === 'number' && limit < base.max
      ? { ...base, max: limit }
      : base
  // 输入时保留原样（「1.」「空」），离开后按实际值显示。
  const [typing, setTyping] = useState<string | null>(null)
  const problem = store.problem(row.path)
  const value = store.value(row.path)
  const saved = typeof value === 'number' ? String(tidy(value / row.scale)) : ''
  return (
    <span className='set-num'>
      <input
        id={id}
        inputMode='decimal'
        {...NO_AUTOFILL_INPUT_PROPS}
        aria-label={row.cell ? row.label : undefined}
        aria-invalid={problem ? true : undefined}
        aria-describedby={describedBy}
        placeholder={row.empty}
        disabled={disabled}
        value={typing ?? problem?.text ?? saved}
        onChange={(event) => {
          const text = event.target.value
          setTyping(text)
          const parsed = parseNumber(text, row, row.scale)
          if (parsed.ok) store.change(row.path, parsed.value)
          else store.reject(row.path, { text, message: parsed.message })
        }}
        onBlur={() => setTyping(null)}
      />
      {row.unit ? <span className='set-unit'>{row.unit}</span> : null}
    </span>
  )
}

function DurationControl({
  row,
  id,
  disabled,
  describedBy,
}: ControlProps<DurationRow>) {
  const store = useSettings()
  const [typing, setTyping] = useState<string | null>(null)
  const [chosen, setChosen] = useState<number | null>(null)
  const problem = store.problem(row.path)
  const value = store.value(row.path)
  const unit = chosen ?? durationUnit(value)
  const saved = typeof value === 'number' ? String(tidy(value / unit)) : ''
  return (
    <span className='set-num'>
      <input
        id={id}
        inputMode='decimal'
        {...NO_AUTOFILL_INPUT_PROPS}
        aria-invalid={problem ? true : undefined}
        aria-describedby={describedBy}
        disabled={disabled}
        value={typing ?? problem?.text ?? saved}
        onChange={(event) => {
          const text = event.target.value
          setTyping(text)
          setChosen(unit)
          const parsed = parseNumber(text, row, unit)
          if (parsed.ok) store.change(row.path, parsed.value)
          else store.reject(row.path, { text, message: parsed.message })
        }}
        onBlur={() => setTyping(null)}
      />
      <select
        aria-label={`${row.label}的单位`}
        disabled={disabled}
        value={unit}
        onChange={(event) => {
          const next = Number(event.target.value)
          setChosen(next)
          // 换单位时按框里的数重新算，用户看到的数不变。
          const text = problem?.text ?? saved
          const parsed = parseNumber(text, row, next)
          if (parsed.ok) store.change(row.path, parsed.value)
          else store.reject(row.path, { text, message: parsed.message })
        }}
      >
        {DURATION_UNITS.map(([size, label]) => (
          <option key={size} value={size}>
            {label}
          </option>
        ))}
      </select>
    </span>
  )
}

/** 四根柱子表示请求怎么分到各个账号。 */
const STRATEGY_BARS: Record<string, readonly number[]> = {
  balanced: [7, 7, 7, 7],
  fill: [14, 9, 0, 0],
  cache_first: [4, 14, 4, 4],
}

function StrategyGlyph({ bars }: { bars: readonly number[] }) {
  return (
    <svg className='set-glyph' viewBox='0 0 22 16' aria-hidden='true'>
      {bars.map((height, i) => (
        <g key={i}>
          <rect x={i * 6} y='1' width='4' height='14' rx='1' data-rail />
          <rect x={i * 6} y={15 - height} width='4' height={height} rx='1' />
        </g>
      ))}
    </svg>
  )
}

/** 单选条：方向键移动，和原生单选一致。 */
export function Segmented<T extends string | number | boolean | null>({
  label,
  options,
  value,
  disabled,
  describedBy,
  glyphs,
  onChange,
}: {
  label: string
  options: readonly (readonly [T, string])[]
  value: unknown
  disabled?: boolean
  describedBy?: string
  glyphs?: Record<string, readonly number[]>
  onChange: (value: T) => void
}) {
  const current = options.findIndex(([option]) => option === value)
  return (
    <span
      className='set-seg'
      role='radiogroup'
      aria-label={label}
      aria-describedby={describedBy}
    >
      {options.map(([option, text], index) => (
        <button
          key={String(option)}
          type='button'
          role='radio'
          aria-checked={index === current}
          tabIndex={index === Math.max(0, current) ? 0 : -1}
          disabled={disabled}
          onClick={() => onChange(option)}
          onKeyDown={(event) =>
            handleRovingKeyDown(event, options, index, ([next]) =>
              onChange(next)
            )
          }
        >
          {glyphs?.[String(option)] ? (
            <StrategyGlyph bars={glyphs[String(option)]} />
          ) : null}
          {text}
        </button>
      ))}
    </span>
  )
}

function ChoiceControl({
  row,
  disabled,
  describedBy,
}: ControlProps<ChoiceRow>) {
  const store = useSettings()
  const value = store.value(row.path)
  const known = row.options.some(([option]) => option === value)
  return (
    <>
      {known ? null : (
        <span className='set-custom'>{displayValue(row, value)}</span>
      )}
      <Segmented
        label={row.label}
        options={row.options}
        value={value}
        disabled={disabled}
        describedBy={describedBy}
        glyphs={row.path.endsWith('.strategy') ? STRATEGY_BARS : undefined}
        onChange={(next) => store.change(row.path, next)}
      />
    </>
  )
}

function TextControl({
  row,
  id,
  disabled,
  describedBy,
}: ControlProps<TextRow>) {
  const store = useSettings()
  const [typing, setTyping] = useState<string | null>(null)
  const problem = store.problem(row.path)
  const value = store.value(row.path)
  const configured =
    row.secretFlag !== undefined &&
    getIn(store.docs.routing, row.secretFlag.split('.')) === true
  const echoed = row.echo
    ? getIn(store.docs.routing, row.path.split('.'))
    : undefined
  const input = (
    <input
      id={id}
      className={cn('set-in set-text', row.secret && 'masked-input')}
      {...(row.secret ? NO_AUTOFILL_MASKED_PROPS : NO_AUTOFILL_INPUT_PROPS)}
      aria-invalid={problem ? true : undefined}
      aria-describedby={describedBy}
      placeholder={
        !configured
          ? (row.placeholder ?? '未填写')
          : typeof echoed === 'string'
            ? echoed
            : '已填写，留空不改'
      }
      disabled={disabled}
      value={
        typing ?? problem?.text ?? (typeof value === 'string' ? value : '')
      }
      onChange={(event) => {
        const text = event.target.value
        const trimmed = text.trim()
        setTyping(text)
        if (row.required && !trimmed) {
          store.reject(row.path, { text, message: '不能为空' })
        } else if (row.maxLength && trimmed.length > row.maxLength) {
          store.reject(row.path, {
            text,
            message: `最多 ${row.maxLength} 个字`,
          })
        } else {
          const message = row.check?.(trimmed)
          if (message) store.reject(row.path, { text, message })
          else store.change(row.path, trimmed)
        }
      }}
      onBlur={() => setTyping(null)}
    />
  )
  if (!row.clearWith || !configured) return input
  if (value === null) {
    return (
      <>
        <span className='set-custom'>保存后移除</span>
        <Button
          type='button'
          size='sm'
          variant='outline'
          disabled={disabled}
          onClick={() => store.change(row.path, '')}
        >
          撤销
        </Button>
      </>
    )
  }
  return (
    <>
      {input}
      <Button
        type='button'
        size='sm'
        variant='outline'
        disabled={disabled}
        aria-label={`移除${row.label}`}
        onClick={() => {
          setTyping(null)
          store.change(row.path, null)
        }}
      >
        移除
      </Button>
    </>
  )
}

function LinesControl({
  row,
  id,
  disabled,
  describedBy,
}: ControlProps<LinesRow>) {
  const store = useSettings()
  const [typing, setTyping] = useState<string | null>(null)
  const problem = store.problem(row.path)
  const value = store.value(row.path)
  const lines = Array.isArray(value) ? value.map(String) : []
  return (
    <textarea
      id={id}
      className='set-in set-area'
      rows={Math.min(6, Math.max(2, lines.length + 1))}
      {...NO_AUTOFILL_INPUT_PROPS}
      aria-invalid={problem ? true : undefined}
      aria-describedby={describedBy}
      disabled={disabled}
      value={typing ?? problem?.text ?? lines.join('\n')}
      onChange={(event) => {
        const text = event.target.value
        setTyping(text)
        const next = text
          .split('\n')
          .map((line) => line.trim())
          .filter(Boolean)
        const message =
          row.required && !next.length
            ? '不能为空'
            : (row.check?.(next) ?? null)
        if (message) store.reject(row.path, { text, message })
        else store.change(row.path, next)
      }}
      onBlur={() => setTyping(null)}
    />
  )
}

function RowControl(props: ControlProps<SettingRow>) {
  const { row } = props
  switch (row.t) {
    case 'switch':
      return <SwitchControl {...props} row={row} />
    case 'num':
      return <NumberControl {...props} row={row} />
    case 'dur':
      return <DurationControl {...props} row={row} />
    case 'choice':
      return <ChoiceControl {...props} row={row} />
    case 'text':
      return <TextControl {...props} row={row} />
    case 'lines':
      return <LinesControl {...props} row={row} />
    default:
      return null
  }
}

/** 只画设置本身的比例：一条细轨加一个刻度。 */
const GAUGE = /limit_5h|limit_7d|new_session_ratio|exhaustion_guard_/

const percent = (value: unknown, max: number) =>
  ({
    '--v': `${
      typeof value === 'number'
        ? Math.min(100, Math.max(0, (value / max) * 100))
        : 0
    }%`,
  }) as CSSProperties

function PresetPicker({ vendor }: { vendor: VendorId }) {
  const store = useSettings()
  const current = store.hasProblem(`${CAPACITY_ROOT}.`)
    ? 'custom'
    : currentPreset(store.docs, store.draft, vendor)
  const ready = getIn(store.docs.routing, ['capacity_presets', vendor])
  return (
    <div className='set-preset'>
      <Segmented<CapacityPresetId>
        label='套餐容量'
        options={[
          ['standard', '标准'],
          ['high_concurrency', '高并发'],
        ]}
        value={current}
        disabled={store.saving || !ready}
        onChange={store.applyPreset}
      />
      {current === 'custom' ? <span className='set-custom'>自定义</span> : null}
      {current === 'high_concurrency' ? (
        <p className='set-hint'>单个账号压力更大，更容易被上游限流。</p>
      ) : null}
    </div>
  )
}

function TableView({
  row,
  disabled,
  hint,
}: {
  row: TableRow
  disabled: boolean
  hint?: string
}) {
  const store = useSettings()
  const base = useId()
  const vendor = store.scope as VendorId
  const capacity =
    row.kind === 'capacity'
      ? capacityView(capacityTable(store.docs, vendor))
      : null
  const { head, body } = capacity ?? row
  const scale = capacity ? capacityScale(store.docs, store.draft, vendor) : 1
  if (!body.length) return <p className='set-unread'>{row.label}没有读到</p>
  return (
    <div className='set-table' data-off={disabled || undefined}>
      {hint ? <p className='set-hint'>{hint}</p> : null}
      {capacity ? <PresetPicker vendor={vendor} /> : null}
      {capacity && vendor === 'openai' ? (
        <p className='set-hint'>
          每个账号独立预热，填 0
          仅关闭主动预连。账号详情可单独设置并查看并发和会话限制。实际连接数还受代理和空闲连接池限制。
        </p>
      ) : null}
      {capacity?.overflow ? (
        <p className='set-hint'>
          上限只限制新会话。老会话回到原账号时可多出表里填的个数，单独改过的账号也按套餐。
        </p>
      ) : null}
      <div className='set-scroll'>
        <table data-kind={row.kind}>
          <caption className='sr-only'>{row.label}</caption>
          <thead>
            <tr>
              <th scope='col'>套餐</th>
              {head.map((text) => (
                <th key={text} scope='col'>
                  {text}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {body.map((line) => (
              <tr key={line.label}>
                <th scope='row'>{line.label}</th>
                {line.cells.map((cell) => {
                  const id = `${base}-${cell.path}`
                  const problem = store.problem(cell.path)
                  const value = store.value(cell.path)
                  const warmHint =
                    capacity &&
                    vendor === 'openai' &&
                    !problem &&
                    planWarmHint(cell.path, store.value)
                  return (
                    <td
                      key={cell.path}
                      data-changed={store.isChanged(cell.path) || undefined}
                    >
                      <NumberControl
                        row={cell}
                        id={id}
                        disabled={disabled || value === undefined}
                        describedBy={
                          problem
                            ? `${id}-error`
                            : warmHint
                              ? `${id}-limit`
                              : undefined
                        }
                      />
                      {capacity ? (
                        <i
                          className='set-bar'
                          style={percent(value, scale)}
                          aria-hidden='true'
                        />
                      ) : GAUGE.test(cell.path) ? (
                        <i
                          className='set-gauge'
                          style={percent(value, 1)}
                          aria-hidden='true'
                        />
                      ) : null}
                      {warmHint ? (
                        <p className='set-hint' id={`${id}-limit`}>
                          {warmHint}
                        </p>
                      ) : null}
                      {problem ? (
                        <p id={`${id}-error`} className='set-error'>
                          {problem.message}
                        </p>
                      ) : null}
                    </td>
                  )
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  )
}

function RowText({
  row,
  id,
  labelFor,
  hint,
  problem,
  warning,
}: {
  row: SettingRow
  id: string
  labelFor?: string
  hint?: string
  problem?: string
  warning?: string | null
}) {
  const store = useSettings()
  const { result } = store
  const stale =
    result?.outcome.kind === 'stale' &&
    result.outcome.mismatches.some((item) => item.path === row.path)
  return (
    <div className='set-row-text'>
      {labelFor ? (
        <label htmlFor={labelFor}>{row.label}</label>
      ) : (
        <span className='set-label'>{row.label}</span>
      )}
      {store.isChanged(row.path) ? (
        <span className='set-tag'>未保存</span>
      ) : null}
      {hint ? (
        <p id={`${id}-hint`} className='set-hint'>
          {hint}
        </p>
      ) : null}
      {problem ? (
        <p id={`${id}-error`} className='set-error'>
          {problem}
        </p>
      ) : null}
      {warning ? (
        <p className='set-hint' data-tone='warn'>
          {warning}
        </p>
      ) : null}
      {stale ? (
        <p className='set-hint' data-tone='warn'>
          已保存为 {displayValue(row, result.submitted[row.path])}
          ，网关还没用上。
        </p>
      ) : null}
    </div>
  )
}

const LABELLED = new Set(['num', 'dur', 'text', 'lines'])

function RowView({
  row,
  parent,
  showParentHint,
}: {
  row: SettingRow
  parent: ClosedParent | null
  showParentHint: boolean
}) {
  const store = useSettings()
  const id = useId()
  const value = store.value(row.path)
  const off = parent !== null
  const disabled = off || store.saving
  const parentHint = parent && showParentHint ? parent.hint : undefined

  if (row.t === 'table') {
    return <TableView row={row} disabled={disabled} hint={parentHint} />
  }

  let hint = parentHint ?? row.hint
  if (!parentHint && row.t === 'choice' && row.say) {
    hint = row.say[String(value)]
  }
  if (row.t === 'num' && row.cappedBy) {
    const accounts = store.value(row.cappedBy)
    if (
      typeof accounts === 'number' &&
      typeof value === 'number' &&
      value > accounts - 1
    ) {
      hint = `一次请求最多用 ${accounts} 个账号，实际只能换 ${accounts - 1} 次。`
    }
  }
  const problem = store.problem(row.path)?.message
  const warning =
    row.t === 'text' && typeof value === 'string' ? row.warn?.(value) : null

  if (row.t === 'slot') {
    return (
      <SettingSlot
        row={row}
        disabled={disabled}
        text={<RowText row={row} id={id} hint={hint} problem={problem} />}
      />
    )
  }

  const describedBy =
    [problem && `${id}-error`, hint && `${id}-hint`]
      .filter(Boolean)
      .join(' ') || undefined
  return (
    <div
      className='set-row'
      data-kind={row.t}
      data-off={off || undefined}
      data-changed={store.isChanged(row.path) || undefined}
    >
      <RowText
        row={row}
        id={id}
        labelFor={LABELLED.has(row.t) ? `${id}-control` : undefined}
        hint={hint}
        problem={problem}
        warning={warning}
      />
      <div className='set-control'>
        {value === undefined ? (
          <span className='set-unread'>没有读到</span>
        ) : (
          <>
            {GAUGE.test(row.path) ? (
              <i
                className='set-gauge'
                style={percent(value, 1)}
                aria-hidden='true'
              />
            ) : null}
            <RowControl
              row={row}
              id={`${id}-control`}
              disabled={disabled}
              describedBy={describedBy}
            />
          </>
        )}
      </div>
    </div>
  )
}

/** 「先打开 X」同一组里只说一次。 */
export function GroupRows({ group }: { group: SettingGroup }) {
  const store = useSettings()
  const parents = group.rows.map((row) =>
    closedParent(store.docs, store.draft, store.scope, row)
  )
  return group.rows.map((row, index) => (
    <RowView
      key={row.path}
      row={row}
      parent={parents[index]}
      showParentHint={
        parents.findIndex((item) => item?.path === parents[index]?.path) ===
        index
      }
    />
  ))
}

export function GroupCard({
  title,
  note,
  children,
}: {
  title: string
  note?: string
  children: ReactNode
}) {
  return (
    <section className='set-group'>
      <div className='set-group-head'>
        <h3>{title}</h3>
        {note ? <p className='set-note'>{note}</p> : null}
      </div>
      <div className='min-w-0'>{children}</div>
    </section>
  )
}

const groupPaths = (group: SettingGroup) =>
  group.rows.flatMap((row) =>
    row.t === 'table'
      ? row.body.flatMap((line) => line.cells.map((cell) => cell.path))
      : [row.path]
  )

/** 详细设置的一组，默认收起，标题上能看出里面有没有未保存的改动。 */
export function MoreGroup({
  group,
  children,
}: {
  group: SettingGroup
  /** 这一组里直接执行的操作。 */
  children?: ReactNode
}) {
  const store = useSettings()
  const [open, setOpen] = useState(false)
  const bodyId = useId()
  const paths = groupPaths(group)
  const changed = paths.filter(store.isChanged).length
  const wrong = paths.filter((path) => store.problem(path)).length
  return (
    <div className='set-more-group'>
      <h4>
        <button
          type='button'
          aria-expanded={open}
          aria-controls={bodyId}
          onClick={() => setOpen(!open)}
        >
          <ChevronRight aria-hidden='true' />
          <span>{group.title}</span>
          <span className='set-count'>
            {wrong ? (
              <span className='set-tag' data-tone='bad'>
                填写有误 {wrong}
              </span>
            ) : changed ? (
              <span className='set-tag'>未保存 {changed}</span>
            ) : group.rows.length ? (
              `${group.rows.length} 项`
            ) : null}
          </span>
        </button>
      </h4>
      <div id={bodyId} hidden={!open} className='set-more-body'>
        {open ? (
          <>
            <GroupRows group={group} />
            {children}
          </>
        ) : null}
      </div>
    </div>
  )
}
