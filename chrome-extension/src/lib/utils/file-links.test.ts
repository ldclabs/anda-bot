import { describe, expect, it } from 'vitest'
import { fileIconKind, fileTarget, inlineCodeFileInfo, parseFileUri } from './file-links'

describe('file-links', () => {
  it('parses fileTarget paths and line numbers', () => {
    expect(fileTarget('src/app.ts')).toEqual({ path: 'src/app.ts' })
    expect(fileTarget('./a/b.rs:42')).toEqual({ path: './a/b.rs', line: 42 })
    expect(fileTarget('anda_bot/src/main.rs#L10-L20')).toEqual({
      path: 'anda_bot/src/main.rs',
      line: 10
    })
    expect(fileTarget('README.md')).toEqual({ path: 'README.md' })
    expect(fileTarget('C:\\repo\\x.ts')).toEqual({ path: 'C:\\repo\\x.ts' })
    expect(fileTarget('file:///tmp/c.txt')).toEqual({ path: '/tmp/c.txt' })
    expect(fileTarget('file:///tmp/c.txt#L15-L30')).toEqual({ path: '/tmp/c.txt', line: 15 })
    expect(fileTarget('file:///tmp/a%20b/c.txt')).toBeNull()
  })

  it('parses explicit file:// URIs including spaces and line ranges', () => {
    expect(parseFileUri('file:///repo/src/validator_rpc.rs#L10-L25')).toEqual({
      path: '/repo/src/validator_rpc.rs',
      line: 10,
      name: 'validator_rpc.rs',
      extension: 'rs',
      kind: 'rust',
      title: '/repo/src/validator_rpc.rs#L10-L25'
    })
    expect(parseFileUri('file:///Users/me/My%20Docs/notes.md')).toEqual({
      path: '/Users/me/My Docs/notes.md',
      name: 'notes.md',
      extension: 'md',
      kind: 'markdown',
      title: '/Users/me/My Docs/notes.md'
    })
    expect(parseFileUri('file:///C:/repo/App.svelte#L4')).toEqual({
      path: 'C:/repo/App.svelte',
      line: 4,
      name: 'App.svelte',
      extension: 'svelte',
      kind: 'svelte',
      title: 'C:/repo/App.svelte#L4'
    })
    expect(parseFileUri('https://example.com/a.rs')).toBeNull()
    expect(parseFileUri('file:///tmp/folder/')).toBeNull()
  })

  it('recognizes unambiguous inline code file references without flagging routes or symbols', () => {
    expect(inlineCodeFileInfo('validator_rpc.rs')).toMatchObject({
      path: 'validator_rpc.rs',
      kind: 'rust',
      name: 'validator_rpc.rs'
    })
    expect(inlineCodeFileInfo('anda_bot/src/main.rs:42')).toMatchObject({
      path: 'anda_bot/src/main.rs',
      line: 42,
      kind: 'rust'
    })
    expect(inlineCodeFileInfo('Cargo.toml')).toMatchObject({ kind: 'config' })
    expect(inlineCodeFileInfo('Dockerfile')).toMatchObject({ kind: 'config' })
    expect(inlineCodeFileInfo('.gitignore')).toMatchObject({ kind: 'config' })

    for (const nonFile of [
      '/pki/vetkd/derive',
      '.share',
      '1 MiB',
      'DeriveVetKdByKey',
      'open_vetkd_challenges',
      'signer_vault::masters',
      'retired_height == signed_height',
      'UI/UX',
      'v1.2',
      'foo()'
    ]) {
      expect(inlineCodeFileInfo(nonFile), nonFile).toBeNull()
    }
  })

  it('maps extensions to expected file icon kinds', () => {
    expect(fileIconKind('chain_kernel.rs')).toBe('rust')
    expect(fileIconKind('App.svelte')).toBe('svelte')
    expect(fileIconKind('client.ts')).toBe('ts')
    expect(fileIconKind('script.mjs')).toBe('js')
    expect(fileIconKind('schema.yaml')).toBe('config')
    expect(fileIconKind('README.md')).toBe('markdown')
    expect(fileIconKind('deploy.sh')).toBe('shell')
    expect(fileIconKind('Makefile')).toBe('shell')
    expect(fileIconKind('unknown.xyz')).toBe('file')
  })
})
