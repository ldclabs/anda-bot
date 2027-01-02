/**
 * Conversation quote extraction, draft state helpers, and Markdown prompt
 * composition for quoting selected message passages into the chat composer.
 */

export interface ComposerQuote {
  id: string
  text: string
}

export type QuoteRequestMode = 'quote' | 'side'

export interface ComposerQuoteRequest {
  id: string
  text: string
  mode?: QuoteRequestMode
}

export interface SelectionQuoteMatch {
  text: string
  rect: DOMRect
  endRect: DOMRect
  container: HTMLElement
}

export function createQuoteRequest(
  text: string,
  mode: QuoteRequestMode = 'quote'
): ComposerQuoteRequest {
  return {
    id: globalThis.crypto?.randomUUID?.() || `${Date.now()}-${Math.random().toString(36).slice(2)}`,
    text,
    mode
  }
}

export function normalizeQuoteText(raw: string): string {
  return raw
    .replace(/\r\n?/g, '\n')
    .replace(/[ \t]+\n/g, '\n')
    .replace(/\n{3,}/g, '\n\n')
    .trim()
}

/** Single-line text for compact quote chips (CSS handles visual ellipsis). */
export function quoteSingleLineText(text: string): string {
  return text.replace(/\s+/g, ' ').trim()
}

const BLOCK_TAGS = new Set([
  'ADDRESS',
  'ARTICLE',
  'ASIDE',
  'BLOCKQUOTE',
  'DD',
  'DIV',
  'DL',
  'DT',
  'FIGCAPTION',
  'FIGURE',
  'FOOTER',
  'H1',
  'H2',
  'H3',
  'H4',
  'H5',
  'H6',
  'HEADER',
  'HR',
  'LI',
  'MAIN',
  'NAV',
  'OL',
  'P',
  'PRE',
  'SECTION',
  'TABLE',
  'TR',
  'UL'
])

function extractTextFromNode(node: Node, parts: string[]): void {
  if (node.nodeType === 3) {
    parts.push(node.nodeValue || '')
    return
  }
  if (node.nodeType !== 1 && node.nodeType !== 11) {
    return
  }

  if (node.nodeType === 1) {
    const el = node as Element
    if (
      el.classList.contains('md-code-copy') ||
      el.classList.contains('md-file-icon') ||
      el.classList.contains('md-prompt-chip-icon') ||
      el.classList.contains('md-quote-icon') ||
      el.classList.contains('chat-message-meta')
    ) {
      return
    }
    if (el.classList.contains('md-quote-body') && el.hasAttribute('hidden')) {
      return
    }
    if (el.classList.contains('md-prompt-chip')) {
      const kind = el.getAttribute('data-prompt-kind')
      const name = el.getAttribute('data-prompt-name')
      if (kind === 'skill' && name) {
        parts.push(`$${name}`)
        return
      }
    }
    if (el.classList.contains('md-quote-chip')) {
      const full = el.getAttribute('data-quote-text')
      if (full) {
        if (parts.length > 0 && !parts.at(-1)?.endsWith('\n')) parts.push('\n')
        parts.push(full)
        parts.push('\n')
        return
      }
    }
    if (el.tagName === 'BR') {
      parts.push('\n')
      return
    }
    if (el.classList.contains('katex')) {
      const tex = el.querySelector('annotation[encoding="application/x-tex"]')?.textContent?.trim()
      if (tex) {
        const display = el.classList.contains('katex-display') || Boolean(el.closest('.katex-block'))
        parts.push(display ? `$$${tex}$$` : `$${tex}$`)
        return
      }
      // Fallback: avoid double text from katex-mathml + katex-html.
      const visual = el.querySelector('.katex-html')
      if (visual) {
        parts.push(visual.textContent || '')
        return
      }
    }
    if (el.classList.contains('katex-mathml')) {
      return
    }
    if (el.tagName === 'TD' || el.tagName === 'TH') {
      if (el.previousElementSibling) parts.push('\t')
    }
    if (BLOCK_TAGS.has(el.tagName) && parts.length > 0 && !parts.at(-1)?.endsWith('\n')) {
      parts.push('\n')
    }
  }

  for (const child of Array.from(node.childNodes)) {
    extractTextFromNode(child, parts)
  }

  if (node.nodeType === 1) {
    const el = node as Element
    if (BLOCK_TAGS.has(el.tagName) && parts.length > 0 && !parts.at(-1)?.endsWith('\n')) {
      parts.push('\n')
    }
  }
}

export function extractFragmentText(fragment: DocumentFragment): string {
  const parts: string[] = []
  extractTextFromNode(fragment, parts)
  return normalizeQuoteText(parts.join(''))
}

function elementOf(node: Node | null): Element | null {
  if (!node) return null
  return node.nodeType === 1 ? (node as Element) : node.parentElement
}

function isEditableOrChrome(el: Element | null): boolean {
  if (!el) return false
  return Boolean(
    el.closest('input, textarea, select, [contenteditable="true"], .chat-selection-toolbar')
  )
}

/**
 * Reads the user's current text selection if it sits inside rendered Markdown
 * within one of the given chat containers.
 */
