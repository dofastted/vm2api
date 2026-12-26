import { useId, useState } from 'react'
import { Plus, ShieldAlert, TriangleAlert, X } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Textarea } from '@/components/ui/textarea'
import { ChoiceTiles, Segmented } from '@/components/choice-tiles'
import type { Form } from './draft'
import { kvmFix } from './guide'
import { LINUX_IMAGES, lines, RESTART, spaced, SYSTEMS } from './model'
import { Command, FieldError, Working } from './parts'
import { freeFrom, LOOPBACK, parsePort, portText, type Port } from './ports'
import { SizePicker } from './size-picker'
import {
  checkKey,
  isPrivateKey,
  KEY_COMMANDS,
  myComputer,
  type Computer,
} from './ssh-key'

const EVERYONE = 'all'

/** 写得不完整的行也要留着，不能因为解析不了就丢掉。 */
const toRows = (text: string): Port[] =>
  lines(text).map((l) => {
    const [host = '', guest = ''] = l.split(':')
    return parsePort(l) ?? { ip: '', host, guest, proto: 'tcp' }
  })

/** 端口：一行一条，左边从外面访问，右边是机器里的。也能直接手写。 */
export function PortField({ form }: { form: Form }) {
  const { d, set, taken, errors } = form
  const id = useId()
  const kvm = d.kind === 'kvm'
  const [raw, setRaw] = useState(false)
  // 行内容自己记着：填到一半的行还不是一条合法的映射，不能靠文本来回换算。
  const [rows, setRows] = useState(() => toRows(d.ports))
  const [seen, setSeen] = useState(d.ports)
  if (seen !== d.ports) {
    setSeen(d.ports)
    setRows(toRows(d.ports))
  }
  const write = (next: Port[]) => {
    const ports = next.map(portText).join('\n')
    setRows(next)
    setSeen(ports)
    set({ ports, portsTouched: true })
  }
  const edit = (i: number, patch: Partial<Port>) =>
    write(rows.map((r, k) => (k === i ? { ...r, ...patch } : r)))

  return (
    <div className='space-y-2' data-field='port'>
      <div>
        <p className='text-sm font-medium'>端口</p>
        <p className='mt-0.5 text-xs text-muted-foreground'>
          {kvm
            ? 'SSH 登录的端口会自动开好，这里只填别的程序要用的。建好后不能再加。'
            : '要从外面访问就得开端口，建好后不能再加。'}
        </p>
      </div>
      {raw ? (
        <>
          <Textarea
            aria-label='端口（每行一个）'
            rows={3}
            className='font-mono text-sm'
            value={d.ports}
            onChange={(e) => set({ ports: e.target.value, portsTouched: true })}
            placeholder='8080:80'
          />
          <p className='text-xs text-muted-foreground'>
            宿主机端口:机器端口。例如 8080:80，UDP 写 53:53/udp，只给宿主机用写
            127.0.0.1:6379:6379
          </p>
        </>
      ) : (
        <div className='@container space-y-2'>
          {rows.map((p, i) => (
            <div
              key={i}
              className='grid grid-cols-[1fr_1fr_auto] items-end gap-2 @lg:grid-cols-[1fr_1fr_5.5rem_10rem_auto]'
            >
              {(
                [
                  ['host', '从外面访问的端口'],
                  ['guest', '机器里的端口'],
                ] as const
              ).map(([key, label]) => (
                <div key={key} className='min-w-0 space-y-1'>
                  <Label
                    htmlFor={`${id}-${key}-${i}`}
                    className='text-xs font-normal text-muted-foreground'
                  >
                    {label}
                  </Label>
                  <Input
                    id={`${id}-${key}-${i}`}
                    inputMode='numeric'
                    value={p[key]}
                    onChange={(e) =>
                      edit(i, { [key]: e.target.value.replace(/[^\d]/g, '') })
                    }
                  />
                </div>
              ))}
              <Button
                type='button'
                size='icon'
                variant='ghost'
                className='@lg:order-last'
                aria-label={`去掉端口 ${p.host}`}
                onClick={() => write(rows.filter((_, k) => k !== i))}
              >
                <X aria-hidden='true' />
              </Button>
              <Select
                value={p.proto}
                onValueChange={(v) => edit(i, { proto: v as Port['proto'] })}
              >
                <SelectTrigger aria-label='协议' className='w-full'>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value='tcp'>TCP</SelectItem>
                  <SelectItem value='udp'>UDP</SelectItem>
                </SelectContent>
              </Select>
              <Select
                value={p.ip || EVERYONE}
                onValueChange={(v) => edit(i, { ip: v === EVERYONE ? '' : v })}
              >
                <SelectTrigger aria-label='谁能访问' className='w-full'>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value={EVERYONE}>外面都能访问</SelectItem>
                  <SelectItem value={LOOPBACK}>只有宿主机自己</SelectItem>
                  {p.ip && p.ip !== LOOPBACK ? (
                    <SelectItem value={p.ip}>只走 {p.ip}</SelectItem>
                  ) : null}
                </SelectContent>
              </Select>
            </div>
          ))}
        </div>
      )}
      <FieldError>{errors.port}</FieldError>
      {toRows(d.ports).some((p) => p.guest === '6379' && p.ip !== LOOPBACK) ? (
        <p className='flex gap-1.5 text-sm text-[color:var(--status-caution)]'>
          <ShieldAlert className='mt-0.5 size-4 shrink-0' aria-hidden='true' />
          Redis
          默认没有密码，开给外面后谁都能连。没有特别需要就选「只有宿主机自己」。
        </p>
      ) : null}
      <div className='flex flex-wrap items-center gap-x-1'>
        {raw ? null : (
          <Button
            type='button'
            size='sm'
            variant='ghost'
            className='-ms-2'
            onClick={() =>
              write([
                ...rows,
                {
                  ip: '',
                  host: freeFrom(8080, [...taken, ...rows]),
                  guest: kvm ? '3000' : '80',
                  proto: 'tcp',
                },
              ])
            }
          >
            <Plus aria-hidden='true' />
            {rows.length ? '再开一个端口' : '开一个端口'}
          </Button>
        )}
        <Button
          type='button'
          size='sm'
          variant='ghost'
          className={raw ? '-ms-2' : 'text-muted-foreground'}
          onClick={() => setRaw(!raw)}
        >
          {raw ? '改回一条一条填' : '直接手写'}
        </Button>
      </div>
    </div>
  )
}

