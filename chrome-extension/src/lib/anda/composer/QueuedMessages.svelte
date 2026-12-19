<script lang="ts">
  import { getMessage } from '$lib/i18n'
  import { prefersReducedMotion } from '$lib/anda/chat/entrance'
  import {
    canSteerQueuedMessage,
    formatQueuedMessagePrompt,
    queuedMessagePreview,
    type QueuedMessage
  } from '$lib/anda/composer/message-queue'
  import {
    ArrowUp,
    CornerDownRight,
    ListOrdered,
    Paperclip,
    Pencil,
    X,
    Zap
  } from '@lucide/svelte'
  import { flip } from 'svelte/animate'
  import { backOut } from 'svelte/easing'
  import { scale, slide } from 'svelte/transition'

  let {
    items,
    working = false,
    paused = false,
    disabled = false,
    onEdit,
    onRemove,
    onSteer,
    onClear
  }: {
    items: QueuedMessage[]
    working?: boolean
    paused?: boolean
    disabled?: boolean
    onEdit?: (item: QueuedMessage) => void
    onRemove?: (id: string) => void
    onSteer?: (item: QueuedMessage) => Promise<void> | void
    onClear?: () => void
  } = $props()

  const still = prefersReducedMotion()
  const tray = { duration: still ? 0 : 180 }
  const rowIn = { start: 0.96, duration: still ? 0 : 220, easing: backOut }
  const rowOut = { start: 0.96, duration: still ? 0 : 140 }
  const reflow = { duration: still ? 0 : 180 }
</script>

