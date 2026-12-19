import { describe, expect, it, vi } from 'vitest'
import {
  canAutoDrainQueue,
  canSteerQueuedMessage,
  createQueuedMessage,
  formatQueuedMessagePrompt,
  formatSteerQueuedMessage,
  queuedMessagePreview,
  shouldQueuePrompt
} from '$lib/anda/composer/message-queue'
import { MessageQueueStore } from '$lib/anda/composer/message-queue.svelte'
import type { ChatAttachment } from '$lib/anda/client/types'

function attachment(name: string): ChatAttachment {
  return {
    id: `att-${name}`,
    name,
    type: 'text/plain',
    size: 12,
    resource: {
      _id: 0,
      tags: [],
      name,
      mime_type: 'text/plain'
    }
  }
}

describe('shouldQueuePrompt', () => {
  it('queues regular prompts and turn-starting commands while working', () => {
    expect(shouldQueuePrompt('Follow up on tests', true)).toBe(true)
    expect(shouldQueuePrompt('', true)).toBe(true)
    expect(shouldQueuePrompt('/goal ship the release', true)).toBe(true)
    expect(shouldQueuePrompt('/loop watch build', true)).toBe(true)
    expect(shouldQueuePrompt('$review check diff', true)).toBe(true)
  })

  it('does not queue when idle', () => {
    expect(shouldQueuePrompt('Hello', false)).toBe(false)
    expect(shouldQueuePrompt('/goal ship it', false)).toBe(false)
  })

  it('bypasses the queue for immediate control, steer, and side commands', () => {
    expect(shouldQueuePrompt('/stop', true)).toBe(false)
    expect(shouldQueuePrompt('/cancel', true)).toBe(false)
    expect(shouldQueuePrompt('/new start fresh', true)).toBe(false)
    expect(shouldQueuePrompt('/clear', true)).toBe(false)
    expect(shouldQueuePrompt('/steer focus on tests', true)).toBe(false)
    expect(shouldQueuePrompt('/side what is this error?', true)).toBe(false)
    expect(shouldQueuePrompt('/btw quick check', true)).toBe(false)
  })
})

describe('queued message formatting and preview', () => {
  it('formats normal and steer prompts while preserving quotes', () => {
    const item = createQueuedMessage({
      text: 'Update the parser',
      attachments: [],
      quotes: [{ id: 'q1', text: 'line 42 failed' }]
    })

    expect(formatQueuedMessagePrompt(item)).toBe('> line 42 failed\n\nUpdate the parser')
    expect(formatSteerQueuedMessage(item)).toBe('/steer > line 42 failed\n\nUpdate the parser')
    expect(canSteerQueuedMessage(item)).toBe(true)
  })

  it('does not double-prefix an existing /steer prompt', () => {
    expect(formatSteerQueuedMessage({ text: '/steer keep it minimal', quotes: [] })).toBe(
      '/steer keep it minimal'
    )
  })

  it('disallows steering an attachment-only item with no prompt text', () => {
    const item = createQueuedMessage({
      text: '   ',
      attachments: [attachment('screenshot.png')],
      quotes: []
    })
    expect(formatSteerQueuedMessage(item)).toBe('')
    expect(canSteerQueuedMessage(item)).toBe(false)
    expect(queuedMessagePreview(item)).toBe('screenshot.png')
  })

  it('builds single-line previews across text, quotes, and multiple attachments', () => {
    expect(
      queuedMessagePreview({
        text: '\n  First   line\nSecond line',
        attachments: [],
        quotes: []
      })
    ).toBe('First line')

    expect(
      queuedMessagePreview({
        text: '',
        attachments: [],
        quotes: [{ id: 'q1', text: 'Quoted\npassage' }]
      })
    ).toBe('Quoted passage')

    expect(
      queuedMessagePreview({
        text: '',
        attachments: [attachment('a.png'), attachment('b.png'), attachment('c.png')],
        quotes: []
      })
    ).toBe('a.png (+2)')
  })
})

describe('canAutoDrainQueue', () => {
  const readyState = {
    status: 'completed',
    working: false,
    sending: false,
    syncing: false,
    hasPendingActions: false,
    paused: false,
    queueLength: 1
  }

  it('drains only when settled, unpaused, and unblocked', () => {
    expect(canAutoDrainQueue(readyState)).toBe(true)
    expect(canAutoDrainQueue({ ...readyState, status: 'idle' })).toBe(true)
    expect(canAutoDrainQueue({ ...readyState, status: 'ready' })).toBe(true)
  })

  it('blocks drain when working, paused, pending actions, or failed/cancelled', () => {
    expect(canAutoDrainQueue({ ...readyState, queueLength: 0 })).toBe(false)
    expect(canAutoDrainQueue({ ...readyState, working: true })).toBe(false)
    expect(canAutoDrainQueue({ ...readyState, sending: true })).toBe(false)
    expect(canAutoDrainQueue({ ...readyState, syncing: true })).toBe(false)
    expect(canAutoDrainQueue({ ...readyState, hasPendingActions: true })).toBe(false)
    expect(canAutoDrainQueue({ ...readyState, paused: true })).toBe(false)
    expect(canAutoDrainQueue({ ...readyState, status: 'failed' })).toBe(false)
    expect(canAutoDrainQueue({ ...readyState, status: 'cancelled' })).toBe(false)
    expect(canAutoDrainQueue({ ...readyState, status: 'working' })).toBe(false)
  })
})

describe('MessageQueueStore', () => {
  it('queues, removes, pauses, and clears per source independently', () => {
    const store = new MessageQueueStore()
    const a1 = store.enqueue('chat:a', { text: 'First', attachments: [] })
    const a2 = store.enqueue('chat:a', { text: 'Second', attachments: [] })
    store.enqueue('chat:b', { text: 'Other', attachments: [] })

    expect(store.items('chat:a').map((m) => m.text)).toEqual(['First', 'Second'])
    expect(store.items('chat:b').map((m) => m.text)).toEqual(['Other'])

    store.pause('chat:a')
    expect(store.isPaused('chat:a')).toBe(true)
    expect(store.isPaused('chat:b')).toBe(false)

    expect(store.remove('chat:a', a1.id)?.id).toBe(a1.id)
    expect(store.isPaused('chat:a')).toBe(true)
    expect(store.remove('chat:a', a2.id)?.id).toBe(a2.id)
    // Clearing the last item resets the paused flag.
    expect(store.isPaused('chat:a')).toBe(false)
    expect(store.items('chat:a')).toEqual([])
    expect(store.items('chat:b')).toHaveLength(1)
  })

  it('drains FIFO and restores + pauses on delivery failure', async () => {
    const store = new MessageQueueStore()
    store.enqueue('chat:a', { text: 'One', attachments: [] })
    store.enqueue('chat:a', { text: 'Two', attachments: [] })

    const sent: string[] = []
    const ok = await store.drain('chat:a', async (item) => {
      sent.push(item.text)
    })
    expect(ok).toBe(true)
    expect(sent).toEqual(['One'])
    expect(store.items('chat:a').map((m) => m.text)).toEqual(['Two'])

    const failingSend = vi.fn().mockRejectedValue(new Error('network down'))
    const failed = await store.drain('chat:a', failingSend)
    expect(failed).toBe(false)
    expect(store.items('chat:a').map((m) => m.text)).toEqual(['Two'])
    expect(store.isPaused('chat:a')).toBe(true)
  })
})
