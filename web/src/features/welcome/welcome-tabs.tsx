import { useId, type ReactNode } from 'react'

export type WelcomeTabOption<T extends string> = {
  id: T
  label: string
  tabClassName: string
  content: ReactNode
}

/** Lightweight WAI-ARIA tabs without pulling Radix Tabs into the public landing bundle. */
export function WelcomeTabs<T extends string>({
  tabs,
  activeId,
  onChange,
  ariaLabel,
  rightSlot,
  containerClassName,
  panelClassName,
}: {
  tabs: readonly WelcomeTabOption<T>[]
  activeId: T
  onChange: (id: T) => void
  ariaLabel: string
  rightSlot?: ReactNode
  containerClassName?: string
  panelClassName?: string
}) {
  const uid = useId()

  const handleKeyDown = (
    event: React.KeyboardEvent<HTMLButtonElement>,
    index: number
  ) => {
    const k = event.key
    const len = tabs.length
    const nextIdx =
      k === 'ArrowRight' || k === 'ArrowDown'
        ? (index + 1) % len
        : k === 'ArrowLeft' || k === 'ArrowUp'
          ? (index - 1 + len) % len
          : k === 'Home'
            ? 0
            : k === 'End'
              ? len - 1
              : -1
    if (nextIdx < 0) return
    event.preventDefault()
    onChange(tabs[nextIdx].id)
    event.currentTarget.parentElement
      ?.querySelectorAll<HTMLButtonElement>('[role="tab"]')
      ?.[nextIdx]?.focus()
  }

  return (
    <div className={containerClassName}>
      <div className='flex items-center gap-1 border-b border-border/50 px-2 sm:px-3 dark:border-white/[0.05]'>
        <div
          role='tablist'
          aria-label={ariaLabel}
          className='flex items-center gap-1'
        >
          {tabs.map((tab, index) => {
            const active = tab.id === activeId
            return (
              <button
                key={tab.id}
                id={`${uid}-tab-${tab.id}`}
                type='button'
                role='tab'
                aria-selected={active}
                aria-controls={`${uid}-panel-${tab.id}`}
                tabIndex={active ? 0 : -1}
                onClick={() => onChange(tab.id)}
                onKeyDown={(e) => handleKeyDown(e, index)}
                className={tab.tabClassName}
              >
                {tab.label}
              </button>
            )
          })}
        </div>
        {rightSlot}
      </div>
      {tabs.map((tab) => {
        const active = tab.id === activeId
        return (
          <div
            key={tab.id}
            id={`${uid}-panel-${tab.id}`}
            role='tabpanel'
            aria-labelledby={`${uid}-tab-${tab.id}`}
            hidden={!active}
            tabIndex={active ? 0 : undefined}
            className={panelClassName}
          >
            {active ? tab.content : null}
          </div>
        )
      })}
    </div>
  )
}
