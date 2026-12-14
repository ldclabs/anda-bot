import { afterEach, expect, it } from 'vitest'
import { execFile } from 'node:child_process'
import { promisify } from 'node:util'
import { mkdtemp, mkdir, realpath, rm, symlink, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import {
  listWorkspaceDirectory,
  listWorkspaceFiles,
  readWorkspaceFile
} from '../src/main/workspace-file'
import { FILE_PREVIEW_LIMIT } from '../src/shared/workbench'

const directories: string[] = []
afterEach(async () => {
  for (const path of directories.splice(0)) await rm(path, { recursive: true, force: true })
})

it('previews files inside the workspace and refuses paths that leave it', async () => {
  const home = await realpath(await mkdtemp(join(tmpdir(), 'anda-file-test-')))
  directories.push(home)
  const root = join(home, 'root')
  await mkdir(join(root, 'src'), { recursive: true })
  await writeFile(join(root, 'src', 'a.ts'), 'export {}\n')
  await writeFile(join(root, 'big.txt'), 'x'.repeat(FILE_PREVIEW_LIMIT + 10))
  await writeFile(join(root, 'bin.dat'), Buffer.from([1, 0, 2]))
  await writeFile(join(home, 'secret.txt'), 'secret')
  await symlink(join(home, 'secret.txt'), join(root, 'link.txt'))

  expect(await readWorkspaceFile(root, 'src/a.ts')).toMatchObject({
    path: 'src/a.ts',
    text: 'export {}\n',
    binary: false,
    truncated: false
  })
  expect(await readWorkspaceFile(root, join(root, 'src', 'a.ts'))).toMatchObject({
    path: 'src/a.ts'
  })
  expect(await readWorkspaceFile(root, 'big.txt')).toMatchObject({ truncated: true })
  expect(await readWorkspaceFile(root, 'bin.dat')).toMatchObject({ binary: true, text: '' })
  await expect(readWorkspaceFile(root, '../secret.txt')).rejects.toThrow('outside')
  await expect(readWorkspaceFile(root, 'link.txt')).rejects.toThrow('outside')
  await expect(readWorkspaceFile(root, 'missing.ts')).rejects.toThrow('not found')
  await expect(readWorkspaceFile(root, 'src')).rejects.toThrow('Only files')
})

it('lists a folder for the Files panel, folders first and ignored entries marked', async () => {
  const home = await realpath(await mkdtemp(join(tmpdir(), 'anda-file-test-')))
  directories.push(home)
  const root = join(home, 'root')
  await mkdir(join(root, 'src', 'nested'), { recursive: true })
  await mkdir(join(root, 'target'))
  await mkdir(join(home, 'outside'))
  await writeFile(join(root, 'b.txt'), 'b')
  await writeFile(join(root, 'A.md'), 'a')
  await writeFile(join(root, 'debug.log'), 'log')
  await writeFile(join(root, '.gitignore'), 'target/\n*.log\n')
  await writeFile(join(root, 'src', 'main.rs'), 'fn main() {}')
  await writeFile(join(root, 'target', 'out.bin'), 'x')
  await symlink(join(home, 'outside'), join(root, 'away'))
  await promisify(execFile)('git', ['init', '-q'], { cwd: root })

  const listing = await listWorkspaceDirectory(root, '')
  expect(listing.truncated).toBe(false)
  expect(listing.entries).toEqual([
    { name: 'away', path: 'away', dir: true },
    { name: 'src', path: 'src', dir: true },
    { name: 'target', path: 'target', dir: true, ignored: true },
    { name: '.gitignore', path: '.gitignore', dir: false },
    { name: 'A.md', path: 'A.md', dir: false },
    { name: 'b.txt', path: 'b.txt', dir: false },
    { name: 'debug.log', path: 'debug.log', dir: false, ignored: true }
  ])
  expect((await listWorkspaceDirectory(root, 'src')).entries.map((entry) => entry.path)).toEqual([
    'src/nested',
    'src/main.rs'
  ])
  // A link out of the workspace shows, but does not open.
  await expect(listWorkspaceDirectory(root, 'away')).rejects.toThrow('outside')
  await expect(listWorkspaceDirectory(root, '../')).rejects.toThrow('outside')
  await expect(listWorkspaceDirectory(root, 'b.txt')).rejects.toThrow('Only folders')

  // The filter's list: what Git would not ignore, links as Git sees them.
  expect((await listWorkspaceFiles(root)).files.sort()).toEqual([
    '.gitignore',
    'A.md',
    'away',
    'b.txt',
    'src/main.rs'
  ])
  // Outside a repository, a walk that skips dependency folders.
  const plain = join(home, 'plain')
  await mkdir(join(plain, 'node_modules', 'pkg'), { recursive: true })
  await mkdir(join(plain, 'docs'))
  await writeFile(join(plain, 'node_modules', 'pkg', 'index.js'), '')
  await writeFile(join(plain, 'docs', 'guide.md'), '')
  await writeFile(join(plain, 'notes.txt'), '')
  expect(await listWorkspaceFiles(plain)).toEqual({
    files: ['notes.txt', 'docs/guide.md'],
    truncated: false
  })
  // Not ignored outside a repository either.
  expect((await listWorkspaceDirectory(plain, '')).entries.some((entry) => entry.ignored)).toBe(
    false
  )
})
