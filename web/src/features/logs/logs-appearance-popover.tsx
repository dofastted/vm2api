import { Check, Palette, RotateCcw, Type } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from '@/components/ui/popover'
import { Separator } from '@/components/ui/separator'
import {
  LOGS_COLOR_THEME_OPTIONS,
  LOGS_FONT_SIZE_OPTIONS,
  type LogsAppearancePrefs,
  type LogsColorThemeOption,
} from './logs-display-prefs'

export interface LogsAppearancePopoverProps {
  appearance: LogsAppearancePrefs
  onAppearanceChange: (next: LogsAppearancePrefs) => void
  hasCustomWidths: boolean
  /** 不传就不显示「列宽」：手机上没有列，不能让人误清电脑版的设置。 */
  onResetWidths?: () => void
  className?: string
  inline?: boolean
}

const PROJECT_THEMES = LOGS_COLOR_THEME_OPTIONS.filter(
  (theme) => theme.group === 'project'
)
const BRAND_THEMES = LOGS_COLOR_THEME_OPTIONS.filter(
  (theme) => theme.group === 'brand'
)

function ThemeSwatchItem({
  theme,
  selected,
  onSelect,
}: {
  theme: LogsColorThemeOption
  selected: boolean
  onSelect: () => void
}) {
  return (
    <button
      type='button'
      aria-pressed={selected}
      title={theme.description}
      onClick={onSelect}
      className={cn(
        'flex w-full items-center gap-2 rounded-md border px-2 py-1.5 text-left text-xs transition-colors',
        selected
          ? 'border-primary/65 bg-accent/60 font-medium text-foreground ring-1 ring-primary/25'
          : 'border-border/60 bg-background/60 text-foreground/85 hover:border-border hover:bg-muted/50'
      )}
    >
      <span
        className='relative flex h-4 w-4 shrink-0 items-center justify-center rounded-full border border-black/10 dark:border-white/20'
        style={{ backgroundColor: theme.accentSwatch }}
        aria-hidden='true'
      >
        <span
          className='h-2 w-2 rounded-full'
          style={{ backgroundColor: theme.swatch }}
        />
      </span>
      <span className='min-w-0 flex-1 truncate'>{theme.label}</span>
      {selected ? (
        <Check className='h-3.5 w-3.5 shrink-0 text-primary' />
      ) : null}
    </button>
  )
}

