import { defineConfig, loadEnv, type ProxyOptions } from 'vite'
import { resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import react from '@vitejs/plugin-react'
import webPackage from './package.json'

const rootDir = fileURLToPath(new URL('.', import.meta.url))
function withForwardAuth(target: string, forwardAuthValue: string): Partial<ProxyOptions> {
  return {
    target,
    changeOrigin: true,
    configure: (proxy) => {
      proxy.on('proxyReq', (proxyReq) => {
        proxyReq.setHeader('Remote-Email', forwardAuthValue)
      })
    },
  }
}

// https://vitejs.dev/config/
export default defineConfig(({ mode }) => {
  const env = loadEnv(mode, rootDir, '')
  const forwardAuthValue = env.VITE_FORWARD_EMAIL || process.env.VITE_FORWARD_EMAIL || 'admin@example.com'
  const controlProxyTarget = env.VITE_PROXY_TARGET || process.env.VITE_PROXY_TARGET || 'http://127.0.0.1:58087'
  const coreProxyTarget =
    env.VITE_CORE_PROXY_TARGET || process.env.VITE_CORE_PROXY_TARGET || 'http://127.0.0.1:58088'
  const appVersion = env.VITE_APP_VERSION?.trim() || process.env.VITE_APP_VERSION?.trim() || webPackage.version

  return {
    root: rootDir,
    define: {
      'import.meta.env.VITE_APP_VERSION': JSON.stringify(appVersion),
    },
    plugins: [
      react(),
      {
        name: 'rewrite-short-routes',
        configureServer(server) {
          server.middlewares.use((req, _res, next) => {
            const url = req.url ?? ''
            const parsed = new URL(url, 'http://localhost')
            const pathname = parsed.pathname
            if (
              (pathname === '/admin' || pathname.startsWith('/admin/')) &&
              pathname !== '/admin.html'
            ) {
              req.url = `/admin.html${parsed.search}`
            }
            if (
              (pathname === '/console' || pathname.startsWith('/console/'))
              && pathname !== '/console.html'
            ) {
              req.url = `/console.html${parsed.search}`
            }
            if (pathname === '/login' || pathname === '/login/') {
              req.url = `/login.html${parsed.search}`
            }
            if (pathname === '/registration-paused' || pathname === '/registration-paused/') {
              req.url = `/registration-paused.html${parsed.search}`
            }
            next()
          })
        },
      },
    ],
    server: {
      host: '127.0.0.1',
      port: 55173, // high port to avoid conflicts
      strictPort: true,
      proxy: {
        // Vite checks these entries in insertion order and the first match wins.
        // `/api/tavily/usage` belongs to control even though it shares the
        // `/api/tavily` prefix with core data endpoints, so match it first.
        '^/api/tavily/usage(?:[/?]|$)': withForwardAuth(controlProxyTarget, forwardAuthValue),
        // All other Tavily HTTP data endpoints, including `/research/:request_id`.
        '^/api/tavily(?:[/?]|$)': withForwardAuth(coreProxyTarget, forwardAuthValue),
        '/mcp': {
          target: coreProxyTarget,
          changeOrigin: true,
        },
        '/api': withForwardAuth(controlProxyTarget, forwardAuthValue),
        '/auth': withForwardAuth(controlProxyTarget, forwardAuthValue),
        '/health': withForwardAuth(controlProxyTarget, forwardAuthValue),
      },
    },
    build: {
      outDir: 'dist',
      emptyOutDir: true,
      manifest: true,
      rollupOptions: {
        input: {
          main: resolve(rootDir, 'index.html'),
          admin: resolve(rootDir, 'admin.html'),
          console: resolve(rootDir, 'console.html'),
          login: resolve(rootDir, 'login.html'),
          registrationPaused: resolve(rootDir, 'registration-paused.html'),
        },
      },
    },
  }
})
