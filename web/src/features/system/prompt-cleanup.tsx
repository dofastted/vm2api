import { randomUUID } from '@/lib/random-uuid'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import {
  cragGeminiPromptProblem,
  type PromptRewriteRule,
} from './google-prompt'
import {
  defaultPromptPresets,
  promptRulesFromCompat,
  promptRewriteOrderFromCompat,
} from './prompt-presets'

type Compat = Record<string, unknown>
export function PromptCleanup({
  compat,
  onChange,
}: {
  compat: Compat
  onChange: (next: Compat) => void
}) {
  const rules = promptRulesFromCompat(compat)
  const rewriteOrder = promptRewriteOrderFromCompat(compat)
  const updateRules = (next: PromptRewriteRule[]) =>
    onChange({
      ...compat,
      craggemini_prompt_rewrite_order: rewriteOrder,
      craggemini_prompt_rewrite_rules: next,
    })
  const update = (index: number, patch: Partial<PromptRewriteRule>) =>
    updateRules(
      rules.map((rule, i) => (i === index ? { ...rule, ...patch } : rule))
    )
  const problem = cragGeminiPromptProblem(compat)
  return (
    <div className='space-y-3 border-t pt-4'>
      <Label htmlFor='google-prompt-cleanup-mode'>提示词清理</Label>
      <select
        id='google-prompt-cleanup-mode'
        aria-describedby='google-prompt-cleanup-mode-help'
        className='w-full rounded border bg-background p-2 text-sm'
        value={String(compat.craggemini_prompt_normalization || 'auto')}
        onChange={(e) =>
          onChange({
            ...compat,
            craggemini_prompt_normalization: e.target.value,
          })
        }
      >
        <option value='auto'>自动（默认）</option>
        <option value='strict'>严格</option>
        <option value='off'>关闭</option>
      </select>
      <div
        id='google-prompt-cleanup-mode-help'
        className='space-y-1 text-xs leading-5 text-muted-foreground'
      >
        <p>
          自动（默认）：按内置规则清理常见客户端身份及冲突表述，同时执行已启用的自定义规则。
        </p>
        <p>
          严格：在自动模式基础上，额外将部分“官方 CLI”“基于 Claude Agent
          SDK”等厂商归属表述改为通用表述；需开启内置身份归一化才有这部分差异。
        </p>
        <p>
          关闭：停用内置身份归一化、自定义规则和侧载；系统文本中必要的控制字符与计费元数据清理仍保留。
        </p>
        <p>
          自动和严格均按下方注入区范围处理用户消息，不会仅凭身份句改写普通用户正文；助手历史、工具调用和工具结果不参与清理。
        </p>
      </div>
      <div className='flex items-center justify-between gap-2'>
        <Label htmlFor='google-normalize-identity'>内置身份归一化</Label>
        <Switch
          id='google-normalize-identity'
          aria-describedby='google-normalize-identity-help'
          checked={compat.craggemini_normalize_identity !== false}
          onCheckedChange={(checked) =>
            onChange({ ...compat, craggemini_normalize_identity: checked })
          }
        />
      </div>
      <p
        id='google-normalize-identity-help'
        className='text-xs leading-5 text-muted-foreground'
      >
        开启（默认）：将支持的客户端身份改为通用助手表述，整理重复身份、厂商表述及与官方提示词冲突的标签。
        关闭：跳过这组内置改写；已启用的自定义规则仍可修改身份文本，指令结束标记与必要的传输清理仍会执行。清理模式关闭时，本开关不生效。
      </p>
      <Label htmlFor='google-prompt-injection-scope'>注入区识别范围</Label>
      <select
        id='google-prompt-injection-scope'
        aria-describedby='google-prompt-injection-scope-help'
        className='w-full rounded border bg-background p-2 text-sm'
        value={String(compat.craggemini_prompt_injection_scope || 'explicit')}
        onChange={(e) =>
          onChange({
            ...compat,
            craggemini_prompt_injection_scope: e.target.value,
          })
        }
      >
        <option value='explicit'>仅明确指令标签（默认）</option>
        <option value='leading'>兼容开场注入前缀</option>
      </select>
      <div
        id='google-prompt-injection-scope-help'
        className='space-y-1 text-xs leading-5 text-muted-foreground'
      >
        <p>
          仅明确指令标签（默认）：只清理用户消息中已识别且闭合的指令区域，例如
          system-reminder、instructions 等标签；保留区域外的普通正文和代码示例。
        </p>
        <p>
          兼容开场注入前缀：在上述范围之外，将首个助手回复之前、最后一段用户文本之前的文本也视为注入指令，保留最后一段问题。适用于客户端用多段文本分隔预置指令与问题的情况；前缀中的用户文档也可能被改写。
        </p>
        <p>
          此项只决定用户消息中的额外清理范围；系统指令始终按清理设置处理。带签名、绑定缓存或工具结果的前缀不参与推断。
        </p>
      </div>
      <Label htmlFor='google-prompt-rewrite-order'>自定义规则执行顺序</Label>
      <select
        id='google-prompt-rewrite-order'
        aria-describedby='google-prompt-rewrite-order-help'
        className='w-full rounded border bg-background p-2 text-sm'
        value={rewriteOrder}
        onChange={(e) =>
          onChange({
            ...compat,
            craggemini_prompt_rewrite_order: e.target.value,
          })
        }
      >
        <option value='after_identity'>内置身份归一化之后</option>
        <option value='before_identity'>内置身份归一化之前</option>
      </select>
      <div
        id='google-prompt-rewrite-order-help'
        className='space-y-1 text-xs leading-5 text-muted-foreground'
      >
        <p>
          内置身份归一化之前：先执行规则，再整理身份，可匹配客户端原始身份文本。未配置规则时的默认预设，以及恢复默认预设，都使用此顺序。
        </p>
        <p>
          内置身份归一化之后：先整理身份，再执行规则，匹配的是归一化后的文本。已有规则未保存执行顺序时沿用此顺序。
        </p>
        <p>
          规则按列表顺序依次执行，后面的规则可匹配前面规则的结果；内置身份归一化关闭时，两种顺序没有这部分差异。必要的控制字符和计费元数据清理仍先执行。
        </p>
      </div>
      <Label htmlFor='google-prompt-sideload'>系统提示词侧载</Label>
      <select
        id='google-prompt-sideload'
        aria-describedby='google-prompt-sideload-help'
        className='w-full rounded border bg-background p-2 text-sm'
        value={String(compat.craggemini_prompt_sideload || 'off')}
        onChange={(e) =>
          onChange({ ...compat, craggemini_prompt_sideload: e.target.value })
        }
      >
        <option value='off'>关闭（默认）</option>
        <option value='auto'>自动（长提示词或框架指令）</option>
        <option value='always'>始终（符合迁移条件时）</option>
      </select>
      <div
        id='google-prompt-sideload-help'
        className='space-y-1 text-xs leading-5 text-muted-foreground'
      >
        <p>关闭（默认）：保持调用方系统指令原有的角色和位置。</p>
        <p>
          自动：清理后，调用方系统文本超过 300 字符，或含
          rule、instruction、agent、tool、guideline、context
          标记时，尝试放入首条用户消息。
        </p>
        <p>
          始终：只要调用方系统文本非空，就尝试迁移，不要求满足自动模式的长度或标记条件。
        </p>
        <p>
          迁移后的指令作为用户消息上下文处理，不保证保留原 system/developer
          优先级；全局系统提示词仍保留在系统字段。系统块含元数据、首条用户消息绑定缓存或签名、只有工具结果、没有用户消息或存在后置系统指令时，会保留原结构。已有相同上下文不会重复添加；不同历史上下文不会被覆盖。关闭清理时侧载也不生效。
        </p>
      </div>
      <div className='flex items-center justify-between gap-2'>
        <Label htmlFor='google-clean-tool-descriptions'>同时清理工具描述</Label>
        <Switch
          id='google-clean-tool-descriptions'
          aria-describedby='google-clean-tool-descriptions-help'
          checked={compat.craggemini_sanitize_tool_descriptions !== false}
          onCheckedChange={(checked) =>
            onChange({
              ...compat,
              craggemini_sanitize_tool_descriptions: checked,
            })
          }
        />
      </div>
      <p
        id='google-clean-tool-descriptions-help'
        className='text-xs leading-5 text-muted-foreground'
      >
        开启（默认）：对工具描述执行内置清理，以及作用范围为“工具描述”或“两者”的规则。
        关闭：保留原工具描述，即使某条规则选择了工具范围也不执行；提示词清理不受影响。工具名称、参数定义、调用参数和工具结果均不改写。
      </p>
      <p className='text-xs leading-5 text-muted-foreground'>
        规则数量不限。通配符模式忽略大小写，* 匹配同行文本；\* 匹配星号，\n / \r
        / \t
        表示换行、回车和制表符。保留围栏代码块和工具参数；行内代码按规则开关处理。关闭清理时规则也不生效。
      </p>
      <Button
        type='button'
        variant='outline'
        size='sm'
        onClick={() =>
          onChange({
            ...compat,
            craggemini_prompt_rewrite_order: 'before_identity',
            craggemini_prompt_rewrite_rules: defaultPromptPresets(),
          })
        }
      >
        恢复默认预设
      </Button>
      <p className='text-xs leading-5 text-muted-foreground'>
        未配置规则时默认启用 12 条常见客户端规则，在内置身份归一化之前执行。
        恢复默认预设会替换当前全部规则并启用行内代码匹配；其他清理开关保持当前设置。
        含 * 的删除规则可能删除整行，可按需编辑或关闭。
      </p>
      {rules.map((rule, index) => (
        <div key={rule.id || index} className='space-y-2 rounded border p-3'>
          <div className='flex items-center justify-between gap-2'>
            <span className='text-xs'>规则 {index + 1}</span>
            <Switch
              aria-label={`启用规则 ${index + 1}`}
              checked={rule.enabled !== false}
              onCheckedChange={(enabled) => update(index, { enabled })}
            />
            <Button
              type='button'
              variant='ghost'
              size='sm'
              onClick={() => updateRules(rules.filter((_, i) => i !== index))}
            >
              删除
            </Button>
          </div>
          <select
            aria-label={`规则 ${index + 1} 匹配方式`}
            className='w-full rounded border bg-background p-2 text-sm'
            value={rule.matching ?? 'literal'}
            onChange={(e) =>
              update(index, {
                matching: e.target.value as PromptRewriteRule['matching'],
              })
            }
          >
            <option value='literal'>字面匹配（区分大小写）</option>
            <option value='glob'>通配符（忽略大小写）</option>
          </select>
          <div className='flex items-center justify-between gap-2'>
            <Label htmlFor={`prompt-rule-inline-${index}`}>匹配行内代码</Label>
            <Switch
              id={`prompt-rule-inline-${index}`}
              aria-label={`规则 ${index + 1} 匹配行内代码`}
              checked={rule.inlineCode === true}
              onCheckedChange={(inlineCode) => update(index, { inlineCode })}
            />
          </div>
          <Input
            aria-label={`规则 ${index + 1} 匹配文本`}
            placeholder='匹配文本'
            value={rule.pattern}
            maxLength={512}
            onChange={(e) => update(index, { pattern: e.target.value })}
          />
          <Textarea
            aria-label={`规则 ${index + 1} 替换文本`}
            placeholder='替换文本（留空表示删除）'
            value={rule.replacement}
            maxLength={2048}
            rows={2}
            onChange={(e) => update(index, { replacement: e.target.value })}
          />
          <select
            aria-label={`规则 ${index + 1} 作用范围`}
            className='w-full rounded border bg-background p-2 text-sm'
            value={rule.scope ?? 'all'}
            onChange={(e) =>
              update(index, {
                scope: e.target.value as PromptRewriteRule['scope'],
              })
            }
          >
            <option value='all'>提示词与工具描述</option>
            <option value='prompt'>仅提示词</option>
            <option value='tools'>仅工具描述</option>
          </select>
        </div>
      ))}
      <Button
        type='button'
        variant='outline'
        size='sm'
        onClick={() =>
          updateRules([
            ...rules,
            {
              id: randomUUID(),
              pattern: '',
              replacement: '',
              scope: 'all',
              matching: 'glob',
              enabled: true,
            },
          ])
        }
      >
        添加规则（已有 {rules.length} 条）
      </Button>
      {problem && (
        <p role='alert' className='text-xs text-destructive'>
          {problem}
        </p>
      )}
    </div>
  )
}
