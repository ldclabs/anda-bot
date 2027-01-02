<script lang="ts">
  import { getMessage } from '$lib/i18n'
  import { quoteSingleLineText, type ComposerQuote } from '$lib/anda/chat/quotes'
  import { prefersReducedMotion } from '$lib/anda/chat/entrance'
  import { bindPromptChipHoverCard, hidePromptHoverCard } from '$lib/anda/chat/prompt-hovercard'
  import { X } from '@lucide/svelte'
  import { flip } from 'svelte/animate'
  import { backOut } from 'svelte/easing'
  import { scale } from 'svelte/transition'

  let {
    quotes,
    onRemove
  }: {
    quotes: ComposerQuote[]
    onRemove: (id: string) => void
  } = $props()

  let expandedIds = $state(new Set<string>())
  let trayElement: HTMLDivElement | null = $state(null)

  const still = prefersReducedMotion()
  const chipIn = { start: 0.94, duration: still ? 0 : 200, easing: backOut }
  const chipOut = { start: 0.94, duration: still ? 0 : 120 }
  const reflow = { duration: still ? 0 : 180 }

  $effect(() => {
    const element = trayElement
    if (!element) return
    return bindPromptChipHoverCard(element, (kind, text, trigger) => {
      if (kind !== 'quote' || trigger.getAttribute('aria-expanded') === 'true') {
        return null
      }
      return {
        kind: 'quote',
        description: text,
        preserveWhitespace: true
      }
    })
  })

  function toggleExpanded(id: string) {
    hidePromptHoverCard()
    const next = new Set(expandedIds)
    if (next.has(id)) next.delete(id)
    else next.add(id)
    expandedIds = next
  }

  function remove(id: string) {
    hidePromptHoverCard()
    if (expandedIds.has(id)) {
      const next = new Set(expandedIds)
      next.delete(id)
      expandedIds = next
    }
    onRemove(id)
  }
</script>

{#if quotes.length}
  <div
    bind:this={trayElement}
    class="quote-tray"
    role="group"
    aria-label={getMessage('quotedMessagesLabel')}
  >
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
          data-prompt-kind="quote"
          data-quote-text={quote.text}
          aria-expanded={expanded}
          aria-label={`${expanded ? getMessage('collapseQuote') : getMessage('expandQuote')}: ${preview}`}
          onclick={() => toggleExpanded(quote.id)}
        >
          <svg
            class="quote-chip-glyph"
            viewBox="0 0 16 16"
            width="14"
            height="14"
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
  /* Participants flow inline alongside the textarea inside .composer-input-flow. */
  .quote-tray {
    display: contents;
  }

  .quote-chip {
    --quote-accent: #1d5fa7;
    display: inline-flex;
    align-items: center;
    gap: 0.125rem;
    min-width: 0;
    max-width: min(26rem, 100%);
    flex: 0 1 auto;
    border-radius: 0.45rem;
    background: transparent;
    padding: 0.125rem 0.125rem 0.125rem 0.25rem;
    margin-top: 0.1rem;
  }

  .quote-chip-expanded {
    flex: 1 0 100%;
    max-width: 100%;
    align-items: flex-start;
    border: 1px solid color-mix(in srgb, var(--quote-accent) 16%, transparent);
    background: color-mix(in srgb, var(--quote-accent) 6.5%, var(--message-bg, #ffffff));
    padding: 0.25rem 0.25rem 0.25rem 0.45rem;
  }

  .quote-chip-main {
    display: inline-flex;
    align-items: center;
    gap: 0.35rem;
    flex: 1;
    min-width: 0;
    border: 0;
    border-radius: 0.35rem;
    background: transparent;
    padding: 0.1rem 0.2rem;
    color: var(--quote-accent);
    text-align: start;
    font-size: 0.875rem;
    font-weight: 500;
    line-height: 1.4;
  }

  .quote-chip-expanded .quote-chip-main {
    align-items: flex-start;
    font-size: 0.8125rem;
  }

  .quote-chip-main:focus-visible,
  .quote-chip-remove:focus-visible {
    outline: 2px solid color-mix(in srgb, var(--quote-accent) 55%, transparent);
    outline-offset: 1px;
  }

  .quote-chip-glyph {
    flex-shrink: 0;
    opacity: 0.9;
  }

  .quote-chip-expanded .quote-chip-glyph {
    margin-top: 0.15rem;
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
    min-inline-size: 20px;
    min-block-size: 20px;
    border: 0;
    border-radius: 0.3125rem;
    background: transparent;
    color: color-mix(in srgb, var(--quote-accent) 68%, var(--message-muted, #737373));
    opacity: 0.45;
  }

  .quote-chip:hover .quote-chip-remove,
  .quote-chip:focus-within .quote-chip-remove,
  .quote-chip-expanded .quote-chip-remove {
    opacity: 1;
  }

  @media (hover: hover) {
    .quote-chip:hover {
      background: color-mix(in srgb, var(--quote-accent) 8.5%, var(--message-bg, #ffffff));
    }

    .quote-chip-expanded:hover {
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
        color 140ms ease-out,
        opacity 140ms ease-out;
    }
  }

  :global(.dark) .quote-chip {
    --quote-accent: #93c5fd;
  }

  :global(.dark) .quote-chip-expanded {
    border-color: color-mix(in srgb, var(--quote-accent) 20%, transparent);
    background: color-mix(in srgb, var(--quote-accent) 11%, var(--message-bg, #262626));
  }

  @media (hover: hover) {
    :global(.dark) .quote-chip:hover {
      background: color-mix(in srgb, var(--quote-accent) 13%, var(--message-bg, #262626));
    }

    :global(.dark) .quote-chip-expanded:hover {
      border-color: color-mix(in srgb, var(--quote-accent) 32%, transparent);
      background: color-mix(in srgb, var(--quote-accent) 16%, var(--message-bg, #262626));
    }
  }
</style>
