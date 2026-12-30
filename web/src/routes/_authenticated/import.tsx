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
  validateSearch: (search: Record<string, unknown>) => ({
    tab:
      typeof search.tab === 'string' &&
      (IMPORT_TABS as readonly string[]).includes(search.tab)
        ? (search.tab as ImportTab)
        : undefined,
  }),
  component: ImportPage,
})
