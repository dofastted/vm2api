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
        // Stable vendor groups for long-lived browser caching, plus entry-aware
        // merging for small shared UI modules. Keep routeTree/routes out of
        // common-initial so lazy route hash changes do not cascade.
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
              name: 'vendor-radix',
              test: /[\\/]node_modules[\\/](?:@radix-ui|radix-ui)[\\/]/,
              priority: 15,
            },
            {
              name: 'vendor-lucide',
              test: /[\\/]node_modules[\\/]lucide-react[\\/]/,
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
              name: 'app-ui',
              test: (id) =>
                /[\\/]src[\\/]components[\\/]/.test(id) &&
                !/(?:calendar|chart|command|form|input-otp|novnc-viewer|ws-terminal|model-vendor-icon)\.tsx$/.test(
                  id
                ) &&
                !/[\\/]data-table[\\/]/.test(id),
              entriesAware: true,
              entriesAwareMergeThreshold: 16 * 1024,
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
