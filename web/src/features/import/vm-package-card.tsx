import { useEffect, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { RuntimeType } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Progress } from '@/components/ui/progress'
import { Textarea } from '@/components/ui/textarea'
import { ChoiceTiles } from '@/components/choice-tiles'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  CRAG_DEBIAN13_SLOT_NOTICE,
  isCragDebian13Kernel,
} from '@/features/vm/create-options'
import { kvmAvailabilityFromLocal } from '@/features/vm/machine-spec'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import { readPackageFacts } from '@/features/vm/vm-package-view'

type ImportResult = {
  vm?: { id?: string; status?: string }
  renamed_from?: string | null
  start_error?: string | null
  official_cc_bootstrap?: { scheduled?: boolean; reason?: string } | null
  probe?: { ok?: boolean; error?: string } | null
}

export function progressOf(
  result: ImportResult | null,
  busy: boolean,
  tick: number
) {
  if (busy) {
    return {
      value: Math.min(88, 12 + tick),
      label: '正在创建槽位',
      detail: '',
    }
  }
  if (!result?.vm?.id) return null
  const started = !result.start_error
  const gptSlot = result.official_cc_bootstrap?.reason === 'gpt_slot'
  const installed = gptSlot || !!result.official_cc_bootstrap?.scheduled
  const probed = !!result.probe?.ok
  const value = probed ? 100 : installed ? 75 : started ? 50 : 25
  const label = !started
    ? `已创建 ${result.vm.id}，启动未完成`
    : !installed
      ? `${result.vm.id} 已启动，初装未排队`
      : !probed
        ? gptSlot
          ? `${result.vm.id} 已启动，探测未完成`
          : `${result.vm.id} 初装已排队，探测未完成`
        : `${result.vm.id} 已创建`
  const renamed = result.renamed_from
    ? `${result.renamed_from} 已占用，落到 ${result.vm.id}`
    : ''
  const failure =
    result.start_error ||
    result.probe?.error ||
    (gptSlot ? '' : result.official_cc_bootstrap?.reason) ||
    ''
  const detail = [renamed, failure].filter(Boolean).join('；')
  return { value, label, detail }
}

export function applyPackageRuntimeOverride(
  doc: unknown,
  runtimeType: RuntimeType
): unknown {
  if (!doc || typeof doc !== 'object' || Array.isArray(doc)) return doc
  const root = doc as Record<string, unknown>
  const vm =
    root.vm && typeof root.vm === 'object' && !Array.isArray(root.vm)
      ? (root.vm as Record<string, unknown>)
      : null
  return {
    ...root,
    runtime_type: runtimeType,
    ...(vm ? { vm: { ...vm, runtime_type: runtimeType } } : {}),
  }
}

