function Svg({
  name,
  d,
  className = 'size-3.5',
}: {
  name: string
  d: readonly string[]
  className?: string
}) {
  return (
    <svg
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth={2}
      strokeLinecap='round'
      strokeLinejoin='round'
      className={`lucide lucide-${name} ${className}`}
      aria-hidden='true'
    >
      {d.map((p) => (
        <path key={p} d={p} />
      ))}
    </svg>
  )
}

export const PlusIcon = ({ className }: { className?: string }) => (
  <Svg name='plus' className={className} d={['M5 12h14', 'M12 5v14']} />
)

export const PencilIcon = ({ className }: { className?: string }) => (
  <Svg
    name='pencil'
    className={className}
    d={[
      'M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z',
      'm15 5 4 4',
    ]}
  />
)

export const Trash2Icon = ({ className }: { className?: string }) => (
  <Svg
    name='trash-2'
    className={className}
    d={[
      'M10 11v6',
      'M14 11v6',
      'M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6',
      'M3 6h18',
      'M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2',
    ]}
  />
)

export const MoreHorizontalIcon = ({ className }: { className?: string }) => (
  <svg
    viewBox='0 0 24 24'
    fill='none'
    stroke='currentColor'
    strokeWidth={2}
    className={`lucide lucide-more-horizontal ${className ?? 'size-3.5'}`}
    aria-hidden='true'
  >
    <circle cx={12} cy={12} r={1} />
    <circle cx={19} cy={12} r={1} />
    <circle cx={5} cy={12} r={1} />
  </svg>
)