export function ImageField({ form }: { form: Form }) {
  return (
    <div className='space-y-1.5' data-field='image'>
      <Label htmlFor='machine-image'>镜像名</Label>
      <Input
        id='machine-image'
        className='font-mono text-sm'
        value={form.d.image}
        onChange={(e) => form.set({ image: e.target.value })}
        placeholder='镜像名:标签，例如 redis:8'
      />
    </div>
  )
}

/** 系统：KVM 选官方系统，轻便环境选同名的 Docker 镜像。 */
export function SystemField({ form }: { form: Form }) {
  const { d, set } = form
  const kvm = d.kind === 'kvm'
  return (
    <div className='space-y-2' data-field='image'>
      <p className='text-sm font-medium'>系统</p>
      <ChoiceTiles
        label='系统'
        value={kvm ? d.os : d.image}
        onChange={(v) => set(kvm ? { os: v } : { image: v })}
        className={kvm ? 'grid-cols-2' : 'sm:grid-cols-3'}
        choices={
          kvm
            ? SYSTEMS.map((s) => ({ value: s.id, title: s.name }))
            : LINUX_IMAGES.map((i) => ({ value: i, title: i }))
        }
      />
    </div>
  )
}

export function SizeField({ form }: { form: Form }) {
  const { d, set, host, tight } = form
  return (
    <div className='space-y-2'>
      <p className='text-sm font-medium'>大小</p>
      {host ? (
        <SizePicker
          draft={d.size}
          onChange={(size) => set({ size })}
          host={host}
          kind={d.kind}
        />
      ) : null}
      {host && tight.length ? (
        <div className='flex gap-2 rounded-lg bg-[var(--status-caution-bg)] p-3 text-sm text-[color:var(--status-caution)]'>
          <TriangleAlert
            className='mt-0.5 size-4 shrink-0'
            aria-hidden='true'
          />
          <div className='space-y-1'>
            <p className='font-medium'>
              能建，但{spaced(host.name)}现在的剩余不够这台用满。
            </p>
            {tight.map((t) => (
              <p key={t}>{t}</p>
            ))}
          </div>
        </div>
      ) : null}
    </div>
  )
}

