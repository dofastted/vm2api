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
              test: /[\\/]src[\\/](?:components[\\/]ui[\\/]progress\.tsx|features[\\/]pools[\\/]pool-badges\.tsx|features[\\/]vm[\\/](?:(?:gemini-slot|vm-action-permissions)\.ts|(?:vm-dialog-actions|vm-confirm-dialog|pending-vm-write)\.tsx))$/,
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
