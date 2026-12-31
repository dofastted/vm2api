import type { ReactNode } from 'react'
import { AlertTriangle, ChevronDown, Lock } from 'lucide-react'
import { IconTelegram } from '@/assets/brand-icons'
import { Button } from '@/components/ui/button'
import { productNames, type CopyKey, type CragProduct } from './crag-catalog'
import { join } from './crag-layout'

/*
 * 订阅商城的共享渲染层：/crag-subscription、/crag-purchase 和 /crag-preview 画布
 * 都只用这里的组件排版和写文案，各页只负责提供数据。
 *
 * 画布页不允许发请求（见 crag-preview-channel.test.tsx），所以本文件和
 * crag-buy-panel.tsx 都不能依赖 @/lib/api、react-query 或 router。
 */

const kernelLine: Record<CragProduct, string> = {
  'crag-v2': 'Claude Code（CC）推理内核',
  craggemini: 'Antigravity（AGY）推理内核',
}

const unitLine: Record<CragProduct, string> = {
  'crag-v2': '1 个槽位 = 1 个运行中执行位',
  craggemini: '1 个槽位 = 1 个执行位，即 1 个 Google OAuth 环境',
}

const productTone: Record<CragProduct, { on: string; name: string }> = {
  'crag-v2': {
    on: 'border-primary bg-ok-1/60 dark:bg-ok-1/70',
    name: 'text-ok-3',
  },
  craggemini: {
    on: 'border-[var(--tier-gemini-border)] bg-[var(--tier-gemini-surface-hover)]',
    name: 'text-[var(--tier-gemini-fg)]',
  },
}

/** 折叠区编号。三个页面共用，画布据此自动展开。 */
export type FoldId = 'detail' | 'slots' | 'guide' | 'orders' | 'tools'
export type OpenFolds = Partial<Record<FoldId, boolean>>

/** 折叠行：左侧一句摘要，整行可点；内容只在展开时渲染。 */
export function StoreFold({
  id,
  label,
  open,
  onToggle,
  summary,
  extra,
  live,
  children,
}: {
  id: FoldId
  label: string
  open: boolean
  onToggle: (id: FoldId) => void
  summary: ReactNode
  extra?: ReactNode
  /** 不受折叠影响的内容，例如付款后的激活进度。 */
  live?: ReactNode
  children: () => ReactNode
}) {
  const bodyId = `crag-fold-${id}`
  return (
    <section
      id={`crag-${id}`}
      data-fold={id}
      tabIndex={-1}
      className='min-w-0 scroll-mt-20 border-t outline-none first:border-t-0'
    >
      <div className='relative flex min-h-14 flex-wrap items-center gap-x-3 gap-y-0.5 py-1.5 ps-4 pe-2 transition-colors has-[[data-fold-toggle]:hover]:bg-foreground/4'>
        <div className='min-w-0 flex-auto py-1 text-sm text-muted-foreground max-md:basis-full'>
          {summary}
        </div>
        {extra ? <div className='relative z-1'>{extra}</div> : null}
        <button
          type='button'
          data-fold-toggle=''
          aria-expanded={open}
          aria-controls={open ? bodyId : undefined}
          className='inline-flex min-h-11 cursor-pointer items-center gap-2 rounded-lg px-2.5 text-sm font-medium whitespace-nowrap outline-none after:absolute after:inset-0 focus-visible:after:outline-2 focus-visible:after:-outline-offset-2 focus-visible:after:outline-ring max-md:-ms-2.5'
          onClick={() => onToggle(id)}
        >
          {`${open ? '收起' : '展开'}${label}`}
          <ChevronDown
            aria-hidden
            className={join(
              'size-4 text-muted-foreground transition-transform motion-reduce:transition-none',
              open ? 'rotate-180' : ''
            )}
          />
        </button>
      </div>
      {live ? <div className='px-4 pb-4'>{live}</div> : null}
      {open ? (
        <div id={bodyId} className='grid min-w-0 gap-5 px-4 pt-1 pb-5'>
          {children()}
        </div>
      ) : null}
    </section>
  )
}