export function VmPackageImportCard() {
  const qc = useQueryClient()
  const createOptions = useQuery(vmCreateOptionsQueryOptions())
  const fileRef = useRef<HTMLInputElement>(null)
  const [text, setText] = useState('')
  const [parseError, setParseError] = useState('')
  const [result, setResult] = useState<ImportResult | null>(null)
  const [tick, setTick] = useState(0)
  const [codexRuntimeOverride, setCodexRuntimeOverride] =
    useState<RuntimeType | null>(null)
  const importPackage = useMutation({
    mutationFn: (body: unknown) =>
      api<ImportResult>('/api/panel/vms/package', {
        method: 'POST',
        body: JSON.stringify(body),
      }),
    onSuccess: async (data) => {
      setResult(data)
      const id = data?.vm?.id
      toast.success(
        data?.renamed_from
          ? `${data.renamed_from} 已占用，已创建 ${id}`
          : `已创建 ${id || '虚拟机'}`
      )
      await qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey })
    },
    onError: (e: Error) => toast.error(e.message || '导入失败'),
  })

  const busy = importPackage.isPending
  useEffect(() => {
    if (!busy) return
    const timer = window.setInterval(() => setTick((n) => n + 4), 400)
    return () => window.clearInterval(timer)
  }, [busy])

  const facts = parseError ? null : readPackageFacts(text)
  const codexPackage = !!(facts && facts.ok && facts.isCodex)
  const kvmAvail = kvmAvailabilityFromLocal({
    fetching: createOptions.isFetching,
    error: createOptions.error,
    kvm: createOptions.data?.kvm,
  })
  const kvmBlocked =
    kvmAvail.status === 'disabled' || kvmAvail.status === 'unknown'
  const rawCodexRuntime: RuntimeType =
    codexRuntimeOverride ??
    (facts && facts.ok ? facts.runtimeType : null) ??
    'host'
  const codexRuntime: RuntimeType =
    rawCodexRuntime === 'kvm' && kvmBlocked ? 'host' : rawCodexRuntime
  const codexRuntimeLabel =
    codexRuntime === 'host'
      ? '宿主机服务'
      : codexRuntime === 'kvm'
        ? '虚拟机 (KVM)'
        : '容器 (Docker)'

  const submit = () => {
    let parsed: unknown
    try {
      parsed = JSON.parse(text)
    } catch {
      setParseError('JSON 无效，请检查格式后重试')
      return
    }
    setParseError('')
    setTick(0)
    setResult(null)
    importPackage.mutate(
      codexPackage ? applyPackageRuntimeOverride(parsed, codexRuntime) : parsed
    )
  }

  const cragOsPackage = !!(
    facts &&
    facts.ok &&
    !facts.isCodex &&
    isCragDebian13Kernel(facts.kernel)
  )
  const progress = progressOf(result, busy, tick)
  const summary =
    facts && facts.ok
      ? [
          facts.id,
          facts.platform,
          codexPackage ? codexRuntimeLabel : facts.runtime,
          cragOsPackage ? 'CRAG Debian 13' : null,
          facts.proxy,
          facts.credential,
        ]
          .filter(Boolean)
          .join(' · ')
      : ''

  return (
    <div className='space-y-4'>
      <p className='max-w-[62ch] text-sm leading-relaxed text-muted-foreground'>
        用一份 JSON 创建槽位。GPT 包默认走宿主机服务（不使用容器 /
        KVM），也可按需切回 Docker / KVM；带了 SOCKS5 就建代理并绑定，id
        被占用时顺延到下一个空号。
      </p>
      <Textarea
        className='h-56 font-mono text-[13px] leading-relaxed'
        spellCheck={false}
        value={text}
        disabled={busy}
        aria-label='虚拟机包 JSON'
        placeholder='把 vm2api-vm-package 贴在这里'
        onChange={(e) => {
          setText(e.target.value)
          setCodexRuntimeOverride(null)
          if (parseError) setParseError('')
        }}
      />
      {parseError ? (
        <p className='text-xs text-destructive'>{parseError}</p>
      ) : facts && !facts.ok ? (
        <p className='text-xs text-destructive'>{facts.error}</p>
      ) : summary ? (
        <div className='space-y-3'>
          <p className='truncate font-mono text-xs text-muted-foreground'>
            {summary}
          </p>
          {codexPackage ? (
            <div className='space-y-2 rounded-lg border bg-muted/20 p-3'>
              <div className='space-y-0.5'>
                <p className='text-xs font-medium text-foreground'>
                  GPT 运行形态
                </p>
                <p className='text-xs text-muted-foreground'>
                  默认直接使用宿主机服务（不使用容器 /
                  KVM）；如确需兼容旧方式也可改选 Docker 或 KVM。
                </p>
              </div>
              <ChoiceTiles
                label='导入包运行形态'
                value={codexRuntime}
                onChange={(next) => setCodexRuntimeOverride(next)}
                choices={[
                  {
                    value: 'host',
                    title: '宿主机服务（推荐）',
                    detail: '不使用容器 / KVM，复用宿主机 Rust Codex 内核。',
                  },
                  {
                    value: 'docker',
                    title: '容器 (Docker)',
                    detail: '兼容旧形态：创建轻量占位容器。',
                  },
                  {
                    value: 'kvm',
                    title: '虚拟机 (KVM)',
                    detail:
                      kvmAvail.status === 'disabled' ||
                      kvmAvail.status === 'unknown'
                        ? kvmAvail.reason
                        : '独立内核与硬件指纹，需宿主 /dev/kvm。',
                    disabled: kvmBlocked,
                  },
                ]}
              />
            </div>
          ) : null}
          {cragOsPackage ? (
            <p
              role='note'
              className='text-xs text-[color:var(--status-caution)]'
            >
              {CRAG_DEBIAN13_SLOT_NOTICE}
            </p>
          ) : null}
        </div>
      ) : null}
      {progress ? (
        <div className='space-y-2'>
          <div className='flex items-baseline justify-between gap-3'>
            <p className='text-sm'>{progress.label}</p>
            <p className='text-xs text-muted-foreground tabular-nums'>
              {Math.round(progress.value)}%
            </p>
          </div>
          <Progress value={progress.value} />
          {progress.detail ? (
            <p className='text-xs text-muted-foreground'>{progress.detail}</p>
          ) : null}
        </div>
      ) : null}
      <div className='flex flex-wrap gap-2'>
        <input
          ref={fileRef}
          type='file'
          accept='application/json,.json'
          className='hidden'
          onChange={(e) => {
            const file = e.target.files?.[0]
            e.target.value = ''
            if (!file) return
            file.text().then((raw) => {
              setText(raw)
              setCodexRuntimeOverride(null)
              setParseError('')
              setResult(null)
            })
          }}
        />
        <Button
          size='sm'
          variant='outline'
          disabled={busy}
          onClick={() => fileRef.current?.click()}
        >
          选择文件
        </Button>
        <Button size='sm' disabled={!text.trim() || busy} onClick={submit}>
          {busy
            ? '创建中…'
            : codexPackage && codexRuntime === 'host'
              ? '导入并创建宿主机槽'
              : '创建槽位'}
        </Button>
      </div>
    </div>
  )
}
