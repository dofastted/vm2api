type IconProps = { className?: string }

function Svg({
  name,
  className = 'size-3.5',
  children,
}: {
  name: string
  className?: string
  children: React.ReactNode
}) {
  return (
    <svg
      xmlns='http://www.w3.org/2000/svg'
      width='24'
      height='24'
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth='2'
      strokeLinecap='round'
      strokeLinejoin='round'
      className={`lucide lucide-${name} ${className}`}
      aria-hidden='true'
    >
      {children}
    </svg>
  )
}

export function PlusIcon({ className }: IconProps) {
  return (
    <Svg name='plus' className={className}>
      <path d='M5 12h14' />
      <path d='M12 5v14' />
    </Svg>
  )
}

export function PencilIcon({ className }: IconProps) {
  return (
    <Svg name='pencil' className={className}>
      <path d='M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z' />
      <path d='m15 5 4 4' />
    </Svg>
  )
}

export function Trash2Icon({ className }: IconProps) {
  return (
    <Svg name='trash-2' className={className}>
      <path d='M10 11v6' />
      <path d='M14 11v6' />
      <path d='M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6' />
      <path d='M3 6h18' />
      <path d='M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2' />
    </Svg>
  )
}

export function RotateCcwIcon({ className }: IconProps) {
  return (
    <Svg name='rotate-ccw' className={className}>
      <path d='M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8' />
      <path d='M3 3v5h5' />
    </Svg>
  )
}

export function MoreHorizontalIcon({ className }: IconProps) {
  return (
    <Svg name='more-horizontal' className={className}>
      <circle cx='12' cy='12' r='1' />
      <circle cx='19' cy='12' r='1' />
      <circle cx='5' cy='12' r='1' />
    </Svg>
  )
}