export function extractSelectionQuote(
  selection: Selection | null,
  containers: readonly (HTMLElement | null | undefined)[]
): SelectionQuoteMatch | null {
  if (!selection || selection.isCollapsed || selection.rangeCount === 0) {
    return null
  }
  const range = selection.getRangeAt(0)
  const startEl = elementOf(range.startContainer)
  const endEl = elementOf(range.endContainer)
  const commonEl = elementOf(range.commonAncestorContainer)
  if (!startEl || !endEl || isEditableOrChrome(startEl) || isEditableOrChrome(endEl)) {
    return null
  }

  const container = containers.find(
    (candidate): candidate is HTMLElement =>
      Boolean(candidate && candidate.contains(startEl) && candidate.contains(endEl))
  )
  if (!container) {
    return null
  }

  const touchesMarkdown =
    Boolean(startEl.closest('.md-content')) ||
    Boolean(endEl.closest('.md-content')) ||
    Boolean(commonEl?.querySelector?.('.md-content'))
  if (!touchesMarkdown) {
    return null
  }

  const text = extractFragmentText(range.cloneContents()) || normalizeQuoteText(selection.toString())
  if (!text) {
    return null
  }

  const rects = Array.from(range.getClientRects()).filter((r) => r.width > 0 || r.height > 0)
  const rect = range.getBoundingClientRect()
  if (rects.length === 0 && rect.width === 0 && rect.height === 0) {
    return null
  }
  const endRect = rects.at(-1) ?? rect
  return { text, rect, endRect, container }
}

/** Formats a single quote string as a Markdown blockquote (preserving blank lines inside). */
export function formatMarkdownBlockquote(quote: string): string {
  const normalized = normalizeQuoteText(quote)
  if (!normalized) return ''
  return normalized
    .split('\n')
    .map((line) => (line.length > 0 ? `> ${line}` : '>'))
    .join('\n')
}

const PREFIX_COMMANDS = new Set(['new', 'clear', 'side', 'btw', 'goal', 'steer'])

/**
 * Splits a leading slash/skill command prefix that must stay at the very start
 * of the submitted prompt (so the daemon still recognizes `/side`, `/new`,
 * `/goal`, `/steer`, `/skill <name>`, or `$<skill>`).
 */
function splitLeadingCommand(trimmed: string): { prefix: string; rest: string } | null {
  if (trimmed.startsWith('$')) {
    const match = /^(\$[^\s]+)(?:\s+([\s\S]*))?$/.exec(trimmed)
    if (!match) return null
    return { prefix: match[1]!, rest: (match[2] || '').trim() }
  }
  if (!trimmed.startsWith('/')) {
    return null
  }
  const match = /^(\/[^\s]+)(?:\s+([\s\S]*))?$/.exec(trimmed)
  if (!match) return null
  const token = match[1]!
  const name = token.slice(1).toLowerCase()
  const rest = (match[2] || '').trim()
  if (PREFIX_COMMANDS.has(name)) {
    return { prefix: token, rest }
  }
  if (name === 'skill' && rest) {
    const skillMatch = /^([^\s]+)(?:\s+([\s\S]*))?$/.exec(rest)
    if (skillMatch) {
      return { prefix: `${token} ${skillMatch[1]!}`, rest: (skillMatch[2] || '').trim() }
    }
  }
  return null
}

/**
 * Combines composer quotes and typed text into the submitted Markdown prompt.
 * Quotes render as clean Markdown blockquotes and survive history reloads,
 * Markdown export, and daemon command parsing.
 */
export function formatQuotedPrompt(text: string, quotes: readonly { text: string }[]): string {
  const trimmedText = text.trim()
  const blocks = quotes.map((item) => formatMarkdownBlockquote(item.text)).filter(Boolean)
  if (blocks.length === 0) {
    return trimmedText
  }
  const quotedBody = blocks.join('\n\n')
  if (!trimmedText) {
    return quotedBody
  }

  const command = splitLeadingCommand(trimmedText)
  if (command) {
    return command.rest
      ? `${command.prefix}\n${quotedBody}\n\n${command.rest}`
      : `${command.prefix}\n${quotedBody}`
  }

  return `${quotedBody}\n\n${trimmedText}`
}

/** Adds a quote request into the composer's current draft (deduplicating identical quotes). */
export function applyQuoteToDraft(
  quotes: readonly ComposerQuote[],
  text: string,
  request: ComposerQuoteRequest
): { quotes: ComposerQuote[]; text: string; added: boolean } {
  const normalized = normalizeQuoteText(request.text)
  if (!normalized) {
    return { quotes: [...quotes], text, added: false }
  }

  const alreadyQuoted = quotes.some((item) => item.text === normalized)
  const nextQuotes = alreadyQuoted
    ? [...quotes]
    : [...quotes, { id: request.id, text: normalized }]

  let nextText = text
  if (request.mode === 'side') {
    const trimmed = text.trimStart()
    if (!/^\/(?:side|btw)(?:\s|$)/i.test(trimmed)) {
      nextText = trimmed ? `/side ${trimmed}` : '/side '
    }
  }

  return { quotes: nextQuotes, text: nextText, added: !alreadyQuoted }
}