{#if items.length}
  <div
    class="queued-tray"
    role="region"
    aria-label={getMessage('queuedMessagesLabel', String(items.length))}
    transition:slide={tray}
  >
    <div class="queued-header">
      <span class="queued-title">
        <ListOrdered class="size-3.5 shrink-0" aria-hidden="true" />
        <span>{getMessage('queuedMessagesLabel', String(items.length))}</span>
        {#if paused}
          <span class="queued-paused">{getMessage('queuedMessagesPaused')}</span>
        {/if}
      </span>
      {#if items.length > 1 && onClear}
        <button
          type="button"
          class="queued-clear"
          {disabled}
          onclick={() => onClear?.()}
        >
          {getMessage('clearQueuedMessages')}
        </button>
      {/if}
    </div>
    <ul class="queued-list">
      {#each items as item (item.id)}
        {@const preview = queuedMessagePreview(item)}
        {@const fullPrompt = formatQueuedMessagePrompt(item)}
        {@const steerAllowed = working ? canSteerQueuedMessage(item) : true}
        {@const primaryLabel = working
          ? getMessage('steerQueuedMessage')
          : getMessage('sendQueuedMessageNow')}
        <li class="queued-row" animate:flip={reflow} in:scale={rowIn} out:scale={rowOut}>
          <CornerDownRight class="queued-row-arrow size-3.5 shrink-0" aria-hidden="true" />
          <span class="queued-row-body" title={fullPrompt || preview}>
            <span class="queued-row-text" dir="auto">{preview}</span>
            {#if item.quotes.length}
              <span class="queued-row-meta" aria-hidden="true">“{item.quotes.length}</span>
            {/if}
            {#if item.attachments.length}
              <span class="queued-row-meta" aria-hidden="true">
                <Paperclip class="size-2.5" />{item.attachments.length}
              </span>
            {/if}
          </span>
          <span class="queued-row-actions">
            {#if onSteer}
              <button
                type="button"
                class="queued-action queued-action-steer"
                disabled={disabled || !steerAllowed}
                aria-label={primaryLabel}
                title={primaryLabel}
                onclick={() => void onSteer?.(item)}
              >
                {#if working}
                  <Zap class="size-3.5" />
                {:else}
                  <ArrowUp class="size-3.5" />
                {/if}
              </button>
            {/if}
            {#if onEdit}
              <button
                type="button"
                class="queued-action"
                {disabled}
                aria-label={getMessage('editQueuedMessage')}
                title={getMessage('editQueuedMessage')}
                onclick={() => onEdit?.(item)}
              >
                <Pencil class="size-3.5" />
              </button>
            {/if}
            {#if onRemove}
              <button
                type="button"
                class="queued-action queued-action-remove"
                aria-label={getMessage('removeQueuedMessage')}
                title={getMessage('removeQueuedMessage')}
                onclick={() => onRemove?.(item.id)}
              >
                <X class="size-3.5" />
              </button>
            {/if}
          </span>
        </li>
      {/each}
    </ul>
  </div>
{/if}

<style>
  .queued-tray {
    display: flex;
    flex-direction: column;
    gap: 0.25rem;
    min-width: 0;
    margin-bottom: 0.375rem;
    border: 1px solid var(--message-border, #e6e6e6);
    border-radius: 0.875rem;
    background: color-mix(in srgb, var(--message-surface, #f7f7f7) 85%, var(--message-bg, #ffffff));
    padding: 0.375rem 0.5rem;
    color: var(--message-text, #171717);
  }

  .queued-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 0.5rem;
    padding: 0 0.25rem;
  }

  .queued-title {
    display: inline-flex;
    align-items: center;
    gap: 0.375rem;
    min-width: 0;
    color: var(--message-muted, #737373);
    font-size: 0.72rem;
    font-weight: 550;
  }

  .queued-paused {
    display: inline-flex;
    align-items: center;
    border-radius: 999px;
    background: color-mix(in srgb, #f59e0b 14%, transparent);
    padding: 0.0625rem 0.4rem;
    color: #b45309;
    font-size: 0.67rem;
    font-weight: 600;
  }

  :global(.dark) .queued-paused {
    background: color-mix(in srgb, #f59e0b 20%, transparent);
    color: #fbbf24;
  }

  .queued-clear {
    border: 0;
    border-radius: 0.375rem;
    background: transparent;
    padding: 0.125rem 0.375rem;
    color: var(--message-muted, #737373);
    font-size: 0.7rem;
    transition:
      background-color 120ms ease-out,
      color 120ms ease-out;
  }

  .queued-clear:hover:not(:disabled),
  .queued-clear:focus-visible {
    background: var(--message-surface-hover, #eeeeee);
    color: var(--message-text, #171717);
    outline: none;
  }

  .queued-list {
    display: flex;
    flex-direction: column;
    gap: 0.125rem;
    max-height: 9rem;
    margin: 0;
    padding: 0;
    overflow-y: auto;
    list-style: none;
    scrollbar-width: thin;
  }

  .queued-row {
    display: flex;
    align-items: center;
    gap: 0.375rem;
    min-width: 0;
    border-radius: 0.5rem;
    padding: 0.25rem 0.25rem 0.25rem 0.35rem;
    transition: background-color 120ms ease-out;
  }

  .queued-row:hover,
  .queued-row:focus-within {
    background: color-mix(in srgb, var(--message-surface-hover, #eeeeee) 70%, transparent);
  }

  .queued-row :global(.queued-row-arrow) {
    color: var(--message-muted-soft, #a0a0a0);
  }

  .queued-row-body {
    display: flex;
    align-items: center;
    gap: 0.375rem;
    flex: 1;
    min-width: 0;
  }

  .queued-row-text {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-size: 0.8125rem;
    line-height: 1.35;
  }

  .queued-row-meta {
    display: inline-flex;
    align-items: center;
    gap: 0.125rem;
    flex-shrink: 0;
    border-radius: 999px;
    background: var(--message-surface-hover, #eeeeee);
    padding: 0.0625rem 0.35rem;
    color: var(--message-muted, #737373);
    font-size: 0.67rem;
    font-weight: 550;
  }

  .queued-row-actions {
    display: inline-flex;
    align-items: center;
    gap: 0.125rem;
    flex-shrink: 0;
    opacity: 0.72;
    transition: opacity 120ms ease-out;
  }

  .queued-row:hover .queued-row-actions,
  .queued-row:focus-within .queued-row-actions {
    opacity: 1;
  }

  .queued-action {
    display: inline-grid;
    place-items: center;
    width: 1.5rem;
    height: 1.5rem;
    border: 0;
    border-radius: 0.375rem;
    background: transparent;
    color: var(--message-muted, #737373);
    transition:
      background-color 120ms ease-out,
      color 120ms ease-out;
  }

  .queued-action:hover:not(:disabled),
  .queued-action:focus-visible {
    background: var(--message-surface-hover, #eeeeee);
    color: var(--message-text, #171717);
    outline: none;
  }

  .queued-action-steer:hover:not(:disabled),
  .queued-action-steer:focus-visible {
    color: color-mix(in srgb, var(--chat-accent, #10b981) 80%, var(--message-text, #171717));
  }

  .queued-action:disabled {
    opacity: 0.35;
    cursor: not-allowed;
  }
</style>
