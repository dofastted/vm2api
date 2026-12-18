import { useEffect } from 'react'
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
    <DropdownMenu modal={false}>
      <DropdownMenuTrigger asChild>
        <Button variant='ghost' size='icon' className='scale-95 rounded-full'>
          <Sun
            className='size-[1.2rem] scale-100 rotate-0 transition-all motion-reduce:transition-none dark:scale-0 dark:-rotate-90'
            aria-hidden='true'
          />
          <Moon
            className='absolute size-[1.2rem] scale-0 rotate-90 transition-all motion-reduce:transition-none dark:scale-100 dark:rotate-0'
            aria-hidden='true'
          />
          <span className='sr-only'>切换主题</span>
        </Button>
      </DropdownMenuTrigger>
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
