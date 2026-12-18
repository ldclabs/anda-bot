/**
 * File reference recognition and inline file-type icons for rendered Markdown.
 * Shared by the Chrome extension and Anda Desktop.
 */

export interface FileTarget {
  path: string
  line?: number
}

export type FileIconKind =
  | 'rust'
  | 'ts'
  | 'js'
  | 'svelte'
  | 'vue'
  | 'python'
  | 'go'
  | 'c'
  | 'java'
  | 'html'
  | 'css'
  | 'config'
  | 'markdown'
  | 'shell'
  | 'data'
  | 'image'
  | 'file'

export interface FileLinkInfo extends FileTarget {
  name: string
  extension: string
  kind: FileIconKind
  title: string
}

// Bare file names count only with an extension people put in prose.
const KNOWN_EXTENSIONS = new Set(
  (
    'bash c cc cfg conf cpp cs css csv cts fish go graphql h hpp htm html ini java js json ' +
    'jsonc jsx kt less lock log md mdx mjs cjs mts php proto ps1 py pyi rb rs sass scss sh sql ' +
    'svelte svg swift toml ts tsx tsv txt vue wasm xml yaml yml zsh'
  ).split(' ')
)

const KNOWN_EXTENSIONLESS_FILES = new Set([
  'dockerfile',
  'makefile',
  'license',
  'readme',
  'changelog',
  'gemfile',
  'rakefile',
  'procfile',
  'justfile',
  'cargo.lock'
])

const KNOWN_DOTFILES = new Set([
  '.gitignore',
  '.gitattributes',
  '.gitmodules',
  '.dockerignore',
  '.editorconfig',
  '.npmrc',
  '.nvmrc',
  '.prettierrc',
  '.eslintrc',
  '.env.example',
  '.env.local',
  '.env.sample'
])

const LINE_SUFFIX = /(?::(\d+)(?::\d+)?|#L(\d+)(?:-L?(\d+))?)$/

function stripLineSuffix(text: string): { path: string; line?: number; suffixText: string } {
  const match = LINE_SUFFIX.exec(text)
  if (!match) return { path: text, suffixText: '' }
  const line = Number(match[1] || match[2])
  return {
    path: text.slice(0, match.index),
    line: Number.isFinite(line) && line > 0 ? line : undefined,
    suffixText: match[0]
  }
}

function fileBasename(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).at(-1) || path
}

function fileExtension(name: string): string {
  const match = /\.([A-Za-z][A-Za-z0-9]{0,9})$/.exec(name)
  return match ? match[1]!.toLowerCase() : ''
}

export function fileIconKind(name: string): FileIconKind {
  const lower = name.toLowerCase()
  const ext = fileExtension(lower)
  switch (ext) {
    case 'rs':
      return 'rust'
    case 'ts':
    case 'tsx':
    case 'mts':
    case 'cts':
      return 'ts'
    case 'js':
    case 'jsx':
    case 'mjs':
    case 'cjs':
      return 'js'
    case 'svelte':
      return 'svelte'
    case 'vue':
      return 'vue'
    case 'py':
    case 'pyi':
      return 'python'
    case 'go':
      return 'go'
    case 'c':
    case 'cc':
    case 'cpp':
    case 'h':
    case 'hpp':
    case 'cs':
      return 'c'
    case 'java':
    case 'kt':
    case 'swift':
    case 'rb':
    case 'php':
      return 'java'
    case 'html':
    case 'htm':
      return 'html'
    case 'css':
    case 'scss':
    case 'sass':
    case 'less':
      return 'css'
    case 'json':
    case 'jsonc':
    case 'yaml':
    case 'yml':
    case 'toml':
    case 'ini':
    case 'cfg':
    case 'conf':
    case 'xml':
    case 'lock':
    case 'proto':
    case 'graphql':
      return 'config'
    case 'md':
    case 'mdx':
      return 'markdown'
    case 'sh':
    case 'bash':
    case 'zsh':
    case 'fish':
    case 'ps1':
      return 'shell'
    case 'sql':
    case 'csv':
    case 'tsv':
      return 'data'
    case 'png':
    case 'jpg':
    case 'jpeg':
    case 'gif':
    case 'webp':
    case 'svg':
    case 'ico':
      return 'image'
    default:
      if (lower === 'makefile' || lower === 'justfile') return 'shell'
      if (lower === 'dockerfile' || KNOWN_DOTFILES.has(lower)) return 'config'
      return 'file'
  }
}

/**
 * A file named by inline code or a link in the transcript: `src/app.ts`,
 * `./a/b.rs:42`, `C:\repo\x.ts`, `README.md`, `file:///tmp/c.txt#L10-L20`.
 * Anything with a scheme other than `file:` (a web link), spaces, or call syntax is not one.
 */
