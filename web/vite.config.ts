import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'
import { tanstackRouter } from '@tanstack/router-plugin/vite'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

export default defineConfig({
  plugins: [
    {
      name: 'panel-route-assets',
      apply: 'build',
      enforce: 'post',
      transform(code, id) {
        if (id !== '\0vite/preload-helper.js') return
        const declaration = 'export const __vitePreload ='
        if (!code.includes(declaration))
          this.error('Unsupported Vite preload helper')
        return `import { withAssetRetry } from '@/features/errors/route-assets'
          ${code.replace(declaration, 'const preloadAssets =')}
          export const __vitePreload = withAssetRetry(preloadAssets)`
      },
    },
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
    modulePreload: {
      resolveDependencies: (file, deps, { hostType }) =>
        hostType === 'js' && !deps.length ? [file] : deps,
    },
    rolldownOptions: {
      output: {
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
            {
              name: 'lucide-1',
              test: /[\\/]lucide-react[\\/]dist[\\/]esm[\\/]icons[\\/](?:chevron-down|chevron-up|coins|copy|refresh-cw|shield-check)\.js$/,
              priority: 11,
            },
            {
              name: 'lucide-2',
              test: /[\\/]lucide-react[\\/]dist[\\/]esm[\\/]icons[\\/](?:activity|chevron-left|eye|eye-off|fingerprint|globe|image|link-2|lock|pencil|shield-off|sliders-horizontal|tag|triangle-alert|undo-2|user-round-plus)\.js$/,
              priority: 11,
            },
            {
              name: 'lucide-3',
              test: /[\\/]lucide-react[\\/]dist[\\/]esm[\\/]icons[\\/](?:arrow-down|arrow-up|circle|circle-alert|circle-x|clock|life-buoy|power|power-off|zap)\.js$/,
              priority: 11,
            },
            {
              name: 'lucide-4',
              test: /[\\/]lucide-react[\\/]dist[\\/]esm[\\/]icons[\\/](?:archive|ban|bell-ring|bot|calendar-clock|clock-3|ellipsis|forward|gauge|hard-drive|magnet|message-square|minus|package-check|play|plus|radio|radio-tower|save|signature|trash-2|upload|wrench)\.js$/,
              priority: 11,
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
            {
              name: 'list-ui',
              test: /[\\/](?:src[\\/]hooks[\\/]virtual-layout\.ts|lucide-react[\\/]dist[\\/]esm[\\/]icons[\\/]columns-3\.js)$/,
              includeDependenciesRecursively: false,
              priority: 12,
            },
            {
              name: 'brand-marks',
              test: /[\\/](?:@lobehub[\\/]icons[\\/]es[\\/](?:OpenAI[\\/](?:style|components[\\/]Mono)|hooks[\\/]useFillId)|es-toolkit[\\/]dist[\\/]string[\\/](?:kebabCase|words))\.mjs$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
            {
              name: 'google-mark',
              test: /[\\/]@lobehub[\\/]icons[\\/]es[\\/]Google[\\/](?:style|components[\\/](?:Mono|Color))\.mjs$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
            {
              name: 'page-header',
              test: /[\\/]src[\\/]components[\\/](?:layout[\\/]main|page-header)\.tsx$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
            {
              name: 'credential-lifecycle',
              test: /[\\/]src[\\/]features[\\/](?:lifecycles[\\/]labels|vm[\\/]credential-lifecycle-panel)\.tsx?$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
            {
              name: 'vm-slot-ui',
              test: /[\\/]src[\\/]features[\\/](?:afo[\\/](?:types|supplier-badge)|vm[\\/](?:clear-restriction|schedulable-switch|vm-recovery-types|usage-meter|vm-rack-model|openai-degradation-tooltip|openai-degradation-badge))\.tsx?$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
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
              name: 'vm-detail-ui',
              test: /[\\/]src[\\/]features[\\/]vm[\\/](?:probe-status|detail-cost-by-model|openai-plan-badge|scheduling-steps|vm-scheduling|vm-scheduling-model|vm-memory-block|delete-active-hint|use-vm-test-chat|health-status-badges)\.tsx?$/,
              includeDependenciesRecursively: false,
              priority: 5,
            },
            {
              name: 'vm-list-ui',
              test: /[\\/]src[\\/](?:lib[\\/](?:gemini-quota-groups|vm-health)|features[\\/]vm[\\/](?:vm-actions-context|subscription-expiry-badge|vm-owner-line|vm-account-identity|vm-action-menu|vm-table-columns|vm-brief-model|vm-brief-parts|dataplane-contract|window-timing))\.tsx?$/,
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
        target: process.env.VM2API_API_PROXY || 'http://127.0.0.1:8787',
        ws: true,
        changeOrigin: true,
        secure: true,
      },
    },
  },
})