export function StoreFrame({
  product,
  products,
  onProduct,
  productExtra,
  copy,
  closed = false,
  notice,
  buy,
  folds,
  footer,
}: {
  product: CragProduct
  products: readonly CragProduct[]
  onProduct?: (product: CragProduct) => void
  /** 免登录页放在第二格的说明（Gemini 没有免登录购买入口）。 */
  productExtra?: ReactNode
  copy: (key: CopyKey) => ReactNode
  /** 当前不收款：显示停售提示，仍可比较套餐。 */
  closed?: boolean
  notice?: ReactNode
  buy: ReactNode
  folds: ReactNode
  footer?: ReactNode
}) {
  return (
    <div
      data-product={product}
      className='mx-auto flex w-full max-w-[68rem] min-w-0 flex-col gap-3.5'
    >
      <div className='grid gap-2'>
        <div
          role='group'
          aria-label='选择内核'
          className='grid grid-cols-2 gap-2.5'
        >
          {products.map((key) => {
            const active = key === product
            return (
              <button
                key={key}
                type='button'
                data-product-choice={key}
                aria-pressed={active}
                className={join(
                  'flex min-h-14 min-w-0 cursor-pointer flex-wrap content-center items-baseline gap-x-3.5 rounded-xl border-[1.5px] px-4 py-2 text-start transition-colors outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50',
                  active
                    ? productTone[key].on
                    : 'bg-card hover:border-foreground/40'
                )}
                onClick={() => {
                  if (!active) onProduct?.(key)
                }}
              >
                <strong
                  className={join(
                    'text-lg leading-snug font-semibold tracking-tight max-sm:basis-full',
                    active ? productTone[key].name : ''
                  )}
                >
                  {productNames[key]}
                </strong>
                <span
                  className={join(
                    'text-sm',
                    active ? 'text-foreground' : 'text-muted-foreground'
                  )}
                >
                  {kernelLine[key]}
                </span>
              </button>
            )
          })}
          {productExtra}
        </div>
        <p className='flex items-start gap-2 text-[13px] text-muted-foreground'>
          <Lock aria-hidden className='mt-0.5 size-4 shrink-0' />
          {product === 'crag-v2'
            ? '内核加密交付、授权绑定主控机，用来保护内核的知识产权；主控购买一次后，本机与旗下所有集群节点（Docker / KVM）自动共用额度，节点上无需重复购买或兑换；换机器可自助迁移。'
            : '内核加密交付、授权绑定本机，用来保护内核的知识产权；换机器可以自助迁移。'}
        </p>
      </div>

      <header className='flex flex-wrap items-baseline gap-x-4 gap-y-0.5'>
        <h1 className='text-2xl font-semibold tracking-tight break-words'>
          {copy('title')}
        </h1>
        <p className='min-w-0 text-sm break-words text-muted-foreground'>
          {copy('description')}
        </p>
        <p
          className={join(
            'text-sm font-semibold sm:ms-auto',
            productTone[product].name
          )}
        >
          {unitLine[product]}
        </p>
      </header>

      {closed ? (
        <div
          role='status'
          className='flex items-start gap-2 rounded-lg border border-caution-2 bg-caution-1 px-3.5 py-2 text-sm text-caution-3'
        >
          <AlertTriangle aria-hidden className='mt-0.5 size-4 shrink-0' />
          <p className='min-w-0'>{copy('unavailable_text')}</p>
        </div>
      ) : null}
      {notice}

      {buy}

      <div className='min-w-0 overflow-hidden rounded-xl border bg-card text-card-foreground'>
        {folds}
      </div>
      <div className='flex flex-wrap items-center gap-x-4 gap-y-1 text-[13px] text-muted-foreground'>
        <a
          href='https://t.me/vm2api'
          target='_blank'
          rel='noreferrer'
          title='Telegram 群 @vm2api'
          className='inline-flex min-h-8 items-center gap-1.5 rounded-md outline-none hover:text-foreground focus-visible:ring-[3px] focus-visible:ring-ring/50 pointer-coarse:min-h-11'
        >
          <IconTelegram aria-hidden className='size-4 shrink-0' />
          TG 群
        </a>
        {footer}
      </div>
    </div>
  )
}

export type SlotsSummary = {
  /** undefined 表示当前账号看不到，null 表示待核对。 */
  capacity?: number | 'unlimited' | null
  running?: number | null
  missing?: number | null
  free?: number | 'unlimited' | null
}

