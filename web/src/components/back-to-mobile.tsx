import { useLayoutEffect, useRef } from 'react'
import { Smartphone } from 'lucide-react'
import { switchPhoneView, usePhoneView } from '@/lib/phone-view'

/** 按钮连同四周留白在屏幕上的高度。 */
const HEIGHT = 56

/**
 * 手机上看电脑版时，左下角的「切回手机版」。整页是缩小显示的，还能双指放大，所以大小
 * 和位置都按眼前看到的那一块算：在手机屏幕上始终一样大、始终在左下角。
 */
export function BackToMobile() {
  const desktop = usePhoneView((s) => s.view === 'desktop')
  const ref = useRef<HTMLDivElement>(null)
  useLayoutEffect(() => {
    const viewport = window.visualViewport
    if (!desktop || !viewport) return
    const root = document.documentElement
    const place = () => {
      const { offsetLeft, offsetTop, width, height, scale } = viewport
      if (ref.current)
        ref.current.style.transform = `translate(${offsetLeft}px, ${offsetTop + height}px) scale(${1 / scale}) translateY(-100%)`
      // 没放大时一个屏幕像素合多少页面像素，侧栏按这个让位。
      const ratio = root.clientWidth / (width * scale)
      root.style.setProperty('--phone-switch-h', `${HEIGHT * ratio}px`)
    }
    place()
    viewport.addEventListener('resize', place)
    viewport.addEventListener('scroll', place)
    return () => {
      viewport.removeEventListener('resize', place)
      viewport.removeEventListener('scroll', place)
      root.style.removeProperty('--phone-switch-h')
    }
  }, [desktop])
  if (!desktop) return null
  return (
    // 弹窗打开时 body 不接收点击，这里单独放开。
    <div
      ref={ref}
      className='pointer-events-auto fixed top-0 left-0 z-100 origin-top-left p-1'
    >
      <button
        type='button'
        className='grid h-12 w-[4.25rem] place-content-center justify-items-center gap-0.5 rounded-lg bg-foreground text-[11px] leading-4 font-semibold text-background shadow-lg'
        onClick={() => switchPhoneView('mobile')}
      >
        <Smartphone aria-hidden className='size-4' />
        切回手机版
      </button>
    </div>
  )
}
