import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { ArrowRight } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { QueryGate } from '@/components/query-gate'
import { VM_LOCALES, computerOsLabel } from '@/features/vm/create-options'
import { normalizeVmConfig } from '@/features/vm/machine-spec'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import { databaseCountForOs } from './custom-spec-model'

export function SpecImportChoices() {
  const options = useQuery({
    ...vmCreateOptionsQueryOptions(),
    refetchOnMount: 'always',
  })
  const cfg = normalizeVmConfig(options.data?.vm)
  const locale =
    VM_LOCALES.find(([value]) => value === cfg.default_locale)?.[1] ??
    cfg.default_locale
  const db = options.data?.computer_database
  const linuxCount = databaseCountForOs(db, 'linux')
  const macosCount = databaseCountForOs(db, 'macos')
  const windowsCount = databaseCountForOs(db, 'windows')
  const totalCount = linuxCount + macosCount + windowsCount
  const dbBreakdown = [
    linuxCount ? `Linux ${linuxCount}` : null,
    macosCount ? `macOS ${macosCount}` : null,
    windowsCount ? `Windows ${windowsCount}` : null,
  ]
    .filter(Boolean)
    .join(' / ')
  const choices = [
    {
      id: 'default',
      name: '已保存的默认设置',
      detail: `${cfg.default_platform === 'openai' ? 'GPT · 宿主机' : `Claude · ${cfg.default_runtime === 'kvm' ? '虚拟机' : '容器'}`} · ${locale}`,
    },
    ...(totalCount
      ? [
          {
            id: 'user_db',
            name: '共享真机数据库',
            detail: `Claude · 本机 · 从 ${totalCount} 条模板中选取（${dbBreakdown}）`,
          },
        ]
      : []),
    ...(options.data?.custom_specs ?? [])
      .filter((s) => s.os === 'linux' || s.os === 'macos' || s.os === 'windows')
      .map((s) => ({
        id: s.id,
        name: s.name,
        detail: `Claude · 本机 · ${computerOsLabel(s.os)} 自定义规格`,
      })),
  ]
  return (
    <section
      className='max-w-6xl space-y-3'
      aria-labelledby='spec-import-title'
    >
      <div className='space-y-1'>
        <h2 id='spec-import-title' className='text-sm font-semibold'>
          选择规格，带去导入
        </h2>
        <p className='text-sm text-muted-foreground'>
          按步骤建槽和快捷建槽都可选用。带去导入只预填本次新建，不修改全局设置。
        </p>
        <p className='text-xs text-muted-foreground'>
          Codex 和 ChatGPT 批量只沿用默认区域与语言。Gemini 使用独立宿主环境。
        </p>
      </div>
      <QueryGate
        loading={options.isPending}
        error={options.error}
        onRetry={() => void options.refetch()}
      >
        <ul className='max-h-72 divide-y overflow-auto rounded-lg border bg-card'>
          {choices.map(({ id, name, detail }) => (
            <li
              key={id}
              className='flex flex-wrap items-center justify-between gap-3 p-3'
            >
              <div className='min-w-0 flex-1 basis-44 space-y-1 text-start'>
                <h3 className='text-sm font-medium wrap-anywhere'>{name}</h3>
                <p className='text-xs text-muted-foreground'>{detail}</p>
              </div>
              <Button
                asChild
                variant={id === 'default' ? 'default' : 'outline'}
                className='max-sm:min-h-11'
              >
                <Link
                  to='/import'
                  search={{ tab: 'onboard', spec: id }}
                  aria-label={`带去导入，${name}`}
                >
                  带去导入
                  <ArrowRight aria-hidden='true' />
                </Link>
              </Button>
            </li>
          ))}
        </ul>
      </QueryGate>
    </section>
  )
}
