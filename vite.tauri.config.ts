import { resolve } from 'node:path'
import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'

/**
 * Tauri 只复用 renderer，不经过 electron-vite。
 * 主进程/preload 的 Electron 构建仍由 electron.vite.config.ts 负责。
 */
export default defineConfig({
  root: resolve(__dirname, 'src/renderer'),
  base: './',
  resolve: {
    alias: { '@': resolve(__dirname, 'src/renderer/src') }
  },
  server: {
    port: 5174,
    strictPort: true
  },
  build: {
    outDir: resolve(__dirname, 'out/tauri-renderer'),
    emptyOutDir: true,
    rollupOptions: {
      input: { index: resolve(__dirname, 'src/renderer/index.html') }
    }
  },
  plugins: [
    react(),
    {
      // Electron 的 CSP 不放 ipc:；只在 Tauri 构建的 HTML 里临时加上。
      name: 'craftdesk-tauri-csp',
      transformIndexHtml(html) {
        return html.replace(
          "connect-src 'self'",
          "connect-src 'self' ipc: http://ipc.localhost"
        )
      }
    }
  ]
})
