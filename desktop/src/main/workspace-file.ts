import { spawn } from 'node:child_process'
import { lstat, open, readdir, realpath, stat } from 'node:fs/promises'
import { isAbsolute, join, relative, sep } from 'node:path'
import {
  DIRECTORY_LIMIT,
  FILE_LIST_LIMIT,
  FILE_PREVIEW_LIMIT,
  type WorkspaceEntry,
  type WorkspaceFileList,
  type WorkspaceFilePreview,
  type WorkspaceListing
} from '../shared/workbench'

/**
 * Resolves a path a transcript names to a file inside `root`, the chat's
 * authorized workspace (already a real path). Symbolic links are followed
 * first, so a link cannot lead the preview outside the folder.
 */
export async function resolveWorkspacePath(root: string, path: string): Promise<string> {
  if (typeof path !== 'string' || !path || path.length > 4096 || path.includes('\0'))
    throw new Error('Invalid file path')
  let target: string
  try {
    target = await realpath(isAbsolute(path) ? path : join(root, path))
  } catch {
    throw new Error('This file was not found in the chat’s workspace.')
  }
  const child = relative(root, target)
  if (child.startsWith('..') || isAbsolute(child))
    throw new Error('This file is outside the chat’s workspace.')
  return target
}
const workspacePath = (root: string, target: string) => relative(root, target).split(sep).join('/')

/** A bounded text preview; binary files report only their size. */
export async function readWorkspaceFile(root: string, path: string): Promise<WorkspaceFilePreview> {
  const target = await resolveWorkspacePath(root, path)
  const stat = await lstat(target)
  if (!stat.isFile()) throw new Error('Only files can be previewed.')
  const length = Math.min(stat.size, FILE_PREVIEW_LIMIT)
  const buffer = Buffer.alloc(length)
  const handle = await open(target, 'r')
  try {
    await handle.read(buffer, 0, length, 0)
  } finally {
    await handle.close()
  }
  const binary = buffer.includes(0)
  return {
    path: workspacePath(root, target),
    size: stat.size,
    text: binary ? '' : buffer.toString('utf8'),
    binary,
    truncated: stat.size > length
  }
}

/**
 * Runs a read-only Git command in `cwd` and collects its NUL-separated output,
 * at most `limit` items. `null` when Git is missing or `cwd` is no repository.
 */
function gitItems(
  cwd: string,
  args: string[],
  { input, limit = Infinity, ok = [0] }: { input?: string; limit?: number; ok?: number[] } = {}
): Promise<{ items: string[]; truncated: boolean } | null> {
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([key]) => !key.startsWith('GIT_'))
  )
  return new Promise((resolve) => {
    const child = spawn('git', ['--no-pager', '-c', 'core.fsmonitor=false', ...args], {
      cwd,
      env: { ...env, GIT_TERMINAL_PROMPT: '0' },
      windowsHide: true
    })
    const items: string[] = []
    let rest = ''
    let truncated = false
    const timer = setTimeout(() => child.kill(), 15_000)
    child.stdout.setEncoding('utf8').on('data', (data: string) => {
      if (truncated) return
      const parts = (rest + data).split('\0')
      rest = parts.pop()!
      for (const part of parts) {
        if (items.length >= limit) {
          truncated = true
          child.kill()
          break
        }
        items.push(part)
      }
    })
    child.stderr.resume()
    child.stdin.on('error', () => {})
    child.stdin.end(input)
    child.on('error', () => {
      clearTimeout(timer)
      resolve(null)
    })
    child.on('close', (code) => {
      clearTimeout(timer)
      resolve(truncated || (code !== null && ok.includes(code)) ? { items, truncated } : null)
    })
  })
}

/**
 * A folder of the workspace for the Files panel: folders first, then files,
 * by name. Entries Git ignores are marked, so the panel can dim them.
 */
export async function listWorkspaceDirectory(
  root: string,
  path: string
): Promise<WorkspaceListing> {
  if (typeof path !== 'string') throw new Error('Invalid file path')
  const target = path ? await resolveWorkspacePath(root, path) : root
  if (!(await stat(target)).isDirectory()) throw new Error('Only folders can be listed.')
  const base = workspacePath(root, target)
  const dirents = (await readdir(target, { withFileTypes: true })).filter(
    (dirent) => dirent.name !== '.git'
  )
  const links = new Set<string>()
  const entries: WorkspaceEntry[] = await Promise.all(
    dirents.map(async (dirent) => {
      const path = base ? `${base}/${dirent.name}` : dirent.name
      if (!dirent.isSymbolicLink()) return { name: dirent.name, path, dir: dirent.isDirectory() }
      // A link shows as what it leads to; one that leaves the workspace cannot be opened.
      links.add(path)
      const dir = await stat(join(target, dirent.name)).then(
        (link) => link.isDirectory(),
        () => false
      )
      return { name: dirent.name, path, dir }
    })
  )
  entries.sort(
    (a, b) =>
      Number(b.dir) - Number(a.dir) ||
      a.name.localeCompare(b.name, undefined, { numeric: true, sensitivity: 'base' })
  )
  const shown = entries.slice(0, DIRECTORY_LIMIT)
  // Exit status 1 means nothing is ignored. A folder is asked about with its
  // trailing slash, so `target/` rules match it; not a link, which Git
  // refuses to look beyond.
  const asked = shown.map((entry) =>
    entry.dir && !links.has(entry.path) ? `${entry.path}/` : entry.path
  )
  const ignored = await gitItems(root, ['check-ignore', '-z', '--stdin'], {
    input: asked.length ? `${asked.join('\0')}\0` : '',
    ok: [0, 1]
  })
  const names = new Set(ignored?.items.map((item) => item.replace(/\/$/, '')))
  return {
    entries: shown.map((entry) => (names.has(entry.path) ? { ...entry, ignored: true } : entry)),
    truncated: entries.length > shown.length
  }
}

/**
 * The workspace's files for the Files panel's filter: those Git tracks or
 * would not ignore, else a bounded walk that skips dependency folders.
 */
export async function listWorkspaceFiles(root: string): Promise<WorkspaceFileList> {
  const git = await gitItems(
    root,
    ['ls-files', '-z', '--cached', '--others', '--exclude-standard'],
    {
      limit: FILE_LIST_LIMIT
    }
  )
  if (git) return { files: [...new Set(git.items)], truncated: git.truncated }
  const files: string[] = []
  const folders = ['']
  const skipped = new Set(['.git', 'node_modules', 'target', '.venv', '__pycache__'])
  while (folders.length && files.length < FILE_LIST_LIMIT) {
    const folder = folders.shift()!
    let dirents
    try {
      dirents = await readdir(join(root, folder), { withFileTypes: true })
    } catch {
      continue
    }
    for (const dirent of dirents) {
      const path = folder ? `${folder}/${dirent.name}` : dirent.name
      if (dirent.isDirectory()) {
        if (!skipped.has(dirent.name)) folders.push(path)
      } else if (dirent.isFile()) files.push(path)
    }
  }
  return { files: files.slice(0, FILE_LIST_LIMIT), truncated: files.length >= FILE_LIST_LIMIT }
}
