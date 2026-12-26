import { useEffect, useRef, useState } from 'react'
import * as RadioGroup from '@radix-ui/react-radio-group'
import { useMutation } from '@tanstack/react-query'
import {
  ArrowLeft,
  Box,
  Check,
  Globe,
  Package,
  SquareTerminal,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { GiB } from '@/features/cluster/model'
import { useDraft, type Draft, type Form, type PurposeId } from './draft'
import {
  DockerFields,
  HostField,
  ImageField,
  KeyField,
  KvmGate,
  NameField,
  PortField,
  SizeField,
  SystemField,
} from './fields'
import { KindTag, Left } from './machine-list'
import {
  bytes,
  cores,
  hostMemoryMb,
  LINUX_IMAGES,
  lines,
  spaced,
  SYSTEMS,
  type Amount,
  type Host,
  type Size,
} from './model'
import { FieldError, Fold } from './parts'
import { at, LOOPBACK, parsePorts, webUrl } from './ports'
import {
  createMachine,
  type Machine,
  type MachineJob,
  type MachineKind,
} from './queries'
import { rememberKey } from './ssh-key'

const MiB = 1024 ** 2

/** 按用途选：类型、镜像和端口跟着用途走，都还能改。 */
const PURPOSES: {
  id: PurposeId
  icon: typeof Globe
  title: string
  detail: string
  kind: MachineKind
  image: string
}[] = [
  {
    id: 'web',
    icon: Globe,
    title: '放一个网站',
    detail: '建好就能用浏览器打开',
    kind: 'docker',
    image: 'nginx',
  },
  {
    id: 'server',
    icon: SquareTerminal,
    title: '一台能登录的 Linux 服务器',
    detail: '用 SSH 登录，自己装软件，要等几分钟',
    kind: 'kvm',
    image: '',
  },
  {
    id: 'linux',
    icon: Box,
    title: '一个轻便的 Linux 环境',
    detail: '很快建好，适合试命令，不能用 SSH 登录',
    kind: 'docker',
    image: LINUX_IMAGES[0],
  },
  {
    id: 'own',
    icon: Package,
    title: '跑别的程序',
    detail: '自己填 Docker 镜像名，比如 redis:8',
    kind: 'docker',
    image: '',
  },
]

/** 新建：一页建完。左边选用途，右边写着要建的是什么、建好怎么用、还剩多少。 */
export function Composer({
  hosts,
  machines,
  init,
  retry,
  onTouch,
  onBack,
  onCreated,
}: {
  hosts: Host[]
  machines: Record<string, Machine[]>
  init: Draft
  /** 上次没建成，改一下再建：打开设置，并定位到要改的那一项。 */
  retry?: { field?: string }
  /** 开始填了：列表这时有变化，也不能把正在填的页面换掉。 */
  onTouch: () => void
  /** 没有机器时，页面本身就是新建，没有可以返回的地方。 */
  onBack?: () => void
  onCreated: (job: MachineJob, draft: Draft) => void
}) {
  const form = useDraft(hosts, machines, init)
  const { d, errors, missing } = form
  const { purpose } = d
  const [changing, setChanging] = useState(false)
  const root = useRef<HTMLDivElement>(null)
  const kvm = d.kind === 'kvm'
  const blocked = !!form.kvm.reason

  const create = useMutation({
    mutationFn: () => {
      const input = form.input()
      return createMachine(d.host, input).then((job) => {
        if (input.ssh_key) rememberKey(input.ssh_key)
        return job
      })
    },
    onSuccess: (job) => onCreated(job, d),
  })

  const field = retry?.field
  useEffect(() => {
    const input = field
      ? root.current?.querySelector<HTMLElement>(
          `[data-field=${field}] :is(input, textarea)`
        )
      : null
    input?.focus({ preventScroll: true })
    input?.scrollIntoView({ block: 'center' })
  }, [field])

  const pick = (id: PurposeId) => {
    const p = PURPOSES.find((x) => x.id === id)!
    onTouch()
    setChanging(false)
    create.reset()
    form.set({
      purpose: id,
      kind: p.kind,
      image: p.image,
      portsTouched: false,
    })
  }

  const submit = (
    <>
      <FieldError>{create.error?.message}</FieldError>
      <Button
        className='w-full'
        size='lg'
        disabled={!!missing}
        loading={create.isPending}
        onClick={() => create.mutate()}
      >
        {kvm ? '创建这台虚拟机' : '创建这台机器'}
      </Button>
      {missing ? (
        <p
          className='text-center text-xs text-muted-foreground'
          aria-live='polite'
        >
          {missing}
        </p>
      ) : null}
    </>
  )
  // 只有公钥和镜像名没有默认值，其余都收着；里面有要改的才自己打开。
  const attention =
    !!retry ||
    !form.size ||
    form.tight.length > 0 ||
    !!errors.name ||
    !!errors.env ||
    (!!errors.port && purpose !== 'own')

  return (
    <div ref={root}>
      <div className='mb-4'>
        {onBack ? (
          <Button
            variant='ghost'
            size='sm'
            className='-ms-2.5 mb-1'
            onClick={onBack}
          >
            <ArrowLeft aria-hidden='true' />
            返回机器列表
          </Button>
        ) : null}
        <h2 className='text-xl font-semibold text-balance'>想拿它做什么？</h2>
        {purpose ? null : (
          <p className='mt-1.5 text-sm text-pretty text-muted-foreground'>
            Docker 只跑一个程序，建得快、占得少。KVM
            是一台完整的虚拟服务器，能登录。
          </p>
        )}
      </div>
      <div className='grid gap-5 @4xl/content:grid-cols-[minmax(0,1fr)_20rem] @4xl/content:items-start @7xl/content:grid-cols-[minmax(0,1fr)_24rem] @7xl/content:gap-6'>
        <div className='min-w-0 space-y-5'>
          <div>
            <RadioGroup.Root
              aria-label='用途'
              value={purpose ?? ''}
              onValueChange={(v) => pick(v as PurposeId)}
              className='grid gap-2 @3xl/content:grid-cols-2 @3xl/content:gap-3'
            >
              {PURPOSES.map((p) => (
                <RadioGroup.Item
                  key={p.id}
                  value={p.id}
                  className={cn(
                    'group flex w-full min-w-0 items-start gap-3 rounded-xl border bg-card p-4 text-start transition-colors outline-none hover:border-select-border/60 focus-visible:ring-[3px] focus-visible:ring-ring/50 data-[state=checked]:border-select-border data-[state=checked]:bg-select-surface',
                    // 手机上选好后只留选中的那一行，创建按钮就在手边。
                    purpose &&
                      !changing &&
                      p.id !== purpose &&
                      '@max-3xl/content:hidden'
                  )}
                >
                  <p.icon
                    className='mt-0.5 size-5 shrink-0 text-muted-foreground group-data-[state=checked]:text-select-fg'
                    aria-hidden='true'
                  />
                  <span className='min-w-0 flex-1'>
                    <span className='flex flex-wrap items-center gap-x-2 gap-y-1 text-sm font-semibold group-data-[state=checked]:text-select-fg'>
                      {p.title}
                      <KindTag kind={p.kind} />
                    </span>
                    <span className='mt-1 block text-sm text-pretty text-muted-foreground'>
                      {p.detail}
                    </span>
                  </span>
                  <span className='mt-0.5 grid size-4 shrink-0 place-items-center rounded-full border group-data-[state=checked]:border-transparent group-data-[state=checked]:bg-select-solid group-data-[state=checked]:text-select-solid-fg'>
                    <RadioGroup.Indicator>
                      <Check
                        className='size-3'
                        strokeWidth={3}
                        aria-hidden='true'
                      />
                    </RadioGroup.Indicator>
                  </span>
                </RadioGroup.Item>
              ))}
            </RadioGroup.Root>
            {purpose && !changing ? (
              <Button
                variant='ghost'
                size='sm'
                className='-ms-2 mt-1 @3xl/content:hidden'
                onClick={() => setChanging(true)}
              >
                换一个用途
              </Button>
            ) : null}
          </div>

          {purpose ? (
            <KvmGate form={form} onDocker={() => pick('linux')} />
          ) : null}
          {purpose && !blocked ? (
            <>
              {kvm ? <KeyField form={form} /> : null}
              {purpose === 'own' ? (
                <>
                  <ImageField form={form} />
                  <PortField form={form} />
                </>
              ) : null}
              <Fold
                key={purpose}
                open={attention}
                title={
                  <>
                    <span className='font-medium text-foreground'>
                      更多设置
                    </span>
                    不改也能建
                  </>
                }
              >
                <div className='space-y-6 rounded-xl border bg-card p-4 sm:p-5'>
                  {hosts.length > 1 ? <HostField form={form} /> : null}
                  {purpose === 'web' ? <ImageField form={form} /> : null}
                  {purpose === 'server' || purpose === 'linux' ? (
                    <SystemField form={form} />
                  ) : null}
                  <SizeField form={form} />
                  {purpose === 'own' ? null : <PortField form={form} />}
                  <NameField form={form} />
                  {kvm ? null : <DockerFields form={form} />}
                </div>
              </Fold>
            </>
          ) : null}
        </div>

        <aside
          aria-label='要建的机器'
          className='min-w-0 rounded-xl border border-[var(--m-line)] bg-[var(--m-host)] p-4 @4xl/content:sticky @4xl/content:top-[calc(var(--app-header-height)+1rem)] @4xl/content:p-5'
        >
          <Summary form={form} chosen={!!purpose && !blocked} />
          {purpose ? (
            <div className='mt-5 hidden space-y-2 @4xl/content:block'>
              {submit}
            </div>
          ) : null}
        </aside>
      </div>
      {purpose ? (
        <div className='sticky bottom-[var(--bottom-inset)] z-30 -mx-3 mt-5 space-y-1.5 border-t bg-background px-3 py-3 sm:-mx-4 sm:px-4 @4xl/content:hidden'>
          {submit}
        </div>
      ) : null}
    </div>
  )
}

const sizeText = (s: Size) =>
  `${cores(s.cpus)} / ${bytes(s.memory_mb * MiB)}${s.disk_gb ? ` / 磁盘 ${s.disk_gb} GB` : ''}`

/** 建好后从哪里用它；端口对外开放时说清楚谁能打开。 */
function After({ form }: { form: Form }) {
  const { d, host } = form
  const address = host?.address ?? ''
  const ports = parsePorts(lines(d.ports))
  const open = ports.filter((p) => p.ip !== LOOPBACK)
  const urls = open.flatMap((p) =>
    d.kind === 'docker' ? (webUrl(d.image, p, address) ?? []) : []
  )
  const mono = (text: string) => (
    <span className='font-mono text-[13px] break-all'>{text}</span>
  )
  return (
    <div className='space-y-1.5 text-sm text-pretty'>
      {d.kind === 'kvm' ? (
        <p>这一页会给你登录命令，复制到终端就能登录。</p>
      ) : urls.length ? (
        <p>用浏览器打开 {mono(urls[0])}</p>
      ) : open.length ? (
        <p>从外面连 {mono(at(open[0].ip || address, open[0].host))}</p>
      ) : ports.length ? (
        <p>在宿主机上连 {mono(at(LOOPBACK, ports[0].host))}</p>
      ) : (
        <p>外面连不上它，要在宿主机上用命令进去。</p>
      )}
      {open.length ? (
        <p className='text-muted-foreground'>
          {open.map((p) => p.host).join('、')}{' '}
          端口对外开放，知道地址的人都能访问。
        </p>
      ) : null}
    </div>
  )
}

function Summary({ form, chosen }: { form: Form; chosen: boolean }) {
  const { d, host, hosts, size } = form
  const kvm = d.kind === 'kvm'
  const ports = parsePorts(lines(d.ports))
  const facts: [string, string][] = [
    ...(hosts.length > 1
      ? ([['宿主机', host?.name ?? '还没选']] as [string, string][])
      : []),
    kvm
      ? ['系统', SYSTEMS.find((s) => s.id === d.os)?.name ?? d.os]
      : ['镜像', d.image.trim() || '还没填'],
    ['大小', size ? sizeText(size) : '还没填'],
    ...(ports.length
      ? ([['端口', ports.map((p) => `${p.host} → ${p.guest}`).join('，')]] as [
          string,
          string,
        ][])
      : []),
    ...(d.name.trim() ? ([['名称', d.name.trim()]] as [string, string][]) : []),
  ]
  const section = 'mt-4 border-t border-[var(--m-line)] pt-4'
  return (
    <>
      <h3 className='text-base font-semibold'>
        {chosen
          ? '要建的机器'
          : `${host ? spaced(host.name).trimStart() : '宿主机'}还剩多少`}
      </h3>
      {chosen ? (
        <>
          <dl className='mt-3 grid grid-cols-[4.5rem_1fr] gap-x-3 gap-y-2 text-sm'>
            {facts.map(([k, v]) => (
              <div key={k} className='contents'>
                <dt className='text-muted-foreground'>{k}</dt>
                <dd className='break-all tabular-nums'>{v}</dd>
              </div>
            ))}
          </dl>
          <div className={section}>
            <p className='mb-1 text-sm font-medium'>建好后</p>
            <After form={form} />
          </div>
        </>
      ) : null}
      {host ? (
        <div className={chosen ? section : 'mt-3'}>
          {chosen ? (
            <p className='mb-3 text-sm font-medium'>
              它用满以后，{spaced(host.name)}还剩
            </p>
          ) : null}
          <Rest host={host} size={chosen ? size : null} />
        </div>
      ) : null}
    </>
  )
}

/** 现在的剩余量减去这台的上限。 */
function Rest({ host, size }: { host: Host; size: Size | null }) {
  const minus = (a: Amount | null, take: number) =>
    a && a.used != null ? { total: a.total, used: a.used + take } : null
  return (
    <dl className='grid grid-cols-3 gap-3'>
      <Left what='cpu' amount={minus(host.cpu, size?.cpus ?? 0)} plain />
      <Left
        what='memory'
        amount={minus(host.memory, size ? hostMemoryMb(size) * MiB : 0)}
        plain
      />
      <Left
        what='disk'
        amount={minus(host.disk, (size?.disk_gb ?? 0) * GiB)}
        plain
      />
    </dl>
  )
}
