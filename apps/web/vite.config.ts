// SPDX-License-Identifier: Apache-2.0
import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import { PRODUCT } from './src/product'

// Local mode: the Vite dev server proxies /api to the loopback Rust service.
// The production build is static assets served BY the Rust service itself.
export default defineConfig({
  plugins: [
    react(),
    // The page title carries the display name, written once in src/product.ts.
    { name: 'product-name', transformIndexHtml: (html: string) => html.replaceAll('%PRODUCT%', PRODUCT) },
  ],
  server: {
    host: '127.0.0.1',
    proxy: {
      '/api': 'http://127.0.0.1:8787',
      '/healthz': 'http://127.0.0.1:8787',
    },
  },
  test: {
    environment: 'jsdom',
    globals: true,
    setupFiles: ['./src/test-setup.ts'],
    include: ['src/**/*.test.{ts,tsx}'],
  },
})
