import { useEffect, useState } from 'react'

export function useBoolFlag(key: string, fallback: boolean) {
  const [on, setOn] = useState(() => {
    try {
      const raw = localStorage.getItem(key)
      return raw == null ? fallback : raw === '1'
    } catch {
      return fallback
    }
  })
  useEffect(() => {
    try {
      localStorage.setItem(key, on ? '1' : '0')
    } catch {
      /* 隐私模式写不进去仅当前会话生效 */
    }
  }, [key, on])
  return [on, setOn] as const
}
