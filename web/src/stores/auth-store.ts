import type { MeResponse } from '@/types/panel-auth'
import { create } from 'zustand'
import { logoutRequest } from '@/lib/api'
import {
  clearSession,
  hasSession,
  sessionToken,
  setSession,
  storedUser,
} from '@/lib/session'

type AuthState = {
  token: string
  user: string
  me: MeResponse | null
  sessionVersion: number
  setMe: (me: MeResponse | null) => void
  signIn: (token: string, user: string) => void
  signOut: () => void
}

export const useAuthStore = create<AuthState>()((set) => ({
  token: sessionToken(),
  user: storedUser(),
  me: null,
  sessionVersion: 0,
  setMe: (me) =>
    set({
      me,
      user: me?.user || storedUser(),
    }),
  signIn: (token, user) => {
    setSession(token, user)
    set((state) => ({
      token,
      user,
      me: null,
      sessionVersion: state.sessionVersion + 1,
    }))
  },
  signOut: () => {
    logoutRequest()
    clearSession()
    set((state) => ({
      token: '',
      user: '',
      me: null,
      sessionVersion: state.sessionVersion + 1,
    }))
  },
}))

export function isSignedIn(): boolean {
  return hasSession()
}
