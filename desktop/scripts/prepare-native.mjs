import { createRequire } from 'node:module'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { chmod, copyFile, mkdir, readdir, rm, stat } from 'node:fs/promises'
import { execFileSync } from 'node:child_process'

const desktopRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..')

// node-pty 1.1's published macOS prebuild includes a non-executable helper.
// Repair the package-local helper at installation/build time, before signing.
if (process.platform !== 'win32') {
  const require = createRequire(import.meta.url)
  const root = dirname(require.resolve('node-pty/package.json'))
  async function visit(path) {
    for (const entry of await readdir(path, { withFileTypes: true }).catch(() => [])) {
      const child = join(path, entry.name)
      if (entry.isDirectory()) await visit(child)
      else if (entry.isFile() && entry.name === 'spawn-helper') await chmod(child, 0o755)
    }
  }
  await visit(join(root, 'prebuilds'))
  await visit(join(root, 'build'))
}

async function mtimeMs(path) {
  try {
    return (await stat(path)).mtimeMs
  } catch {
    return 0
  }
}

// Build or stage the platform-specific Computer Use native helper into
// `desktop/resources/computer/` so both dev runs and packaged bundles share it.
async function prepareComputerHelper() {
  const outDir = join(desktopRoot, 'resources', 'computer')
  await mkdir(outDir, { recursive: true })

  if (process.platform === 'darwin') {
    const src = join(desktopRoot, 'native', 'macos-helper', 'AndaComputerHelper.swift')
    const out = join(outDir, 'anda-computer-helper')
    if ((await mtimeMs(out)) >= (await mtimeMs(src)) && (await mtimeMs(src)) > 0) {
      return
    }
    const target = process.arch === 'x64' ? 'x86_64-apple-macosx14.0' : 'arm64-apple-macosx14.0'
    try {
      execFileSync(
        'swiftc',
        [
          '-O',
          '-target',
          target,
          '-framework',
          'Cocoa',
          '-framework',
          'ApplicationServices',
          '-framework',
          'ScreenCaptureKit',
          '-framework',
          'Vision',
          '-framework',
          'Security',
          '-framework',
          'CoreGraphics',
          '-framework',
          'ImageIO',
          '-framework',
          'UniformTypeIdentifiers',
          src,
          '-o',
          out
        ],
        { stdio: 'inherit' }
      )
      await chmod(out, 0o755)
    } catch (error) {
      await rm(out, { force: true })
      if (process.env.npm_lifecycle_event === 'build') throw error
      console.warn(
        `[prepare-native] Skipping macOS computer helper build (${error instanceof Error ? error.message : String(error)})`
      )
    }
  } else if (process.platform === 'win32') {
    const manifest = join(desktopRoot, 'native', 'windows-helper', 'Cargo.toml')
    const built = join(
      desktopRoot,
      'native',
      'windows-helper',
      'target',
      'release',
      'anda-computer-helper.exe'
    )
    const out = join(outDir, 'anda-computer-helper.exe')
    try {
      execFileSync(
        'cargo',
        [
          'build',
          '--release',
          '--locked',
          '--manifest-path',
          manifest,
          '--target-dir',
          join(dirname(manifest), 'target')
        ],
        {
          stdio: 'inherit'
        }
      )
      await copyFile(built, out)
    } catch (error) {
      await rm(out, { force: true })
      if (process.env.npm_lifecycle_event === 'build') throw error
      console.warn(
        `[prepare-native] Skipping Windows computer helper build (${error instanceof Error ? error.message : String(error)})`
      )
    }
  } else {
    const src = join(desktopRoot, 'native', 'linux-helper', 'anda-computer-helper.py')
    const out = join(outDir, 'anda-computer-helper.py')
    if ((await mtimeMs(src)) > 0) {
      await copyFile(src, out)
      await chmod(out, 0o755)
    }
  }
}

await prepareComputerHelper()
