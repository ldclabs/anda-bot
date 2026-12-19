/**
 * Pure helpers for composer message queueing while an agent turn is running.
 *
 * Queued messages stay client-side so the user can edit, remove, or escalate
 * any item to `/steer` before it is dispatched when the active turn finishes.
 */

import { formatQuotedPrompt, quoteSingleLineText, type ComposerQuote } from '$lib/anda/chat/quotes'
import { parsePromptCommand } from '$lib/anda/client/commands'
import type { ChatAttachment } from '$lib/anda/client/types'

export interface QueuedMessageDraft {
  text: string
  attachments: ChatAttachment[]
  quotes?: ComposerQuote[]
}

export interface QueuedMessage {
  id: string
  text: string
  attachments: ChatAttachment[]
  quotes: ComposerQuote[]
  createdAt: number
}

export interface QueueDrainState {
  status: string
  working: boolean
  sending: boolean
  syncing: boolean
  hasPendingActions: boolean
  paused: boolean
  queueLength: number
}

const NON_DRAINABLE_STATUSES = new Set([
  'working',
  'submitted',
  'sending',
  'syncing',
  'connecting',
  'reconnecting',
  'failed',
  'cancelled'
])

export function createQueuedMessage(draft: QueuedMessageDraft): QueuedMessage {
  return {
    id: globalThis.crypto?.randomUUID?.() || `${Date.now()}-${Math.random().toString(36).slice(2)}`,
    text: draft.text,
    attachments: [...draft.attachments],
    quotes: [...(draft.quotes || [])],
    createdAt: Date.now()
  }
}

/**
 * Returns true when submitting `composedText` during an active run should
 * enter the client-side queue instead of dispatching immediately.
 *
 * Immediate control, steering, and side-question commands always bypass the
 * queue so `/stop`, `/cancel`, `/new`, `/steer`, and `/side` stay responsive.
 */
export function shouldQueuePrompt(composedText: string, working: boolean): boolean {
  if (!working) return false
  const command = parsePromptCommand(composedText)
  if (
    command?.kind === 'new' ||
    command?.kind === 'side' ||
    command?.kind === 'steer' ||
    command?.kind === 'stop' ||
    command?.kind === 'cancel'
  ) {
    return false
  }
  return true
}

/** Formats a queued message as a normal follow-up prompt (with Markdown quotes). */
export function formatQueuedMessagePrompt(item: Pick<QueuedMessage, 'text' | 'quotes'>): string {
  return formatQuotedPrompt(item.text, item.quotes)
}

/**
 * Formats a queued message for immediate mid-turn `/steer` delivery.
 * Returns an empty string when there is no text/quote content (the daemon
 * rejects a bare `/steer` with no prompt body).
 */
export function formatSteerQueuedMessage(item: Pick<QueuedMessage, 'text' | 'quotes'>): string {
  const composed = formatQuotedPrompt(item.text, item.quotes).trim()
  if (!composed) return ''
  if (parsePromptCommand(composed)?.kind === 'steer') {
    return composed
  }
  return `/steer ${composed}`
}

export function canSteerQueuedMessage(item: Pick<QueuedMessage, 'text' | 'quotes'>): boolean {
  return Boolean(formatSteerQueuedMessage(item))
}

/** Single-line summary shown in the queued message tray. */
export function queuedMessagePreview(
  item: Pick<QueuedMessage, 'text' | 'attachments' | 'quotes'>
): string {
  const firstLine = item.text
    .split(/\r?\n/)
    .map((line) => line.replace(/\s+/g, ' ').trim())
    .find(Boolean)
  if (firstLine) return firstLine

  const firstQuote = item.quotes
    .map((quote) => quoteSingleLineText(quote.text))
    .find(Boolean)
  if (firstQuote) return firstQuote

  if (item.attachments.length === 1) return item.attachments[0]!.name
  if (item.attachments.length > 1) {
    return `${item.attachments[0]!.name} (+${item.attachments.length - 1})`
  }
  return ''
}

/**
 * Returns true when a conversation has cleanly finished its active turn and
 * should automatically dispatch the head of its pending queue.
 */
export function canAutoDrainQueue(state: QueueDrainState): boolean {
  if (state.queueLength <= 0) return false
  if (state.paused || state.working || state.sending || state.syncing || state.hasPendingActions) {
    return false
  }
  return !NON_DRAINABLE_STATUSES.has(state.status)
}
