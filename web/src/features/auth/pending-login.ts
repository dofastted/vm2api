import { useEffect } from 'react'

const logins = new Set<symbol>()

export function usePendingLogin(pending: boolean) {
  useEffect(() => {
    if (!pending) return
    const id = Symbol()
    logins.add(id)
    return () => {
      logins.delete(id)
    }
  }, [pending])
}

export function hasPendingLogin() {
  return logins.size > 0
}
