import type { ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { Dialog, DialogContent, DialogHeader, DialogTitle } from './dialog'

vi.mock('@radix-ui/react-dialog', () => ({
  Root: ({ children }: { children: ReactNode }) => <>{children}</>,
  Portal: ({ children }: { children: ReactNode }) => <>{children}</>,
  Overlay: ({ className }: { className?: string }) => (
    <div data-slot='dialog-overlay' className={className} />
  ),
  Content: ({
    children,
    className,
    ...props
  }: {
    children?: ReactNode
    className?: string
  } & Record<string, unknown>) => (
    <div data-slot='dialog-content' className={className} {...props}>
      {children}
    </div>
  ),
  Close: ({
    children,
    className,
  }: {
    children?: ReactNode
    className?: string
  }) => (
    <button type='button' data-slot='dialog-close' className={className}>
      {children}
    </button>
  ),
  Title: ({ children }: { children?: ReactNode }) => <h2>{children}</h2>,
  Description: ({ children }: { children?: ReactNode }) => <p>{children}</p>,
}))

function classListOf(html: string, marker: string): string[] {
  const cls =
    html.match(new RegExp(`data-slot="${marker}" class="([^"]+)"`))?.[1] ?? ''
  return cls.split(/\s+/).filter(Boolean)
}

describe('DialogContent scrolling layout', () => {
  it('keeps the close button outside the scrollable body so it stays visible when content scrolls', () => {
    const html = renderToStaticMarkup(
      <Dialog open>
        <DialogContent className='sm:max-w-2xl'>
          <DialogHeader>
            <DialogTitle>长表单标题</DialogTitle>
          </DialogHeader>
          <div data-testid='long-form'>{'x'.repeat(5000)}</div>
        </DialogContent>
      </Dialog>
    )

    const bodyStart = html.indexOf('data-slot="dialog-body"')
    const bodyEnd = html.indexOf('</div></div>', bodyStart)
    const closeIndex = html.indexOf('data-slot="dialog-close"')
    const formIndex = html.indexOf('data-testid="long-form"')

    expect(bodyStart).toBeGreaterThan(-1)
    expect(formIndex).toBeGreaterThan(bodyStart)
    expect(closeIndex).toBeGreaterThan(bodyEnd)
    expect(closeIndex).toBeGreaterThan(formIndex)

    // Close button remains an absolutely positioned direct child of Content,
    // matching mobile.css `> :is(button.absolute, [data-slot='dialog-close'])`.
    const closeClasses = classListOf(html, 'dialog-close')
    expect(closeClasses).toContain('absolute')
    expect(closeClasses).not.toContain('sticky')

    const bodyClasses = classListOf(html, 'dialog-body')
    expect(bodyClasses).toEqual(
      expect.arrayContaining(['flex-1', 'min-h-0', 'overflow-y-auto'])
    )
    const contentClasses = classListOf(html, 'dialog-content')
    expect(contentClasses).toContain('max-h-[90dvh]')
    expect(contentClasses).not.toContain('overflow-y-auto')
  })

  it('keeps explicit p-0 / overflow-hidden overrides on Content and hides close button when requested', () => {
    const html = renderToStaticMarkup(
      <Dialog open>
        <DialogContent className='overflow-hidden p-0' showCloseButton={false}>
          <div>cmd</div>
        </DialogContent>
      </Dialog>
    )
    const contentClasses = classListOf(html, 'dialog-content')
    expect(contentClasses).toContain('overflow-hidden')
    expect(contentClasses).toContain('p-0')
    expect(contentClasses).not.toContain('p-4')
    expect(html).not.toContain('data-slot="dialog-close"')
  })
})
