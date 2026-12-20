import { useEffect, useState } from 'react'
import type { JsonDrafts } from './slot-drafts'

export type { JsonDrafts }

export function useJsonDraft(
  drafts: JsonDrafts,
  id: string,
  account: string,
  baseline: string | undefined,
  source: string
) {
  const [draft, setCurrent] = useState(() => drafts.get(id))
  const expired =
    draft === 'expired' ||
    Boolean(
      draft &&
      (draft.account !== account ||
        (baseline !== undefined && draft.baseline !== baseline))
    )
  useEffect(() => {
    if (expired) {
      drafts.set(id, 'expired')
      setCurrent('expired')
    }
  }, [expired, drafts, id])

  function setDraft(text: string | null) {
    if (text === null) {
      drafts.delete(id)
      setCurrent(undefined)
    } else if (baseline !== undefined) {
      const next = { account, baseline, text }
      drafts.set(id, next)
      setCurrent(next)
    }
  }
  return {
    text:
      draft && draft !== 'expired' && !expired && baseline !== undefined
        ? draft.text
        : source,
    expired,
    setDraft,
  }
}
