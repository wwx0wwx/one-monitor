import { defineConfig } from 'vite'

export default defineConfig({
  server: {
    proxy: { '/api': {
      target: process.env.MONITOR_HUB || 'http://127.0.0.1:9911',
      changeOrigin: true,
      ws: true,
    } },
  },
})
