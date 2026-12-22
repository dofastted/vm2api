import { useState } from 'react'
import { useMutation } from '@tanstack/react-query'
import { ChevronDown } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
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
import {
  DEFAULT_SIZE,
  lines,
  sizeOf,
  splitCommand,
  tooBig,
  type Host,
} from './model'
import { createMachine, type MachineInput } from './queries'
import { SizePicker } from './size-picker'

const IMAGES = ['debian:12', 'ubuntu:24.04', 'alpine:3', 'nginx', 'redis:8']

const RESTART = [
  { value: 'unless-stopped', label: '自动重启（手动关机后除外）' },
  { value: 'always', label: '总是自动重启' },
  { value: 'on-failure', label: '出错时重启' },
  { value: 'no', label: '不自动重启' },
]

export function CreateDialog({
  hosts,
  onClose,
  onCreated,
}: {
  hosts: Host[]
  onClose: () => void
  onCreated: (host: string) => void
}) {
  const usable = hosts.filter((h) => !h.blocked)
  const [hostId, setHostId] = useState(usable[0]?.id ?? '')
  const [image, setImage] = useState(IMAGES[0])
  const [size, setSize] = useState(DEFAULT_SIZE)
  const [more, setMore] = useState(false)
  const [name, setName] = useState('')
  const [ports, setPorts] = useState('')
  const [env, setEnv] = useState('')
  const [restart, setRestart] = useState(RESTART[0].value)
  const [cmd, setCmd] = useState('')
  const host = usable.find((h) => h.id === hostId)
  const picked = sizeOf(size)

  const create = useMutation({
    mutationFn: (input: MachineInput) => createMachine(hostId, input),
    onSuccess: () => {
      onCreated(hostId)
      onClose()
    },
  })

  const ready = host && image.trim() && picked && !tooBig(picked, host)

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent className='sm:max-w-xl'>
        <DialogHeader>
          <DialogTitle>新建机器</DialogTitle>
          <DialogDescription className='sr-only'>
            选镜像和大小，创建一台 Docker 机器
          </DialogDescription>
        </DialogHeader>
        <form
          autoComplete='off'
          className='min-w-0 space-y-5'
          onSubmit={(e) => {
            e.preventDefault()
            if (!ready || !picked) return
            create.mutate({
              kind: 'docker',
              image: image.trim(),
              ...picked,
              name: name.trim() || undefined,
              ports: lines(ports),
              env: lines(env),
              restart,
              cmd: splitCommand(cmd),
            })
          }}
        >
          {hosts.length > 1 ? (
            <div className='space-y-1.5'>
              <Label htmlFor='machine-host'>放在哪台宿主机</Label>
              <Select value={hostId} onValueChange={setHostId}>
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
            </div>
          ) : null}

          <div className='space-y-2'>
            <Label htmlFor='machine-image'>镜像</Label>
            <Input
              id='machine-image'
              value={image}
              onChange={(e) => setImage(e.target.value)}
              placeholder='镜像名:标签'
            />
            <div className='flex flex-wrap gap-1.5'>
              {IMAGES.map((i) => (
                <Button
                  key={i}
                  type='button'
                  size='sm'
                  variant='outline'
                  aria-pressed={image === i}
                  className={cn(
                    'h-7 px-2.5 text-xs font-normal',
                    image === i &&
                      'border-select-border bg-select-surface text-select-fg'
                  )}
                  onClick={() => setImage(i)}
                >
                  {i}
                </Button>
              ))}
            </div>
          </div>

          <div className='space-y-2'>
            <p className='text-sm font-medium'>大小</p>
            {host ? (
              <SizePicker draft={size} onChange={setSize} host={host} />
            ) : null}
          </div>

          <Collapsible open={more} onOpenChange={setMore}>
            <CollapsibleTrigger asChild>
              <Button type='button' variant='ghost' size='sm' className='-ms-2'>
                <ChevronDown
                  aria-hidden='true'
                  className={cn('transition-transform', more && 'rotate-180')}
                />
                更多设置
              </Button>
            </CollapsibleTrigger>
            <CollapsibleContent className='space-y-4 pt-3'>
              <div className='space-y-1.5'>
                <Label htmlFor='machine-name'>名称</Label>
                <Input
                  id='machine-name'
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                  placeholder='不填就自动起名'
                />
              </div>
              <div className='space-y-1.5'>
                <Label htmlFor='machine-ports'>端口（每行一个）</Label>
                <Textarea
                  id='machine-ports'
                  rows={2}
                  value={ports}
                  onChange={(e) => setPorts(e.target.value)}
                  placeholder='8080:80'
                />
                <p className='text-xs text-muted-foreground'>
                  宿主机端口:机器端口。例如 8080:80，UDP 写 53:53/udp
                </p>
              </div>
              <div className='space-y-1.5'>
                <Label htmlFor='machine-env'>环境变量（每行一个）</Label>
                <Textarea
                  id='machine-env'
                  rows={2}
                  value={env}
                  onChange={(e) => setEnv(e.target.value)}
                  placeholder='KEY=value'
                />
              </div>
              <div className='space-y-1.5'>
                <Label htmlFor='machine-restart'>重启策略</Label>
                <Select value={restart} onValueChange={setRestart}>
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
                  value={cmd}
                  onChange={(e) => setCmd(e.target.value)}
                  placeholder='不填就用镜像自带的'
                />
              </div>
            </CollapsibleContent>
          </Collapsible>

          {create.error ? (
            <p role='alert' className='text-sm break-words text-destructive'>
              {create.error.message}
            </p>
          ) : null}
          <DialogFooter>
            <Button type='button' variant='outline' onClick={onClose}>
              取消
            </Button>
            <Button type='submit' disabled={!ready} loading={create.isPending}>
              创建
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}