export function HostField({ form }: { form: Form }) {
  const { d, set, hosts } = form
  return (
    <div className='space-y-2'>
      <Label htmlFor='machine-host'>放在哪台宿主机</Label>
      <Select value={d.host} onValueChange={(host) => set({ host })}>
        <SelectTrigger id='machine-host' className='w-full'>
          <SelectValue placeholder='没有可用的宿主机' />
        </SelectTrigger>
        <SelectContent>
          {hosts.map((h) => (
            <SelectItem key={h.id} value={h.id} disabled={!!h.blocked}>
              {h.name}
              {h.blocked ? '（不可用）' : ''}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      {hosts.map((h) =>
        h.blocked ? (
          <p key={h.id} className='text-xs break-words text-muted-foreground'>
            {h.name} 不能用：{h.blocked}
          </p>
        ) : null
      )}
    </div>
  )
}

export function NameField({ form }: { form: Form }) {
  return (
    <div className='space-y-1.5' data-field='name'>
      <Label htmlFor='machine-name'>名称</Label>
      <Input
        id='machine-name'
        value={form.d.name}
        onChange={(e) => form.set({ name: e.target.value })}
        placeholder='不填就自动起名'
      />
      <FieldError>{form.errors.name}</FieldError>
    </div>
  )
}

/** 只有 Docker 有的三项。 */
export function DockerFields({ form }: { form: Form }) {
  const { d, set, errors } = form
  return (
    <>
      <div className='space-y-1.5'>
        <Label htmlFor='machine-env'>环境变量（每行一个）</Label>
        <Textarea
          id='machine-env'
          rows={2}
          className='font-mono text-sm'
          value={d.env}
          onChange={(e) => set({ env: e.target.value })}
          placeholder='KEY=value'
        />
        <FieldError>{errors.env}</FieldError>
      </div>
      <div className='space-y-1.5'>
        <Label htmlFor='machine-restart'>重启策略</Label>
        <Select value={d.restart} onValueChange={(restart) => set({ restart })}>
          <SelectTrigger id='machine-restart' className='w-full'>
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {RESTART.map((r) => (
              <SelectItem key={r.value} value={r.value}>
                {r.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>
      <div className='space-y-1.5'>
        <Label htmlFor='machine-cmd'>启动命令</Label>
        <Input
          id='machine-cmd'
          className='font-mono text-sm'
          value={d.cmd}
          onChange={(e) => set({ cmd: e.target.value })}
          placeholder='不填就用镜像自带的'
        />
      </div>
    </>
  )
}

/** 公钥输入框。私钥在粘贴、拖入或输入的那一刻就拦掉，不进页面状态，也不会发出去。 */
function KeyInput({ form }: { form: Form }) {
  const [caught, setCaught] = useState(false)
  const { d, set, key } = form
  const block = () => {
    setCaught(true)
    set({ sshKey: '' })
  }
  return (
    <div className='space-y-2'>
      <Label htmlFor='machine-ssh-key'>
        把显示出来的那一行（ssh- 开头）贴到这里
      </Label>
      <Textarea
        id='machine-ssh-key'
        rows={4}
        spellCheck={false}
        autoComplete='off'
        aria-invalid={caught || key.state === 'bad' || undefined}
        aria-describedby='machine-ssh-key-hint'
        className='font-mono text-xs break-all'
        value={d.sshKey}
        onPaste={(e) => {
          const text = e.clipboardData.getData('text')
          if (isPrivateKey(text)) {
            e.preventDefault()
            block()
            return
          }
          // 整段贴进来的公钥直接替换旧内容，免得两行拼在一起。
          if (checkKey(text).state === 'ok') {
            e.preventDefault()
            setCaught(false)
            set({ sshKey: text.trim() })
          }
        }}
        onDrop={(e) => {
          if (isPrivateKey(e.dataTransfer.getData('text'))) {
            e.preventDefault()
            block()
          }
        }}
        onChange={(e) => {
          if (isPrivateKey(e.target.value)) return block()
          setCaught(false)
          set({ sshKey: e.target.value })
        }}
        placeholder='ssh-ed25519 AAAA…'
      />
      <div id='machine-ssh-key-hint'>
        {caught ? (
          <div
            role='alert'
            className='flex gap-2 rounded-lg bg-[var(--status-bad-bg)] p-3 text-sm text-[color:var(--status-bad)]'
          >
            <ShieldAlert
              className='mt-0.5 size-4 shrink-0'
              aria-hidden='true'
            />
            <div className='space-y-1'>
              <p className='font-medium'>
                这是私钥，已经拦下，没有填进来，也没有发出去。
              </p>
              <p>
                私钥只能留在自己电脑上，不要发给任何人或任何网页。这里要的是公钥：文件名以
                .pub 结尾，内容以 ssh- 开头。
              </p>
            </div>
          </div>
        ) : key.state === 'bad' ? (
          <FieldError>{key.text}</FieldError>
        ) : key.state === 'ok' ? (
          <p
            role='status'
            className='text-sm break-words text-[color:var(--status-ok)]'
          >
            公钥没问题{key.comment ? `（${key.comment}）` : ''}。{key.note}
          </p>
        ) : null}
      </div>
    </div>
  )
}

/** 公钥：一条命令搞定，有就显示，没有就先生成。用过的公钥直接带出来。 */
export function KeyField({ form }: { form: Form }) {
  const { key } = form
  const [pc, setPc] = useState<Computer>(myComputer)
  const [edit, setEdit] = useState(key.state !== 'ok')
  const c = KEY_COMMANDS[pc]
  if (!edit && key.state === 'ok') {
    return (
      <div className='flex flex-wrap items-center gap-x-3 gap-y-1'>
        <p className='text-sm break-all'>
          <span className='font-medium'>SSH 公钥</span>：用上次的
          {key.comment ? `（${key.comment}）` : ''}
        </p>
        <Button
          type='button'
          size='sm'
          variant='outline'
          onClick={() => setEdit(true)}
        >
          换一个公钥
        </Button>
      </div>
    )
  }
  return (
    <div className='rounded-xl border bg-card p-4'>
      <p className='text-sm font-semibold'>
        贴上你电脑的 SSH 公钥，以后用它登录
      </p>
      <div className='mt-4 grid gap-5 @5xl/content:grid-cols-2 @5xl/content:gap-6'>
        <div className='min-w-0 space-y-3'>
          <Segmented
            label='你的电脑'
            value={pc}
            onChange={setPc}
            itemClassName='pointer-coarse:h-10'
            options={[
              { value: 'unix', label: KEY_COMMANDS.unix.name },
              { value: 'windows', label: KEY_COMMANDS.windows.name },
            ]}
          />
          <p className='text-sm text-pretty'>
            {c.open}运行这条命令，没有公钥时会先生成一个：
          </p>
          <Command text={c.run} label='复制命令' />
          <p className='text-xs text-pretty text-muted-foreground'>
            问 passphrase 时直接按两次回车；问 Overwrite 时输入 n。
            {pc === 'windows'
              ? '提示找不到 ssh-keygen，就在「设置 → 可选功能」里装「OpenSSH 客户端」。'
              : ''}
          </p>
        </div>
        <KeyInput form={form} />
      </div>
    </div>
  )
}

/** KVM 能不能建：正在检查，或者不能建的原因、怎么办、换一台。能建时不显示。 */
export function KvmGate({
  form,
  onDocker,
}: {
  form: Form
  onDocker: () => void
}) {
  const { host, hosts, kvm, set } = form
  if (!host) return null
  if (kvm.checking) {
    return <Working>正在检查{spaced(host.name)}能不能建虚拟机…</Working>
  }
  if (!kvm.reason) return null
  const fix = kvmFix(kvm.reason)
  return (
    <div
      role='alert'
      className='space-y-3 rounded-lg border border-[color-mix(in_oklab,var(--status-warn)_45%,transparent)] p-4 text-sm'
    >
      <div className='space-y-1'>
        <p className='font-medium text-[color:var(--status-warn)]'>
          {spaced(host.name).trimStart()}不能建 KVM 虚拟机
        </p>
        <p className='break-words'>{kvm.reason}</p>
        {fix ? <p>{fix}</p> : null}
      </div>
      <div className='flex flex-wrap gap-2'>
        <Button type='button' size='sm' onClick={onDocker}>
          改建 Docker 机器
        </Button>
        {hosts
          .filter((h) => !h.blocked && h.id !== host.id)
          .map((h) => (
            <Button
              key={h.id}
              type='button'
              size='sm'
              variant='outline'
              onClick={() => set({ host: h.id })}
            >
              换到 {h.name}
            </Button>
          ))}
        <Button type='button' size='sm' variant='outline' onClick={kvm.recheck}>
          重新检查
        </Button>
      </div>
    </div>
  )
}