/** 「当前槽位」一行摘要。只写确实读到的数字，读不到就说待核对，不猜 0。 */
export function StoreSlotsLine({
  product,
  summary,
}: {
  product: CragProduct
  summary: SlotsSummary
}) {
  const { capacity, running, missing, free } = summary
  const isGemini = product === 'craggemini'
  const parts: Array<{ key: string; node: ReactNode }> = []
  if (capacity === undefined)
    parts.push({ key: 'capacity', node: '槽位数量由管理员查看' })
  else
    parts.push({
      key: 'capacity',
      node:
        capacity === null ? (
          '槽位数量待核对'
        ) : capacity === 0 ? (
          '还没有执行位（槽位）'
        ) : (
          <>
            当前{' '}
            <b className='text-foreground'>
              {capacity === 'unlimited' ? '不限' : capacity}
            </b>{' '}
            个执行位（槽位）
          </>
        ),
    })
  if (running != null)
    parts.push({
      key: 'running',
      node: (
        <>
          {isGemini ? '在用' : '运行中'}{' '}
          <b className='text-foreground'>{running}</b> 个
        </>
      ),
    })
  if (missing)
    parts.push({
      key: 'missing',
      node: <b className='text-warn-3'>{missing} 个缺槽位</b>,
    })
  else if (capacity && typeof free === 'number')
    parts.push({
      key: 'free',
      node: (
        <>
          空闲 <b className='text-foreground'>{free}</b> 个
        </>
      ),
    })
  parts.push({ key: 'how', node: '付款后直充，自动激活并匹配' })
  return (
    <p className='tabular-nums'>
      {parts.map(({ key, node }, index) => (
        <span key={key} className={index === 0 ? 'text-foreground' : undefined}>
          {index ? (
            <span aria-hidden className='mx-1.5 text-[var(--text-tertiary)]'>
              ·
            </span>
          ) : null}
          {node}
        </span>
      ))}
    </p>
  )
}

export type StepState = 'todo' | 'doing' | 'done' | 'bad' | 'warn'

const stepMark: Record<StepState, string> = {
  todo: 'border text-muted-foreground',
  doing: 'border border-select-border bg-select-surface text-select-fg',
  done: 'bg-primary text-primary-foreground',
  bad: 'bg-destructive text-white dark:bg-destructive/70',
  warn: 'border border-warn-2 bg-warn-1 text-warn-3',
}
const stepWord: Record<StepState, string> = {
  todo: '未开始',
  doing: '进行中',
  done: '已完成',
  bad: '失败',
  warn: '需要处理',
}

export function StoreSteps({
  steps,
  stacked = false,
}: {
  steps: ReadonlyArray<{ title: string; text: ReactNode; state?: StepState }>
  stacked?: boolean
}) {
  return (
    <ol className={join('grid gap-3', stacked ? '' : 'md:grid-cols-3')}>
      {steps.map(({ title, text, state }, index) => (
        <li key={title} data-step={state} className='flex min-w-0 gap-2.5'>
          <span
            aria-hidden
            className={join(
              'grid size-6 shrink-0 place-items-center rounded-full text-xs font-semibold tabular-nums',
              stepMark[state ?? 'todo']
            )}
          >
            {state === 'done' ? '✓' : state === 'bad' ? '!' : index + 1}
          </span>
          <div className='min-w-0 text-sm'>
            <p className='font-medium'>
              {title}
              {state ? (
                <span className='sr-only'>（{stepWord[state]}）</span>
              ) : null}
            </p>
            <div className='text-[13px] break-words text-muted-foreground'>
              {text}
            </div>
          </div>
        </li>
      ))}
    </ol>
  )
}

const matchText: Record<CragProduct, string> = {
  'crag-v2':
    '按运行时间从长到短，给缺许可的 CRAG 槽逐个匹配，直到槽位用完。绝不会动 cli-node 槽。',
  craggemini:
    '按接入时间从早到晚，给已授权的 Google OAuth 环境占座，直到槽位用完。API Key 环境不占。',
}

const rules: Record<
  CragProduct,
  { rows: ReadonlyArray<readonly [string, string]>; other: string }
