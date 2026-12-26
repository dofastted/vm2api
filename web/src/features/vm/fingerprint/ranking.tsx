import type { Analysis } from '../../../../vendor/dubias/types'
import { confidence } from './samples'

export function Ranking({
  result,
  model,
  online,
}: {
  result: Analysis
  model: string
  online: boolean
}) {
  const rank = result.results.findIndex((r) => r.model === model)
  const calibrated = result.probability != null
  const display = result.results.slice(0, 5)
  if (rank >= display.length) display.push(result.results[rank])
  return (
    <section
      aria-live='polite'
      className='space-y-2 rounded-lg border bg-muted/20 p-3'
      data-dubias-result={result.decision ?? 'scored'}
    >
      <div className='flex flex-wrap items-center justify-between gap-1 text-muted-foreground'>
        <span>
          {online ? '当前槽位' : '粘贴样本'} · {result.used_outputs}/3 组有效
        </span>
        <span>{result.evidence.label}</span>
      </div>
      {result.results.length > 0 ? (
        <>
          <div className='flex flex-wrap items-baseline justify-between gap-1'>
            <h4 className='min-w-0 text-sm font-semibold [overflow-wrap:anywhere]'>
              最高概率模型：{result.prediction_name}
            </h4>
            {calibrated && (
              <strong className='text-lg tabular-nums'>
                {confidence(result.probability)}
              </strong>
            )}
          </div>
          {model && (
            <p className='[overflow-wrap:anywhere]'>
              {online ? '请求模型' : '对照模型'} {model}{' '}
              {rank < 0 ? '未单独收录' : '排第 ' + (rank + 1) + ' 名'}
            </p>
          )}
          <table className='w-full table-fixed text-left text-xs tabular-nums'>
            <thead className='text-muted-foreground'>
              <tr className='border-b'>
                <th scope='col' className='py-1 font-normal'>
                  候选模型
                </th>
                <th className='w-[4.1rem] text-right font-normal' scope='col'>
                  得分
                </th>
                {calibrated && (
                  <th className='w-[4.6rem] text-right font-normal' scope='col'>
                    置信度
                  </th>
                )}
              </tr>
            </thead>
            <tbody>
              {display.map((r, i) => (
                <tr
                  className={
                    r.model === model ? 'bg-primary/10 font-medium' : ''
                  }
                  key={r.model}
                >
                  <td className='py-1 pr-1 [overflow-wrap:anywhere]'>
                    {i === 5 ? rank + 1 : i + 1}. {r.display_name}
                  </td>
                  <td className='text-right'>{r.score.toFixed(3)}</td>
                  {calibrated && (
                    <td className='text-right'>{confidence(r.probability)}</td>
                  )}
                </tr>
              ))}
            </tbody>
          </table>
        </>
      ) : (
        <h4 className='font-semibold'>{result.prediction_name}</h4>
      )}
      <p className='text-muted-foreground'>{result.evidence.reason}</p>
    </section>
  )
}