export function LogsAppearanceControls({
  appearance,
  onAppearanceChange,
  hasCustomWidths,
  onResetWidths,
  className,
}: Omit<LogsAppearancePopoverProps, 'inline'>) {
  const activeFont =
    LOGS_FONT_SIZE_OPTIONS.find((opt) => opt.id === appearance.fontSize) ??
    LOGS_FONT_SIZE_OPTIONS[1]

  return (
    <div className={cn('space-y-3', className)}>
      <div className='space-y-2'>
        <div className='flex items-center justify-between text-xs'>
          <span className='flex items-center gap-1.5 font-medium text-foreground'>
            <Type className='h-3.5 w-3.5 text-muted-foreground' />
            字体大小
          </span>
          <span className='font-mono text-[11px] text-muted-foreground tabular-nums'>
            {activeFont.px}px
          </span>
        </div>
        <div
          role='group'
          aria-label='日志字体大小'
          className='grid grid-cols-4 gap-1 rounded-md bg-muted/60 p-1'
        >
          {LOGS_FONT_SIZE_OPTIONS.map((option) => {
            const selected = appearance.fontSize === option.id
            return (
              <button
                key={option.id}
                type='button'
                aria-pressed={selected}
                onClick={() =>
                  onAppearanceChange({ ...appearance, fontSize: option.id })
                }
                className={cn(
                  'flex flex-col items-center justify-center rounded-sm px-1.5 py-1 text-center transition-colors',
                  selected
                    ? 'bg-background text-foreground shadow-xs ring-1 ring-border/70'
                    : 'text-muted-foreground hover:text-foreground'
                )}
              >
                <span className='text-xs leading-tight font-medium'>
                  {option.label}
                </span>
                <span className='font-mono text-[10px] leading-tight tabular-nums opacity-75'>
                  {option.px}px
                </span>
              </button>
            )
          })}
        </div>
      </div>

      <Separator />

      <div className='space-y-2.5'>
        <div className='flex items-center gap-1.5 text-xs font-medium text-foreground'>
          <Palette className='h-3.5 w-3.5 text-muted-foreground' />
          主题配色
        </div>

        <div className='space-y-1.5'>
          <div className='text-[11px] font-medium text-muted-foreground'>
            项目主题
          </div>
          <div className='grid grid-cols-2 gap-1.5'>
            {PROJECT_THEMES.map((theme) => (
              <ThemeSwatchItem
                key={theme.id}
                theme={theme}
                selected={appearance.colorTheme === theme.id}
                onSelect={() =>
                  onAppearanceChange({ ...appearance, colorTheme: theme.id })
                }
              />
            ))}
          </div>
        </div>

        <div className='space-y-1.5'>
          <div className='text-[11px] font-medium text-muted-foreground'>
            厂牌主题
          </div>
          <div className='grid grid-cols-2 gap-1.5'>
            {BRAND_THEMES.map((theme) => (
              <ThemeSwatchItem
                key={theme.id}
                theme={theme}
                selected={appearance.colorTheme === theme.id}
                onSelect={() =>
                  onAppearanceChange({ ...appearance, colorTheme: theme.id })
                }
              />
            ))}
          </div>
        </div>
      </div>

      {onResetWidths ? (
        <>
          <Separator />

          <div className='flex items-center justify-between gap-2'>
            <div className='min-w-0 space-y-0.5'>
              <div className='text-xs font-medium text-foreground'>列宽</div>
              <p className='text-[11px] leading-snug text-muted-foreground'>
                拖动表头分隔线调宽，双击复原
              </p>
            </div>
            <Button
              type='button'
              variant='outline'
              size='sm'
              disabled={!hasCustomWidths}
              onClick={onResetWidths}
              className='h-7 shrink-0 gap-1 px-2 text-xs'
            >
              <RotateCcw className='h-3 w-3' />
              重置列宽
            </Button>
          </div>
        </>
      ) : null}
    </div>
  )
}

export function LogsAppearancePopover({
  appearance,
  onAppearanceChange,
  hasCustomWidths,
  onResetWidths,
  className,
  inline = false,
}: LogsAppearancePopoverProps) {
  if (inline) {
    return (
      <LogsAppearanceControls
        appearance={appearance}
        onAppearanceChange={onAppearanceChange}
        hasCustomWidths={hasCustomWidths}
        onResetWidths={onResetWidths}
        className={className}
      />
    )
  }

  const activeTheme =
    LOGS_COLOR_THEME_OPTIONS.find(
      (theme) => theme.id === appearance.colorTheme
    ) ?? LOGS_COLOR_THEME_OPTIONS[0]

  return (
    <Popover>
      <PopoverTrigger asChild>
        <Button
          type='button'
          variant='outline'
          size='sm'
          aria-label='日志外观设置'
          className={cn('h-8 gap-1.5', className)}
        >
          <Palette className='h-3.5 w-3.5' />
          <span className='hidden sm:inline'>外观</span>
          <span
            className='h-2 w-2 shrink-0 rounded-full ring-1 ring-black/15 dark:ring-white/25'
            style={{ backgroundColor: activeTheme.swatch }}
            aria-hidden='true'
          />
        </Button>
      </PopoverTrigger>
      <PopoverContent align='end' className='w-72 p-3.5'>
        <LogsAppearanceControls
          appearance={appearance}
          onAppearanceChange={onAppearanceChange}
          hasCustomWidths={hasCustomWidths}
          onResetWidths={onResetWidths}
        />
      </PopoverContent>
    </Popover>
  )
}
