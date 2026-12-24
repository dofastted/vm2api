import { useIsMobile } from '@/hooks/use-mobile'

/**
 * 长页面顶上的分段条：点一下跳到那一段，往下滚时留在顶栏下面。
 * 每项的 `id` 对应页面里某一段的 `id`；只在手机上渲染。
 */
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
