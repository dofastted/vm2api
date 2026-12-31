import type { ProxyBatchImpact } from './proxy-batch-model'
import { deleteConfirmText, disableConfirmText } from './proxy-results'

export function ProxyImpact({
  impact,
  action,
  unknown,
}: {
  impact: ProxyBatchImpact
  action: 'disable' | 'delete' | 'edit'
  unknown?: boolean
}) {
  const count = impact.accounts.length
  return (
    <div className='space-y-2 text-sm'>
      <p>
        {action === 'delete'
          ? deleteConfirmText(count)
          : action === 'disable'
            ? disableConfirmText(count)
            : `更改出口将影响 ${count} 个账号，连接可能中断。`}
      </p>
      {unknown && (
        <p role='alert' className='text-[color:var(--status-warn)]'>
          Gemini 清单不可用，以上未计入 Gemini 账号。
        </p>
      )}
      {count > 0 && (
        <ul className='max-h-36 space-y-1 overflow-y-auto rounded-md border bg-muted/40 p-2 text-xs break-all'>
          {impact.accounts.map((account) => (
            <li key={account}>{account}</li>
          ))}
        </ul>
      )}
    </div>
  )
}
