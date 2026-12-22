import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'
import { tanstackRouter } from '@tanstack/router-plugin/vite'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

export default defineConfig({
  plugins: [
    tanstackRouter({
      target: 'react',
      autoCodeSplitting: true,
    }),
    react(),
    tailwindcss(),
  ],
  resolve: {
    alias: {
      '@': path.resolve(path.dirname(fileURLToPath(import.meta.url)), './src'),
    },
  },
  build: {
    rolldownOptions: {
      output: {
        // Stable vendor groups for long-lived browser caching. Split Radix and
        // Lucide into $initial vs entry-aware chunks so lightweight/public
        // routes only download primitives they actually import. Keep
        // routeTree/routes out of common-initial so lazy route hash changes do
        // not cascade.
        codeSplitting: {
          groups: [
            {
              name: 'vendor-react',
              test: /[\\/]node_modules[\\/](?:react|react-dom|scheduler)[\\/]/,
              priority: 30,
            },
            {
              name: 'vendor-tanstack',
              test: /[\\/]node_modules[\\/]@tanstack[\\/](?:react-router|router-core|react-query|query-core)[\\/]/,
              priority: 20,
            },
            {
              name: 'vendor-radix-initial',
              tags: ['$initial'],
              test: /[\\/]node_modules[\\/](?:@radix-ui|radix-ui)[\\/]/,
              priority: 16,
            },
            // 小控件和它的封装放在一起，分法固定：VM 页用到哪些控件，不影响
            // 别的页面下载什么。
            {
              name: (id) =>
                `ui-${/(?:checkbox|progress)/.test(id) ? 'check' : id.match(/(label|popover|select|switch|tabs)/)?.[1]}`,
              test: /[\\/](?:node_modules[\\/]@radix-ui[\\/]react-(?:checkbox|progress|label|popover|select|switch|tabs)[\\/].*|src[\\/]components[\\/]ui[\\/](?:label|popover|switch)\.tsx)$/,
              includeDependenciesRecursively: false,
              priority: 17,
            },
            {
              name: 'vendor-radix',
              test: /[\\/]node_modules[\\/](?:@radix-ui|radix-ui)[\\/]/,
              minShareCount: 4,
              entriesAware: true,
              entriesAwareMergeThreshold: 8 * 1024,
              priority: 15,
            },
            {
              name: 'vendor-lucide-initial',
              tags: ['$initial'],
              test: /[\\/]node_modules[\\/]lucide-react[\\/]/,
              priority: 11,
            },
            // 这几个图标多数页面都用，分法固定：VM 页换了图标，不影响别的页面
            // 下载什么。
            {
              name: 'icons-common',
              test: /[\\/]lucide-react[\\/]dist[\\/]esm[\\/]icons[\\/](?:arrow-down|arrow-up|circle|circle-alert|circle-x|clock|globe|life-buoy|power|power-off|triangle-alert|zap)\.js$/,
              includeDependenciesRecursively: false,
              priority: 10.5,
            },
            {
              name: 'vendor-lucide',
              test: /[\\/]node_modules[\\/]lucide-react[\\/]/,
              minShareCount: 4,
              entriesAware: true,
              entriesAwareMergeThreshold: 8 * 1024,
              priority: 10,
            },
            {
              name: 'common-initial',
              tags: ['$initial'],
              test: (id) =>
                !id.endsWith('.html') &&
                !/[\\/]src[\\/](?:main\.tsx|routeTree\.gen\.ts)$/.test(id) &&
                !/[\\/]src[\\/]routes[\\/]/.test(id),
              priority: 8,
            },
            {
              name: 'shared-vm-ui',
              test: /[\\/]src[\\/](?:components[\\/]ui[\\/]progress\.tsx|features[\\/]pools[\\/]pool-badges\.tsx|features[\\/]vm[\\/](?:gemini-slot|openai-degradation-state)\.ts)$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
            // VM 列表和日志页首屏都要的几个小文件，合成一次请求。
            {
              name: 'list-ui',
              test: /[\\/](?:src[\\/]hooks[\\/]virtual-layout\.ts|lucide-react[\\/]dist[\\/]esm[\\/]icons[\\/]columns-3\.js)$/,
              includeDependenciesRecursively: false,
              priority: 12,
            },
            {
              name: 'credential-lifecycle',
              test: /[\\/]src[\\/]features[\\/](?:lifecycles[\\/]labels|vm[\\/]credential-lifecycle-panel)\.tsx?$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
            // VM 页由几十个小文件组成，只合并它独有的模块，别的页面不会因此多
            // 下载。首屏的简明巡检要这一块，单槽页也共用其中几个。
            {
              name: 'vm-slot-ui',
              test: /[\\/]src[\\/]features[\\/](?:afo[\\/](?:types|supplier-badge)|vm[\\/](?:clear-restriction|schedulable-switch|vm-recovery-types|usage-meter|vm-rack-model|openai-degradation-tooltip|openai-degradation-badge))\.tsx?$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
            // 额度查询与重置：抽屉、统计弹窗和单槽页打开时才要。
            {
              name: 'vm-quota-ui',
              test: /[\\/]src[\\/]features[\\/]vm[\\/](?:active-usage-model|active-usage-action|claude-reset-cards|claude-reset-compact|claude-reset-actions|usage-windows|openai-credits|openai-quota-actions)\.tsx?$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
            {
              name: 'vm-account-meta',
              test: /[\\/]src[\\/](?:lib[\\/]subscription-expiry|features[\\/]pools[\\/]node-pool-badges|features[\\/]vm[\\/](?:vm-owner|vm-perms))\.tsx?$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
            {
              name: 'gemini-account-status',
              test: /[\\/]src[\\/]lib[\\/]gemini-(?:account-status|recovery)\.ts$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
            {
              // 单槽页、详细表和抽屉共用的小块。
              name: 'vm-detail-ui',
              test: /[\\/]src[\\/]features[\\/]vm[\\/](?:probe-status|detail-cost-by-model|dataplane-contract|openai-plan-badge|scheduling-steps|vm-scheduling|vm-scheduling-model|vm-memory-block|delete-active-hint|use-vm-test-chat|health-status-badges)\.tsx?$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
            // 两种模式和抽屉共用的行内小件。
            {
              name: 'vm-list-ui',
              test: /[\\/]src[\\/](?:lib[\\/](?:gemini-quota-groups|vm-health)|features[\\/]vm[\\/](?:vm-actions-context|subscription-expiry-badge|vm-owner-line|vm-account-identity|vm-action-menu|vm-table-columns|vm-brief-model|vm-brief-parts))\.tsx?$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
          ],
        },
      },
    },
  },
  server: {
    proxy: {
      '/api': {
        target:
          process.env.VM2API_API_PROXY ||
          process.env.KIN_API_PROXY ||
          'http://127.0.0.1:8787',
        ws: true,
        changeOrigin: true,
        secure: true,
      },
    },
  },
})
