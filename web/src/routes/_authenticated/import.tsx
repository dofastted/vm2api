import { createFileRoute } from '@tanstack/react-router'
import { ImportPage } from '@/features/import'

type ImportTab = 'account' | 'onboard' | 'package' | 'codex' | 'siwc' | 'gemini'

const IMPORT_TABS: readonly ImportTab[] = [
  'account',
  'onboard',
  'package',
  'codex',
  'siwc',
  'gemini',
]

export const Route = createFileRoute('/_authenticated/import')({
  validateSearch: (
    search: Record<string, unknown>
  ): { tab: ImportTab | undefined; spec?: string } => {
    const tab =
      typeof search.tab === 'string' &&
      (IMPORT_TABS as readonly string[]).includes(search.tab)
        ? (search.tab as ImportTab)
        : undefined
    if (tab !== 'onboard' || search.spec === undefined) return { tab }
    const spec = search.spec
    return {
      tab,
      spec:
        typeof spec === 'string' &&
        /^(default|user_db|cs_[0-9a-f]{16})$/.test(spec)
          ? spec
          : 'invalid',
    }
  },
  component: ImportPage,
})
