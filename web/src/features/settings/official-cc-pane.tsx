import { ChevronDown } from 'lucide-react'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Switch } from '@/components/ui/switch'

type OfficialCcConfig = Record<string, unknown>

const TIMEOUTS: [number, string][] = [
  [30000, '30 秒'],
  [60000, '1 分钟'],
  [120000, '2 分钟'],
  [240000, '4 分钟'],
  [480000, '8 分钟'],
  [900000, '15 分钟'],
]

const MEMORY: [string, string][] = [
  ['250m', '250 MB'],
  ['500m', '500 MB（推荐）'],
  ['512m', '512 MB'],
  ['1g', '1 GB'],
  ['2g', '2 GB'],
  ['4g', '4 GB'],
  ['8g', '8 GB'],
]

const BASIC: [string, string, string, boolean][] = [
  [
    'enabled',
    '授权后自动初装',
    '完成 OAuth 授权后自动执行一次官方 hello 预激活',
    true,
  ],
  [
    'sync_telemetry',
    '发布原生遥测策略',
    '仅同步已保存的 telemetry_disabled 开关，不会把环境变量 0 当作开启',
    false,
  ],
]

const ADVANCED: [string, string, string][] = [
  ['wipe', '初装前清空旧状态', '每次重新授权后先清空旧会话状态再初始化'],
  [
    'apply_seed',
    '初装后覆写配置',
    '官方初装完成后写入当前实例初始化配置与环境变量',
  ],
  [
    'reconcile_fingerprint',
    '对齐官方设备指纹',
    '使用实例 machineID 覆盖 device_id',
  ],
]

function SwitchRow({
  id,
  label,
  hint,
  checked,
  onChange,
}: {
  id: string
  label: string
  hint: string
  checked: boolean
  onChange: (v: boolean) => void
}) {
  return (
    <div className='flex items-center justify-between gap-3 py-1.5'>
      <div className='min-w-0'>
        <Label htmlFor={id} className='text-sm font-normal'>
          {label}
        </Label>
        <p className='text-xs text-muted-foreground'>{hint}</p>
      </div>
      <Switch id={id} checked={checked} onCheckedChange={onChange} />
    </div>
  )
}

export function OfficialCcSettingsPane({
  config,
  onChange,
}: {
  config: OfficialCcConfig
  onChange: (next: OfficialCcConfig) => void
}) {
  const set = (patch: OfficialCcConfig) => onChange({ ...config, ...patch })
  const timeout = Number(config.timeout_ms ?? 240000)
  const memory = String(config.memory ?? '500m')
  const timeouts = TIMEOUTS.some(([v]) => v === timeout)
    ? TIMEOUTS
    : [
        ...TIMEOUTS,
        [timeout, `${Math.round(timeout / 1000)} 秒`] as [number, string],
      ]

  return (
    <Card>
      <CardHeader className='pb-2'>
        <CardTitle className='text-sm'>官方 Claude Code 初装</CardTitle>
      </CardHeader>
      <CardContent className='space-y-3'>
        <p className='text-xs text-muted-foreground'>
          配置账号授权后的官方初始化流程。启用后在完成授权时自动执行官方
          hello，保留既有设备身份、配置与原生会话记录，不把重新授权当作新设备。初装固定经由本地
          Rust cli-hop 通道发起（此处不能改为
          HTTP）；后续正式推理的数据面仍按实例配置执行。「发布原生遥测策略」仅同步已保存的
          telemetry_disabled，不读取
          CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC，不会自动开启遥测或改写凭据，也不会为此重启实例。
        </p>

        <div className='divide-y'>
          {BASIC.map(([key, label, hint, defaultOn]) => (
            <SwitchRow
              key={key}
              id={`occ-${key}`}
              label={label}
              hint={hint}
              checked={defaultOn ? config[key] !== false : config[key] === true}
              onChange={(v) => set({ [key]: v })}
            />
          ))}
        </div>

        <Collapsible>
          <CollapsibleTrigger className='inline-flex min-h-11 cursor-pointer items-center gap-1.5 rounded-md px-2 text-sm text-muted-foreground transition-colors hover:bg-accent hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none [&[data-state=open]>svg]:rotate-180'>
            高级设置
            <ChevronDown
              className='size-4 transition-transform duration-150'
              aria-hidden
            />
          </CollapsibleTrigger>
          <CollapsibleContent className='space-y-3 pt-3'>
            <div className='divide-y'>
              {ADVANCED.map(([key, label, hint]) => (
                <SwitchRow
                  key={key}
                  id={`occ-${key}`}
                  label={label}
                  hint={hint}
                  checked={config[key] !== false}
                  onChange={(v) => set({ [key]: v })}
                />
              ))}
            </div>

            <div className='space-y-1.5'>
              <Label htmlFor='occ-hello'>hello 提示词</Label>
              <Input
                id='occ-hello'
                maxLength={200}
                placeholder='hello'
                aria-describedby='occ-hello-hint'
                value={String(config.hello_prompt ?? 'hello')}
                onChange={(e) => set({ hello_prompt: e.target.value })}
                onBlur={(e) => {
                  if (!e.target.value.trim()) set({ hello_prompt: 'hello' })
                }}
              />
              <p id='occ-hello-hint' className='text-xs text-muted-foreground'>
                留空失焦后自动恢复为 hello
              </p>
            </div>

            <div className='grid gap-3 sm:grid-cols-2'>
              <div className='space-y-1.5'>
                <Label htmlFor='occ-timeout'>单轮超时</Label>
                <Select
                  value={String(timeout)}
                  onValueChange={(v) => set({ timeout_ms: Number(v) })}
                >
                  <SelectTrigger id='occ-timeout'>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    {timeouts.map(([v, l]) => (
                      <SelectItem key={v} value={String(v)}>
                        {l}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
              <div className='space-y-1.5'>
                <Label htmlFor='occ-memory'>初装内存</Label>
                <Select
                  value={memory}
                  onValueChange={(v) => set({ memory: v })}
                >
                  <SelectTrigger id='occ-memory'>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    {MEMORY.map(([v, l]) => (
                      <SelectItem key={v} value={v}>
                        {l}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
            </div>

            <p className='text-xs text-muted-foreground'>
              初装固定经本地 cli-hop 通道执行（对应
              inference.engine=rust），保存配置不会将 official_cc.inference
              改写为 http；三种内核模式请在「内核」页切换。执行 hello
              后会在实例内调用 CLI /usage，失败最多重试 2 次；优先取官方 OAuth
              profile 等级，缺失时按完整官方 usage 推断。默认完成后不常驻。
            </p>
          </CollapsibleContent>
        </Collapsible>
      </CardContent>
    </Card>
  )
}
