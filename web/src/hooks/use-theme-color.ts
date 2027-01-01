import { useEffect } from 'react'
import { useTheme } from '@/context/theme-provider'

const THEME_COLOR_DARK = '#0b0c0f'
const THEME_COLOR_LIGHT = '#fdfdfe'

export function useThemeColor() {
  const { theme, resolvedTheme } = useTheme()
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
}
