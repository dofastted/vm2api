import { useIsMobile } from '@/hooks/use-mobile'

export function JumpBar({ items }: { items: { id: string; label: string }[] }) {
  const isMobile = useIsMobile()
  if (!isMobile || items.length < 2) return null
  return (
    <nav aria-label='跳到这一页的某一段' className='m-jump'>
      {items.map((item) => (
        <button
          key={item.id}
          type='button'
          onClick={() =>
            document
              .getElementById(item.id)
              ?.scrollIntoView({ block: 'start', behavior: 'auto' })
          }
        >
          {item.label}
        </button>
      ))}
    </nav>
  )
}