export function fileTarget(raw: string): FileTarget | null {
  let text = raw.trim()
  if (!text || text.length > 1024) return null
  if (text.startsWith('file://')) {
    try {
      const parsed = new URL(text)
      text = `${decodeURIComponent(parsed.pathname).replace(/^\/([A-Za-z]:\/)/, '$1')}${parsed.hash}`
    } catch {
      return null
    }
  } else if (/^[a-z][a-z0-9+.-]*:/i.test(text) && !/^[A-Za-z]:[\\/]/.test(text)) return null
  const { path, line } = stripLineSuffix(text)
  if (!/^[\w@.+~:\\/-]+$/.test(path) || path.endsWith('/') || path.endsWith('\\')) return null
  const name = path.split(/[\\/]/).at(-1) || ''
  const lower = name.toLowerCase()
  const extension = fileExtension(name)
  const nested = /[\\/]/.test(path)
  if (
    nested
      ? !name || name === '.' || name === '..'
      : (!extension || !KNOWN_EXTENSIONS.has(extension)) &&
        !KNOWN_EXTENSIONLESS_FILES.has(lower) &&
        !KNOWN_DOTFILES.has(lower)
  )
    return null
  if (nested && !extension && !/^\.?[\w-]+$/.test(name)) return null
  return line ? { path, line } : { path }
}

/**
 * Parses an explicit `file://` URI from a Markdown link, permitting spaces and
 * non-ASCII characters in local paths (e.g. `file:///Users/me/My%20Docs/a.rs#L10-L20`).
 */
