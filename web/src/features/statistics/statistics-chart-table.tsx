export default function StatisticsChartTable({
  caption,
  maxHeight,
  columns,
  dataKeys,
  rows,
  formatTime,
  formatValue,
}: {
  caption: string
  maxHeight: number
  columns: string[]
  dataKeys: string[]
  rows: Array<Record<string, unknown>>
  formatTime: (date: string) => string
  formatValue: (value: number) => string
}) {
  return (
    <div
      tabIndex={0}
      role='region'
      aria-label='使用统计数据表'
      className='overflow-auto rounded-md border max-md:max-h-[60dvh]!'
      style={{ maxHeight }}
    >
      <table className='m-cards w-full text-xs tabular-nums [&_td]:px-3 [&_td]:py-1.5 [&_th]:px-3 [&_th]:py-2 [&_th]:font-medium'>
        <caption className='sr-only'>{caption}</caption>
        <thead className='sticky top-0 bg-muted/90 text-left backdrop-blur-sm'>
          <tr>
            <th scope='col'>时间</th>
            {columns.map((col, idx) => (
              <th key={idx} scope='col' className='text-right'>
                {col}
              </th>
            ))}
          </tr>
        </thead>
        <tbody className='divide-y'>
          {rows.map((row) => (
            <tr key={String(row.date)}>
              <td
                data-m='full'
                className='whitespace-nowrap max-md:font-medium'
              >
                {formatTime(String(row.date))}
              </td>
              {dataKeys.map((key, i) => (
                <td
                  key={key}
                  data-label={columns[i]}
                  className='text-right font-mono'
                >
                  {formatValue(Number(row[key] ?? 0))}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  )
}
