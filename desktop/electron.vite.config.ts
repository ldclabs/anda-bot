import { resolve } from 'node:path'
import { defineConfig, externalizeDepsPlugin } from 'electron-vite'
import { svelte } from '@sveltejs/vite-plugin-svelte'
import tailwindcss from '@tailwindcss/vite'

export default defineConfig({
  main: {
    plugins: [externalizeDepsPlugin()],
    build: {
      rollupOptions: {
        input: { index: resolve('src/main/index.ts'), 'pty-host': resolve('src/main/pty-host.ts') }
      }
    }
  },
  preload: {
    plugins: [externalizeDepsPlugin()],
    build: {
      rollupOptions: {
        input: {
          index: resolve('src/preload/index.ts'),
          'computer-pill': resolve('src/preload/computer-pill.ts')
        },
        output: { format: 'cjs', entryFileNames: '[name].js' }
      }
    }
  },
  renderer: {
    root: resolve('src/renderer'),
    resolve: {
      alias: {
        $lib: resolve('../chrome-extension/src/lib'),
        $extension: resolve('../chrome-extension/src')
      },
      dedupe: ['svelte']
    },
    plugins: [tailwindcss(), svelte()],
    build: {
      rollupOptions: {
        input: {
          index: resolve('src/renderer/index.html'),
          'computer-pill': resolve('src/renderer/computer-pill.html')
        }
      },
      chunkSizeWarningLimit: 2000
    },
    server: { fs: { allow: [resolve('..')] } }
  }
})
