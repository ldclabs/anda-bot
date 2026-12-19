/**
 * Reactive per-conversation pending message queue shared by Anda Desktop and
 * the Chrome side panel. Keeping queued items keyed by conversation source
 * preserves them across chat switches and lets background chats auto-drain.
 */

import { SvelteMap } from 'svelte/reactivity'
import {
  createQueuedMessage,
  type QueuedMessage,
  type QueuedMessageDraft
} from '$lib/anda/composer/message-queue'

const EMPTY_QUEUE: QueuedMessage[] = []

export class MessageQueueStore {
  #queues = new SvelteMap<string, QueuedMessage[]>()
  #paused = new SvelteMap<string, boolean>()
  #draining = new Set<string>()

  items(source: string): QueuedMessage[] {
    if (!source) return EMPTY_QUEUE
    return this.#queues.get(source) ?? EMPTY_QUEUE
  }

  sources(): string[] {
    return [...this.#queues.keys()]
  }

  isPaused(source: string): boolean {
    return Boolean(source && this.#paused.get(source))
  }

  isDraining(source: string): boolean {
    return this.#draining.has(source)
  }

  enqueue(source: string, draft: QueuedMessageDraft): QueuedMessage {
    const item = createQueuedMessage(draft)
    const existing = this.#queues.get(source) ?? []
    this.#queues.set(source, [...existing, item])
    return item
  }

  prepend(source: string, item: QueuedMessage): void {
    const existing = this.#queues.get(source) ?? []
    this.#queues.set(source, [item, ...existing])
  }

  remove(source: string, id: string): QueuedMessage | undefined {
    const existing = this.#queues.get(source)
    if (!existing?.length) return undefined
    const index = existing.findIndex((item) => item.id === id)
    if (index === -1) return undefined
    const [removed] = existing.slice(index, index + 1)
    const next = [...existing.slice(0, index), ...existing.slice(index + 1)]
    if (next.length === 0) {
      this.#queues.delete(source)
      this.#paused.delete(source)
    } else {
      this.#queues.set(source, next)
    }
    return removed
  }

  shift(source: string): QueuedMessage | undefined {
    const existing = this.#queues.get(source)
    if (!existing?.length) return undefined
    const [head, ...rest] = existing
    if (rest.length === 0) {
      this.#queues.delete(source)
      this.#paused.delete(source)
    } else {
      this.#queues.set(source, rest)
    }
    return head
  }

  clear(source: string): void {
    this.#queues.delete(source)
    this.#paused.delete(source)
  }

  pause(source: string): void {
    if (source && (this.#queues.get(source)?.length ?? 0) > 0) {
      this.#paused.set(source, true)
    }
  }

  resume(source: string): void {
    if (source) {
      this.#paused.delete(source)
    }
  }

  /**
   * Dispatches the head item of `source` once, guarding against concurrent
   * drains. If delivery fails, the item is restored to the front and auto-drain
   * is paused to avoid tight retry loops.
   */
  async drain(
    source: string,
    send: (item: QueuedMessage) => Promise<void>
  ): Promise<boolean> {
    if (!source || this.#draining.has(source)) return false
    const item = this.shift(source)
    if (!item) return false
    this.#draining.add(source)
    try {
      await send(item)
      return true
    } catch {
      this.prepend(source, item)
      this.pause(source)
      return false
    } finally {
      this.#draining.delete(source)
    }
  }
}