> = {
  'crag-v2': {
    rows: [
      ['运行中的 CRAG 槽', '占 1 个槽位'],
      [
        '停机、删除或切离 CRAG 的槽',
        '立即释放，不占槽位。再启动时自动占座；没有空闲槽位时不能启动',
      ],
      ['cli-node 槽', '不占。系统不会自动切换，要在「槽位与激活详情」里勾选'],
      [
        'Docker、KVM、集群节点',
        '在主控买一次即可，本机与所有集群节点自动共用同一份槽位，不要在节点上重复购买或兑换',
      ],
      [
        '节点面板防误操作',
        '如果当前机器是被别的主控管理的集群节点，请回到主控面板购买或兑换（刚接入、尚未建过容器的节点无法自动识别，请先确认自己打开的是主控面板）',
      ],
      ['运行数超过槽位数', '只暂停超出的那几个，其余照常工作'],
    ],
    other:
      'CRAG Gemini 的算法不同：按已授权的 Google OAuth 环境计，API Key 环境不占。',
  },
  craggemini: {
    rows: [
      ['已授权的 Google OAuth 环境', '占 1 个槽位'],
      ['API Key 环境', '不占'],
      ['释放或删除的环境', '立即释放，槽位给别的环境用'],
      ['环境数超过槽位数', '超出的环境暂不调度，其余照常工作'],
    ],
    other: 'CRAG 的算法不同：按运行中的槽计，停机的槽不占。',
  },
}

const guideSummary = '选方案付款 → 系统直充并激活 → 自动匹配在用的槽位'
const deviceGuideSummary = '选方案付款 → 把额度应用到本机 → 自动匹配在用的槽位'

/** 购买教程与计量说明，三个页面同一份。 */
export function StoreGuide({
  product,
  device = false,
}: {
  product: CragProduct
  device?: boolean
}) {
  return (
    <div className='grid gap-x-9 gap-y-5 md:grid-cols-2'>
      <section className='min-w-0'>
        <h3 className='mb-2.5 text-sm font-semibold'>怎么买，怎么激活</h3>
        <StoreSteps
          stacked
          steps={[
            { title: '选方案付款', text: '用微信或支付宝付款，不用领兑换码。' },
            {
              title: device ? '额度充入本机' : '系统直充并激活',
              text: device
                ? '付款后回到这个页面，按提示把额度应用到本机。'
                : '额度直接充入本机。关掉页面也会继续；没有成功会自动重试，也可以手动重试。',
            },
            { title: '自动匹配在用的槽位', text: matchText[product] },
          ]}
        />
        <p className='mt-3 text-[13px] text-muted-foreground'>
          可以分几次买，每一份各自计时，互不影响。数量不够随时再补。
        </p>
      </section>
      <section className='min-w-0'>
        <h3 className='mb-1.5 text-sm font-semibold'>{unitLine[product]}</h3>
        <table className='w-full text-sm'>
          <caption className='sr-only'>槽位怎么计</caption>
          <tbody>
            {rules[product].rows.map(([name, text]) => (
              <tr key={name} className='border-b last:border-b-0'>
                <th
                  scope='row'
                  className='w-2/5 py-2 pe-3 text-start align-top font-medium'
                >
                  {name}
                </th>
                <td className='py-2 align-top text-muted-foreground'>{text}</td>
              </tr>
            ))}
          </tbody>
        </table>
        <p className='mt-2 text-[13px] text-muted-foreground'>
          {rules[product].other}
        </p>
      </section>
    </div>
  )
}

/** 分段选择。用于购买方式、支付方式和画布工具条。 */
export function StoreSegment<Value extends string | number>({
  label,
  value,
  items,
  onChange,
  disabled = false,
  full = false,
}: {
  label: string
  value: Value | undefined
  items: ReadonlyArray<readonly [Value, string]>
  onChange?: (value: Value) => void
  disabled?: boolean
  full?: boolean
}) {
  return (
    <div
      role='group'
      aria-label={label}
      className={join(
        'inline-flex max-w-full gap-0.5 rounded-lg bg-muted p-0.5',
        full ? 'w-full' : ''
      )}
    >
      {items.map(([key, text]) => (
        <button
          key={key}
          type='button'
          aria-pressed={key === value}
          disabled={disabled}
          className={join(
            'min-h-9 cursor-pointer rounded-md px-3 text-sm font-medium whitespace-nowrap transition-colors outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 disabled:cursor-default disabled:opacity-60 pointer-coarse:min-h-11',
            full ? 'flex-1' : '',
            key === value
              ? 'bg-background text-foreground shadow-xs dark:bg-foreground/20'
              : 'text-muted-foreground hover:text-foreground'
          )}
          onClick={() => {
            if (key !== value) onChange?.(key)
          }}
        >
          {text}
        </button>
      ))}
    </div>
  )
}

