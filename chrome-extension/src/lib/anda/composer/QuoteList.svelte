<script lang="ts">
  import { getMessage } from '$lib/i18n'
  import { quoteSingleLineText, type ComposerQuote } from '$lib/anda/chat/quotes'
  import { prefersReducedMotion } from '$lib/anda/chat/entrance'
  import { X } from '@lucide/svelte'
  import { flip } from 'svelte/animate'
  import { backOut } from 'svelte/easing'
  import { scale, slide } from 'svelte/transition'

  let {
    quotes,
    onRemove
  }: {
    quotes: ComposerQuote[]
    onRemove: (id: string) => void
  } = $props()

  let expandedIds = $state(new Set<string>())

  const still = prefersReducedMotion()
  const tray = { duration: still ? 0 : 180 }
  const chipIn = { start: 0.92, duration: still ? 0 : 240, easing: backOut }
  const chipOut = { start: 0.92, duration: still ? 0 : 140 }
  const reflow = { duration: still ? 0 : 200 }

  function toggleExpanded(id: string) {
    const next = new Set(expandedIds)
    if (next.has(id)) next.delete(id)
    else next.add(id)
    expandedIds = next
  }

  function remove(id: string) {
    if (expandedIds.has(id)) {
      const next = new Set(expandedIds)
      next.delete(id)
      expandedIds = next
    }
    onRemove(id)
  }
</script>

{#if quotes.length}
  <div class="quote-tray" aria-label={getMessage('quotedMessagesLabel')} transition:slide={tray}>
    {#each quotes as quote (quote.id)}
      {@const expanded = expandedIds.has(quote.id)}
      {@const preview = quoteSingleLineText(quote.text)}
      <div
        class="quote-chip"
        class:quote-chip-expanded={expanded}
        animate:flip={reflow}
        in:scale={chipIn}
        out:scale={chipOut}
      >
        <button
          type="button"
          class="quote-chip-main"
          aria-expanded={expanded}
          aria-label={`${expanded ? getMessage('collapseQuote') : getMessage('expandQuote')}: ${preview}`}
          title={quote.text}
          onclick={() => toggleExpanded(quote.id)}
        >
          <svg
            class="quote-chip-glyph"
            viewBox="0 0 16 16"
            width="13"
            height="13"
            aria-hidden="true"
            focusable="false"
          >
            <path
              fill="currentColor"
              d="M6.8 3.2c-2.6 1-4.1 3-4.1 5.7 0 2 1.2 3.4 2.9 3.4 1.5 0 2.6-1.1 2.6-2.6 0-1.4-1-2.4-2.3-2.4-.3 0-.6.1-.8.2.2-1.4 1.1-2.5 2.4-3.1l-.7-1.2Zm6.4 0c-2.6 1-4.1 3-4.1 5.7 0 2 1.2 3.4 2.9 3.4 1.5 0 2.6-1.1 2.6-2.6 0-1.4-1-2.4-2.3-2.4-.3 0-.6.1-.8.2.2-1.4 1.1-2.5 2.4-3.1l-.7-1.2Z"
            />
          </svg>
          <span class="quote-chip-text" dir="auto">{expanded ? quote.text : preview}</span>
        </button>
        <button
          type="button"
          class="quote-chip-remove"
          aria-label={getMessage('removeQuote')}
          title={getMessage('removeQuote')}
          onclick={() => remove(quote.id)}
        >
          <X class="size-3" />
        </button>
      </div>
    {/each}
  </div>
{/if}

<style>
  .quote-tray {
    display: flex;
    flex-direction: column;
    gap: 0.25rem;
    min-width: 0;
    padding: 0.125rem 0.25rem 0.125rem;
  }

  .quote-chip {
    --quote-accent: #1d4ed8;
    display: flex;
    align-items: flex-start;
    gap: 0.25rem;
    min-width: 0;
    max-width: 100%;
    border: 1px solid color-mix(in srgb, var(--quote-accent) 16%, transparent);
    border-radius: 0.5rem;
    background: color-mix(in srgb, var(--quote-accent) 6.5%, var(--message-bg, #ffffff));
    padding: 0.2rem 0.25rem 0.2rem 0.45rem;
  }

  .quote-chip-main {
    display: flex;
    align-items: flex-start;
    gap: 0.375rem;
    flex: 1;
    min-width: 0;
    border: 0;
    border-radius: 0.375rem;
    background: transparent;
    padding: 0.125rem 0.125rem;
    color: var(--quote-accent);
    text-align: start;
    font-size: 0.8125rem;
    font-weight: 500;
    line-height: 1.35;
  }

  .quote-chip-main:focus-visible,
  .quote-chip-remove:focus-visible {
    outline: 2px solid var(--quote-accent);
    outline-offset: 1px;
  }

  .quote-chip-glyph {
    flex-shrink: 0;
    margin-top: 0.18rem;
    opacity: 0.88;
  }

  .quote-chip-text {
    display: block;
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .quote-chip-expanded .quote-chip-text {
    max-height: 7.5rem;
    overflow-x: hidden;
    overflow-y: auto;
    text-overflow: clip;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    font-weight: 450;
  }

  .quote-chip-remove {
    display: inline-grid;
    place-items: center;
    flex-shrink: 0;
    min-inline-size: 22px;
    min-block-size: 22px;
    margin-top: 0.05rem;
    border: 0;
    border-radius: 0.3125rem;
    background: transparent;
    color: color-mix(in srgb, var(--quote-accent) 72%, var(--message-muted, #737373));
  }

  @media (hover: hover) {
    .quote-chip:hover {
      border-color: color-mix(in srgb, var(--quote-accent) 26%, transparent);
      background: color-mix(in srgb, var(--quote-accent) 10%, var(--message-bg, #ffffff));
    }

    .quote-chip-remove:hover {
      background: color-mix(in srgb, var(--quote-accent) 14%, transparent);
      color: var(--quote-accent);
    }
  }

  @media (prefers-reduced-motion: no-preference) {
    .quote-chip,
    .quote-chip-remove {
      transition:
        background-color 140ms ease-out,
        border-color 140ms ease-out,
        color 140ms ease-out;
    }
  }

  :global(.dark) .quote-chip {
    --quote-accent: #93c5fd;
    border-color: color-mix(in srgb, var(--quote-accent) 20%, transparent);
    background: color-mix(in srgb, var(--quote-accent) 11%, var(--message-bg, #262626));
  }

  @media (hover: hover) {
    :global(.dark) .quote-chip:hover {
      border-color: color-mix(in srgb, var(--quote-accent) 32%, transparent);
      background: color-mix(in srgb, var(--quote-accent) 16%, var(--message-bg, #262626));
    }
  }
</style>