export function parseFileUri(href: string): FileLinkInfo | null {
  const trimmed = href.trim()
  if (!/^file:\/\//i.test(trimmed) || trimmed.length > 2048) return null
  let decodedPath: string
  let hash = ''
  try {
    const parsed = new URL(trimmed)
    decodedPath = decodeURIComponent(parsed.pathname).replace(/^\/([A-Za-z]:\/)/, '$1')
    hash = parsed.hash || ''
  } catch {
    return null
  }
  if (!decodedPath || decodedPath === '/' || decodedPath.endsWith('/') || decodedPath.endsWith('\\'))
    return null
  const { path, line, suffixText } = stripLineSuffix(`${decodedPath}${hash}`)
  if (!path || path.endsWith('/') || path.endsWith('\\')) return null
  const name = fileBasename(path)
  if (!name || name === '.' || name === '..') return null
  const extension = fileExtension(name)
  return {
    path,
    ...(line ? { line } : {}),
    name,
    extension,
    kind: fileIconKind(name),
    title: `${path}${suffixText}`
  }
}

/**
 * Stricter check for auto-rendering inline `<code>` as a styled file reference
 * with a file-type icon. Avoids false positives on API routes (`/pki/vetkd/derive`),
 * bare extensions (`.share`), and prose slash pairs (`UI/UX`).
 */
export function inlineCodeFileInfo(raw: string): FileLinkInfo | null {
  const trimmed = raw.trim()
  if (!trimmed || trimmed.length > 512) return null
  if (/^file:\/\//i.test(trimmed)) return null
  const target = fileTarget(trimmed)
  if (!target) return null

  const { path, line, suffixText } = stripLineSuffix(trimmed)
  const name = fileBasename(path)
  const lower = name.toLowerCase()
  const extension = fileExtension(name)

  // Bare extension tokens like `.share` or `.rs` (dot followed by extension with no stem)
  // are prose references to extensions, unless it is a well-known dotfile like `.gitignore`.
  if (name.startsWith('.') && name.indexOf('.', 1) === -1) {
    if (!KNOWN_DOTFILES.has(lower)) return null
  } else if (extension) {
    if (!KNOWN_EXTENSIONS.has(extension)) return null
  } else {
    // Extensionless names only count when unambiguously a standard project file.
    if (!KNOWN_EXTENSIONLESS_FILES.has(lower) && !KNOWN_DOTFILES.has(lower)) return null
  }

  return {
    path: target.path,
    ...(line ? { line } : {}),
    name,
    extension,
    kind: fileIconKind(name),
    title: `${target.path}${suffixText}`
  }
}

// Pure geometric vector paths (zero <text> nodes) so icon markup never leaks
// characters into `textContent` or text selection copying.
const FILE_ICON_PATHS: Record<FileIconKind, string> = {
  // Rust gear + stylized R center (matches technical Rust badge feel)
  rust: '<circle cx="8" cy="8" r="6.5" fill="currentColor" opacity="0.16"/><path fill="currentColor" d="M7.3 1.4h1.4l.4 1.3c.5.1 1 .3 1.4.6l1.2-.6 1 1-.6 1.2c.3.4.5.9.6 1.4l1.3.4v1.4l-1.3.4c-.1.5-.3 1-.6 1.4l.6 1.2-1 1-1.2-.6c-.4.3-.9.5-1.4.6l-.4 1.3H7.3l-.4-1.3c-.5-.1-1-.3-1.4-.6l-1.2.6-1-1 .6-1.2c-.3-.4-.5-.9-.6-1.4L2 8.7V7.3l1.3-.4c.1-.5.3-1 .6-1.4l-.6-1.2 1-1 1.2.6c.4-.3.9-.5 1.4-.6l.4-1.3Zm.7 3.1a3.5 3.5 0 1 0 0 7 3.5 3.5 0 0 0 0-7Zm-1.5 1.7h2c.9 0 1.4.4 1.4 1.1 0 .5-.3.9-.8 1l.9 1.5H8.8l-.8-1.3h-.5v1.3h-1V6.2Zm1 1.6h.8c.3 0 .5-.1.5-.4s-.2-.4-.5-.4h-.8v.8Z"/>',
  // TypeScript rounded tile with geometric T-S stroke
  ts: '<rect x="1.5" y="1.5" width="13" height="13" rx="2.5" fill="currentColor"/><path fill="#fff" d="M3.5 6.4h4.2v1.1H6.2v4.6H5V7.5H3.5V6.4Zm7.3 1c-.6 0-1 .2-1 .6 0 .3.3.5 1.1.7 1.2.3 1.9.8 1.9 1.8 0 1.1-.9 1.7-2.2 1.7-.9 0-1.7-.3-2.2-.8l.7-.9c.4.4 1 .6 1.5.6.6 0 1-.2 1-.6s-.3-.5-1.1-.7c-1.2-.3-1.8-.8-1.8-1.7 0-1 .8-1.7 2.1-1.7.8 0 1.5.2 2 .6l-.6.9c-.4-.3-.9-.5-1.4-.5Z"/>',
  // JavaScript rounded tile with geometric J-S stroke
  js: '<rect x="1.5" y="1.5" width="13" height="13" rx="2.5" fill="currentColor"/><path fill="#1f2937" d="M6.6 6.4h1.2v3.8c0 1.3-.7 2-2 2-.8 0-1.4-.3-1.8-.8l.8-.8c.2.3.5.5.9.5.6 0 .9-.3.9-1V6.4Zm4.2 1c-.6 0-.9.2-.9.5 0 .3.2.5 1 .7 1.2.3 1.8.8 1.8 1.8 0 1.1-.9 1.8-2.2 1.8-.9 0-1.7-.3-2.2-.8l.7-.9c.4.4 1 .6 1.5.6.6 0 1-.2 1-.6s-.3-.5-1.1-.7c-1.1-.3-1.8-.8-1.8-1.7 0-1 .8-1.7 2.1-1.7.8 0 1.5.2 2 .6l-.6.9c-.4-.3-.8-.5-1.3-.5Z"/>',
  // Svelte ribbon emblem
  svelte:
    '<path fill="currentColor" d="M12.2 3.3c-1-1.4-3-1.8-4.4-.9L4.5 4.5a3 3 0 0 0-1.3 3.1c.1.4.3.8.5 1.1a3 3 0 0 0-.2 2.4c.4 1.6 2 2.7 3.7 2.4.5-.1 1-.3 1.4-.6l3.3-2.1a3 3 0 0 0 1.3-3.1 3 3 0 0 0-.5-1.1 3 3 0 0 0-.5-3.3ZM7.6 11.7a1.5 1.5 0 0 1-2-.5 1.5 1.5 0 0 1 .4-2l1.6-1 .8.5-1.6 1a.5.5 0 0 0-.1.7.5.5 0 0 0 .7.1l2.7-1.7a.5.5 0 0 0 .1-.7.5.5 0 0 0-.7-.1l-1.5 1-.8-.5 1.5-1a1.5 1.5 0 0 1 2 .5 1.5 1.5 0 0 1-.4 2l-2.7 1.7Z"/>',
  // Vue chevrons
  vue: '<path fill="currentColor" d="M1.5 2.5h2.6L8 9.2l3.9-6.7h2.6L8 13.8 1.5 2.5Z"/><path fill="currentColor" opacity="0.55" d="M4.1 2.5h2.4L8 5.1l1.5-2.6h2.4L8 9.2 4.1 2.5Z"/>',
  // Python intertwined emblem
  python:
    '<path fill="currentColor" d="M7.9 1.8c-2.6 0-2.4 1.1-2.4 1.1v1.2h2.5v.4H4.5S2.8 4.3 2.8 7s1.5 2.6 1.5 2.6h.9V8.3s0-1.5 1.5-1.5h2.5s1.4 0 1.4-1.4V3.2s.2-1.4-2.7-1.4ZM6.5 2.6a.5.5 0 1 1 0 1 .5.5 0 0 1 0-1Z"/><path fill="currentColor" opacity="0.65" d="M8.1 14.2c2.6 0 2.4-1.1 2.4-1.1v-1.2H8v-.4h3.5s1.7.2 1.7-2.5-1.5-2.6-1.5-2.6h-.9v1.3s0 1.5-1.5 1.5H6.8s-1.4 0-1.4 1.4v2.2s-.2 1.4 2.7 1.4Zm1.4-.8a.5.5 0 1 1 0-1 .5.5 0 0 1 0 1Z"/>',
  // Go streamlined emblem
  go: '<path fill="currentColor" d="M2 5.6h3.2v1H2v-1Zm-.8 2h2.8v1H1.2v-1Zm1.2 2h2.4v1H2.4v-1ZM9.5 4.2a3.8 3.8 0 1 0 0 7.6 3.8 3.8 0 0 0 0-7.6Zm0 1.4a2.4 2.4 0 1 1-2.2 1.5h2.3v1.2H8.2a2.4 2.4 0 1 0 1.3-2.7Z"/>',
  // Code brackets for C / C++ / C#
  c: '<path fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" d="M5.5 4.5 2 8l3.5 3.5M10.5 4.5 14 8l-3.5 3.5M9 3.5 7 12.5"/>',
  // Diamond/gem language icon for Java / Kotlin / Swift / Ruby / PHP
  java: '<path fill="currentColor" opacity="0.18" d="M8 1.8 14 6.5 8 14.2 2 6.5 8 1.8Z"/><path fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" d="M8 1.8 14 6.5 8 14.2 2 6.5 8 1.8ZM2.4 6.5h11.2"/>',
  // HTML tag brackets
  html: '<path fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" d="M5.2 4.2 1.8 8l3.4 3.8M10.8 4.2 14.2 8l-3.4 3.8"/>',
  // CSS hash mark
  css: '<path fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" d="M6.2 2.5 4.8 13.5M11.2 2.5 9.8 13.5M2.5 6h11M2 10h11"/>',
  // JSON / YAML / TOML curly braces
  config:
    '<path fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round" d="M5.5 2.5c-1.2 0-1.6.7-1.6 1.7v2c0 .9-.5 1.5-1.4 1.8.9.3 1.4.9 1.4 1.8v2c0 1 .4 1.7 1.6 1.7M10.5 2.5c1.2 0 1.6.7 1.6 1.7v2c0 .9.5 1.5 1.4 1.8-.9.3-1.4.9-1.4 1.8v2c0 1-.4 1.7-1.6 1.7"/>',
  // Markdown document with down arrow
  markdown:
    '<rect x="1.75" y="3" width="12.5" height="10" rx="1.8" fill="none" stroke="currentColor" stroke-width="1.35"/><path fill="currentColor" d="M3.8 10.6V5.4h1.3l1.3 1.8 1.3-1.8H9v5.2H7.8V7.4L6.4 9.2 5 7.4v3.2H3.8Zm7.3 0L9.5 8.5h1.1V5.4h1.1v3.1h1.1l-1.7 2.1Z"/>',
  // Shell terminal >_
  shell:
    '<rect x="1.75" y="2.5" width="12.5" height="11" rx="2" fill="none" stroke="currentColor" stroke-width="1.35"/><path fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round" d="m4.7 6 2.2 2-2.2 2M8.3 10.3h3"/>',
  // SQL / CSV cylinder
  data: '<ellipse cx="8" cy="4.2" rx="4.8" ry="1.8" fill="none" stroke="currentColor" stroke-width="1.35"/><path fill="none" stroke="currentColor" stroke-width="1.35" d="M3.2 4.2v7.6c0 1 2.1 1.8 4.8 1.8s4.8-.8 4.8-1.8V4.2M3.2 8c0 1 2.1 1.8 4.8 1.8s4.8-.8 4.8-1.8"/>',
  // Image frame
  image:
    '<rect x="2" y="2.5" width="12" height="11" rx="1.8" fill="none" stroke="currentColor" stroke-width="1.35"/><circle cx="5.8" cy="6.1" r="1.1" fill="currentColor"/><path fill="none" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" d="m2.5 11.4 3.4-3 2.5 2.2 1.8-1.6 3.3 2.7"/>',
  // Generic document
  file: '<path fill="none" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" d="M4.2 2h5.1l3.5 3.5V14H4.2V2Zm5 0v3.5h3.6"/>'
}

export function fileIconMarkup(kind: FileIconKind): string {
  return `<span class="md-file-icon" data-file-kind="${kind}" aria-hidden="true"><svg class="md-file-svg" viewBox="0 0 16 16" width="14" height="14" focusable="false">${FILE_ICON_PATHS[kind]}</svg></span>`
}
