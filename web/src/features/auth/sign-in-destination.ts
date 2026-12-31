export function usableRedirect(next: string | undefined | null): string | null {
  if (
    next &&
    next.startsWith('/') &&
    !next.startsWith('//') &&
    !/^\/(welcome|login)\b/.test(next)
  ) {
    return next
  }
  return null
}

export type SignInDestination =
  | { kind: 'redirect'; href: string }
  | { kind: 'welcome' }
  | { kind: 'overview' }

export async function resolveSignInDestination(
  redirect: string | undefined | null,
  needsWelcome: () => Promise<boolean>
): Promise<SignInDestination> {
  const href = usableRedirect(redirect)
  if (href) return { kind: 'redirect', href }
  return (await needsWelcome()) ? { kind: 'welcome' } : { kind: 'overview' }
}