/** 订单区标题和空状态。列表本身由各页提供。 */
export function StoreOrders({
  copy,
  empty,
  actions,
  children,
}: {
  copy: (key: CopyKey) => ReactNode
  empty: boolean
  actions?: ReactNode
  children?: ReactNode
}) {
  return (
    <section id='crag-order-history' className='min-w-0 space-y-3'>
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <h3 className='text-sm font-semibold'>{copy('orders_title')}</h3>
        {actions}
      </div>
      {empty ? (
        <p className='rounded-lg border border-dashed px-4 py-5 text-center text-sm text-muted-foreground'>
          {copy('empty_orders_text')}
        </p>
      ) : null}
      {children}
    </section>
  )
}

export function ordersSummary(counts?: {
  total: number
  pending: number
  attention: number
}): ReactNode {
  if (!counts) return '正在读取订单'
  if (!counts.total) return '还没有订单'
  return (
    <span className='tabular-nums'>
      {counts.total} 笔订单
      {counts.pending ? `，${counts.pending} 笔待付款` : ''}
      {counts.attention ? (
        <>
          ，<b className='text-warn-3'>{counts.attention} 笔待处理</b>
        </>
      ) : null}
    </span>
  )
}

/**
 * 折叠区的固定结构：槽位 → 教程 → 订单与高级工具。
 * orders_position=side 时订单移到账单下方，这里只剩高级工具。
 */
export function StoreFolds({
  product,
  device = false,
  ordersSide,
  open,
  onToggle,
  slots,
  orders,
  tools,
}: {
  product: CragProduct
  device?: boolean
  ordersSide: boolean
  open: OpenFolds
  onToggle: (id: FoldId) => void
  slots?: {
    summary: SlotsSummary
    switchable?: number
    onSwitch?: () => void
    live?: ReactNode
    body: () => ReactNode
  }
  orders: { summary: ReactNode; live?: ReactNode; body: () => ReactNode }
  tools?: { summary?: ReactNode; label?: string; body: () => ReactNode }
}) {
  const toolsLabel = tools?.label ?? '高级工具'
  const toolsSummary = tools?.summary ?? '续费、兑换、换机、内核'
  return (
    <>
      {slots ? (
        <StoreFold
          id='slots'
          label='槽位与激活详情'
          open={open.slots === true}
          onToggle={onToggle}
          summary={<StoreSlotsLine product={product} summary={slots.summary} />}
          extra={
            slots.switchable ? (
              <Button
                type='button'
                size='sm'
                variant='ghost'
                onClick={slots.onSwitch}
              >
                {slots.switchable} 个 cli-node 槽可切换
              </Button>
            ) : null
          }
          live={slots.live}
        >
          {slots.body}
        </StoreFold>
      ) : null}
      <StoreFold
        id='guide'
        label='购买教程与计量说明'
        open={open.guide === true}
        onToggle={onToggle}
        summary={device ? deviceGuideSummary : guideSummary}
      >
        {() => <StoreGuide product={product} device={device} />}
      </StoreFold>
      {ordersSide ? (
        tools ? (
          <StoreFold
            id='tools'
            label={toolsLabel}
            open={open.tools === true}
            onToggle={onToggle}
            summary={toolsSummary}
          >
            {tools.body}
          </StoreFold>
        ) : null
      ) : (
        <StoreFold
          id='orders'
          label={tools ? `订单与${toolsLabel}` : '订单'}
          open={open.orders === true}
          onToggle={onToggle}
          summary={orders.summary}
          live={orders.live}
        >
          {() => (
            <>
              {orders.body()}
              {tools ? tools.body() : null}
            </>
          )}
        </StoreFold>
      )}
    </>
  )
}

/** orders_position=side：订单收在账单下方。 */
export function StoreSideOrders({
  open,
  onToggle,
  orders,
}: {
  open: OpenFolds
  onToggle: (id: FoldId) => void
  orders: { summary: ReactNode; live?: ReactNode; body: () => ReactNode }
}) {
  return (
    <div className='-mx-4 mt-1 -mb-4 border-t'>
      <StoreFold
        id='orders'
        label='订单'
        open={open.orders === true}
        onToggle={onToggle}
        summary={orders.summary}
        live={orders.live}
      >
        {orders.body}
      </StoreFold>
    </div>
  )
}
