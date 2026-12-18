import { useEffect, useRef, useState } from 'react'
import { Check, Moon, Sun } from 'lucide-react'
import { cn } from '@/lib/utils'
import { useTheme } from '@/context/theme-provider'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'

const THEME_COLOR_DARK = '#0b0c0f'
const THEME_COLOR_LIGHT = '#fdfdfe'

export function ThemeSwitch() {
  const { theme, resolvedTheme, setTheme } = useTheme()
  const [tipOpen, setTipOpen] = useState(false)
  const pointerDownRef = useRef(false)

  /* Update theme-color meta tag
   * when resolved theme is updated */
  useEffect(() => {
    const syncThemeColor = (isDark: boolean) => {
      const metaThemeColor = document.querySelector("meta[name='theme-color']")
      if (metaThemeColor) {
        metaThemeColor.setAttribute(
          'content',
          isDark ? THEME_COLOR_DARK : THEME_COLOR_LIGHT
        )
      }
    }

    syncThemeColor(resolvedTheme === 'dark')

    if (
      theme !== 'system' ||
      typeof window === 'undefined' ||
      typeof window.matchMedia !== 'function'
    ) {
      return
    }
    const mediaQuery = window.matchMedia('(prefers-color-scheme: dark)')
    const handleChange = () => syncThemeColor(mediaQuery.matches)
    mediaQuery.addEventListener('change', handleChange)
    return () => mediaQuery.removeEventListener('change', handleChange)
  }, [theme, resolvedTheme])

  return (
    <DropdownMenu
      modal={false}
      onOpenChange={(open) => open && setTipOpen(false)}
    >
      <span className='relative inline-flex'>
        <DropdownMenuTrigger asChild>
          <Button
            variant='ghost'
            size='icon'
            aria-label='切换主题'
            className='rounded-full'
            onPointerDown={() => {
              pointerDownRef.current = true
              setTipOpen(false)
            }}
            onPointerEnter={() => setTipOpen(true)}
            onPointerLeave={() => {
              pointerDownRef.current = false
              setTipOpen(false)
            }}
            onFocus={() => {
              if (!pointerDownRef.current) setTipOpen(true)
              pointerDownRef.current = false
            }}
            onBlur={() => setTipOpen(false)}
            onKeyDown={(event) => {
              if (event.key === 'Escape') setTipOpen(false)
            }}
          >
            <Sun
              className='size-[1.2rem] scale-100 rotate-0 transition-all motion-reduce:transition-none dark:scale-0 dark:-rotate-90'
              aria-hidden='true'
            />
            <Moon
              className='absolute size-[1.2rem] scale-0 rotate-90 transition-all motion-reduce:transition-none dark:scale-100 dark:rotate-0'
              aria-hidden='true'
            />
          </Button>
        </DropdownMenuTrigger>
        {tipOpen ? (
          <span
            role='tooltip'
            className='pointer-events-none absolute end-0 top-full z-50 mt-1.5 rounded-md bg-primary px-2.5 py-1 text-xs whitespace-nowrap text-primary-foreground shadow-sm'
          >
            切换主题
          </span>
        ) : null}
      </span>
      <DropdownMenuContent align='end'>
        <DropdownMenuItem onClick={() => setTheme('light')}>
          浅色
          <Check
            size={14}
            aria-hidden='true'
            className={cn('ms-auto', theme !== 'light' && 'hidden')}
          />
        </DropdownMenuItem>
        <DropdownMenuItem onClick={() => setTheme('dark')}>
          深色
          <Check
            size={14}
            aria-hidden='true'
            className={cn('ms-auto', theme !== 'dark' && 'hidden')}
          />
        </DropdownMenuItem>
        <DropdownMenuItem onClick={() => setTheme('system')}>
          跟随系统
          <Check
            size={14}
            aria-hidden='true'
            className={cn('ms-auto', theme !== 'system' && 'hidden')}
          />
        </DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  )
}
