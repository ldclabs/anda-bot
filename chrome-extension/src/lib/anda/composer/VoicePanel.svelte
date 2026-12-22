<script lang="ts">
  import { getMessage } from '$lib/i18n'
  import type { VoiceProvider } from '$lib/anda/client/types'
  import { ArrowUp, AudioLines, LoaderCircle, Mic, Square, VolumeX } from '@lucide/svelte'
  import type { VoiceStage } from './recorder.svelte'

  let {
    voiceStage,
    sending,
    canRecordVoice,
    continuous,
    speaking,
    onInterrupt,
    onContinuous,
    voiceOrbStyle,
    voiceStatus,
    voiceProvider,
    canUseBrowserSpeech,
    canUseAndaVoice,
    voiceTranscript,
    onToggleRecording,
    onSelectVoiceProvider,
    onConfigureVoice
  }: {
    voiceStage: VoiceStage
    sending: boolean
    canRecordVoice: boolean
    continuous: boolean
    speaking: boolean
    onInterrupt: () => void
    onContinuous: () => void
    voiceOrbStyle: string
    voiceStatus: string
    voiceProvider: VoiceProvider
    canUseBrowserSpeech: boolean
    canUseAndaVoice: boolean
    voiceTranscript: string
    onToggleRecording: () => void | Promise<void>
    onSelectVoiceProvider: (provider: VoiceProvider) => void
    onConfigureVoice?: () => void
  } = $props()

  const unavailable = $derived(!canUseBrowserSpeech && !canUseAndaVoice)
  const processing = $derived(voiceStage === 'processing' || sending)
  const recording = $derived(voiceStage === 'recording')
  const active = $derived(recording || continuous || speaking || processing)
  const toggleLabel = $derived.by(() => {
    if (continuous) return getMessage('voiceEndContinuous')
    if (voiceStage === 'recorded') return getMessage('send')
    return recording ? getMessage('stopRecording') : getMessage('startRecording')
  })
  const serviceLabel = $derived(
    voiceProvider === 'chrome' && canUseBrowserSpeech
      ? getMessage('browserVoiceService')
      : getMessage('andaVoiceService')
  )
  const continuousLabel = $derived(
    continuous ? getMessage('voiceEndContinuous') : getMessage('voiceStartContinuous')
  )
  const barWeights = [0.46, 0.82, 1, 0.76, 0.42]
</script>

<div class="voice-bar-wrap" style={voiceOrbStyle}>
  <div
    class="voice-bar"
    class:active
    class:recording
    class:continuous
    class:speaking
    class:processing
    class:unavailable
    role="region"
    aria-label={serviceLabel}
  >
    <button
      type="button"
      class="voice-trigger"
      class:recording={recording || continuous}
      class:processing
      class:recorded={voiceStage === 'recorded'}
      disabled={!continuous && !canRecordVoice}
      aria-label={toggleLabel}
      title={toggleLabel}
      onclick={onToggleRecording}
    >
      {#if processing}
        <LoaderCircle class="size-4 animate-spin" />
      {:else if recording || continuous}
        <Square class="size-3.5 fill-current" />
      {:else if voiceStage === 'recorded'}
        <ArrowUp class="size-4" />
      {:else}
        <Mic class="size-4" />
      {/if}
    </button>

    <div class="voice-main">
      {#if !unavailable}
        <div
          class="voice-eq"
          class:listening={recording && !speaking}
          class:speaking
          class:processing={processing && !speaking}
          aria-hidden="true"
        >
          {#each barWeights as weight, index (index)}
            <span
              class="voice-eq-bar"
              style:--bar-weight={weight}
              style:--bar-delay="{index * 90}ms"
            ></span>
          {/each}
        </div>
      {/if}

      <div class="voice-copy" aria-live="polite">
        {#if unavailable}
          <span class="voice-status unavailable">{voiceStatus}</span>
          <span class="voice-hint">{getMessage('voiceAndaSetupHint')}</span>
        {:else if voiceTranscript}
          <p class="voice-transcript" title={voiceTranscript}>{voiceTranscript}</p>
        {:else}
          <span class="voice-status" class:active>{voiceStatus}</span>
        {/if}
      </div>
    </div>

    <div class="voice-controls">
      {#if canUseBrowserSpeech}
        <div class="voice-service-switch" role="group" aria-label={serviceLabel}>
          <button
            type="button"
            class="voice-switch-item"
            class:selected={voiceProvider === 'chrome'}
            disabled={!canUseBrowserSpeech || voiceStage !== 'idle'}
            title={getMessage('useBrowserVoice')}
            onclick={() => onSelectVoiceProvider('chrome')}
          >
            {getMessage('browserVoiceProviderLabel')}
          </button>
          <button
            type="button"
            class="voice-switch-item"
            class:selected={voiceProvider === 'anda'}
            disabled={!canUseAndaVoice || voiceStage !== 'idle'}
            title={canUseAndaVoice ? getMessage('useAndaVoice') : getMessage('voiceAndaSetupHint')}
            onclick={() => onSelectVoiceProvider('anda')}
          >
            Anda
          </button>
        </div>
      {/if}

      {#if speaking}
        <button
          type="button"
          class="voice-pill icon-compact"
          aria-label={getMessage('voiceStopPlayback')}
          title={getMessage('voiceStopPlayback')}
          onclick={onInterrupt}
        >
          <VolumeX class="size-3.5 shrink-0" />
          <span class="voice-pill-label">{getMessage('voiceStopPlayback')}</span>
        </button>
      {/if}

      {#if voiceProvider === 'anda' && canUseAndaVoice}
        <button
          type="button"
          class="voice-pill icon-compact"
          class:voice-pill-active={continuous}
          disabled={!continuous && (!canRecordVoice || voiceStage !== 'idle')}
          aria-label={continuousLabel}
          title={continuousLabel}
          onclick={onContinuous}
        >
          <AudioLines class="size-3.5 shrink-0" />
          <span class="voice-pill-label">{continuousLabel}</span>
        </button>
      {/if}

      {#if unavailable && onConfigureVoice}
        <button
          type="button"
          class="voice-pill voice-pill-accent"
          onclick={onConfigureVoice}
        >
          <span>{getMessage('openVoiceConfig')}</span>
        </button>
      {/if}
    </div>
  </div>
</div>

<style>
  .voice-bar-wrap {
    container-type: inline-size;
    min-width: 0;
  }

  .voice-bar {
    --voice-accent: var(--chat-accent, #10b981);
    --voice-accent-fg: #ffffff;
    --voice-accent-bg: #047857;
    --voice-accent-tint: color-mix(in srgb, var(--voice-accent) 10%, var(--message-surface, #f7f7f7));
    --voice-accent-text: #065f46;
    display: flex;
    align-items: center;
    gap: 0.5rem;
    min-height: 2.75rem;
    padding: 0.3125rem 0.4375rem 0.3125rem 0.375rem;
    border: 1px solid color-mix(in srgb, var(--message-border, #e6e6e6) 85%, transparent);
    border-radius: 0.875rem;
    background: color-mix(in srgb, var(--message-surface, #f7f7f7) 78%, var(--message-bg, #ffffff));
    color: var(--message-text, #171717);
    transition:
      background-color 180ms ease-out,
      border-color 180ms ease-out;
  }

  :global(.dark) .voice-bar {
    --voice-accent-bg: #10b981;
    --voice-accent-fg: #052e16;
    --voice-accent-tint: color-mix(in srgb, var(--voice-accent) 14%, var(--message-surface, #303030));
    --voice-accent-text: #a7f3d0;
  }

  .voice-bar.recording,
  .voice-bar.continuous {
    border-color: color-mix(in srgb, var(--voice-accent) 36%, var(--message-border, #e6e6e6));
    background: var(--voice-accent-tint);
  }

  .voice-bar.speaking {
    border-color: color-mix(in srgb, #3b82f6 32%, var(--message-border, #e6e6e6));
    background: color-mix(in srgb, #3b82f6 7%, var(--message-surface, #f7f7f7));
  }

  .voice-trigger {
    position: relative;
    display: inline-grid;
    flex-shrink: 0;
    width: 2.125rem;
    height: 2.125rem;
    place-items: center;
    border: 0;
    border-radius: 999px;
    background: var(--message-text, #171717);
    color: var(--message-bg, #ffffff);
    cursor: pointer;
    transition:
      background-color 160ms ease-out,
      color 160ms ease-out,
      transform 140ms var(--anda-spring, ease-out),
      opacity 160ms ease-out;
  }

  .voice-trigger:hover:not(:disabled) {
    opacity: 0.9;
  }

  .voice-trigger:active:not(:disabled) {
    transform: scale(0.94);
  }

  .voice-trigger:focus-visible,
  .voice-pill:focus-visible,
  .voice-switch-item:focus-visible {
    outline: 2px solid var(--voice-accent);
    outline-offset: 2px;
  }

  .voice-trigger:disabled {
    cursor: not-allowed;
    opacity: 0.35;
  }

  .voice-trigger.recording,
  .voice-trigger.recorded {
    background: var(--voice-accent-bg);
    color: var(--voice-accent-fg);
  }

  .voice-trigger.recording::after {
    position: absolute;
    inset: -4px;
    border: 1.5px solid color-mix(in srgb, var(--voice-accent) 55%, transparent);
    border-radius: inherit;
    content: '';
    pointer-events: none;
    opacity: 0;

    @media (prefers-reduced-motion: no-preference) {
      animation: voice-trigger-ring 1.8s cubic-bezier(0, 0, 0.2, 1) infinite;
    }
  }

  .voice-main {
    display: flex;
    min-width: 0;
    flex: 1;
    align-items: center;
    gap: 0.5rem;
  }

  .voice-eq {
    display: inline-flex;
    flex-shrink: 0;
    align-items: center;
    gap: 2.5px;
    height: 1.125rem;
    padding-inline: 1px;
  }

  .voice-eq-bar {
    width: 2.5px;
    height: 100%;
    border-radius: 999px;
    background: var(--message-muted-soft, #a0a0a0);
    opacity: 0.55;
    transform: scaleY(0.22);
    transform-origin: center;
    transition:
      transform 90ms linear,
      background-color 180ms ease-out,
      opacity 180ms ease-out;
  }

  .voice-eq.listening .voice-eq-bar {
    background: var(--voice-accent);
    opacity: 0.95;
    transform: scaleY(calc(0.24 + var(--voice-level, 0) * var(--bar-weight, 0.7) * 0.76));
  }

  .voice-eq.speaking .voice-eq-bar {
    background: var(--voice-accent);
    opacity: 0.9;
    transform: scaleY(0.5);

    @media (prefers-reduced-motion: no-preference) {
      animation: voice-eq-speak 960ms ease-in-out var(--bar-delay, 0ms) infinite;
    }
  }

  .voice-eq.processing .voice-eq-bar {
    background: var(--voice-accent);
    opacity: 0.65;
    transform: scaleY(0.38);
  }

  .voice-copy {
    display: flex;
    min-width: 0;
    flex: 1;
    flex-direction: column;
    justify-content: center;
    gap: 0.0625rem;
  }

  .voice-status {
    overflow: hidden;
    color: var(--message-muted, #737373);
    font-size: 0.8125rem;
    font-weight: 500;
    line-height: 1.25rem;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .voice-status.active {
    color: var(--message-text, #171717);
  }

  .voice-status.unavailable {
    color: var(--message-text, #171717);
    font-weight: 600;
    line-height: 1.15rem;
  }

  .voice-hint {
    display: -webkit-box;
    overflow: hidden;
    color: var(--message-muted, #737373);
    font-size: 0.72rem;
    line-height: 1.05rem;
    -webkit-box-orient: vertical;
    line-clamp: 2;
    -webkit-line-clamp: 2;
  }

  .voice-transcript {
    display: -webkit-box;
    margin: 0;
    overflow: hidden;
    color: var(--message-text, #171717);
    font-size: 0.8125rem;
    font-weight: 500;
    line-height: 1.2rem;
    -webkit-box-orient: vertical;
    line-clamp: 2;
    -webkit-line-clamp: 2;
  }

  .voice-controls {
    display: flex;
    flex-shrink: 0;
    align-items: center;
    gap: 0.375rem;
  }

  .voice-pill {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 0.35rem;
    height: 1.875rem;
    padding-inline: 0.625rem;
    border: 1px solid var(--message-border, #e6e6e6);
    border-radius: 999px;
    background: var(--message-bg, #ffffff);
    color: var(--message-text, #171717);
    font-size: 0.75rem;
    font-weight: 550;
    line-height: 1;
    white-space: nowrap;
    cursor: pointer;
    transition:
      background-color 140ms ease-out,
      border-color 140ms ease-out,
      color 140ms ease-out,
      transform 140ms var(--anda-spring, ease-out);
  }

  .voice-pill:hover:not(:disabled) {
    background: var(--message-surface-hover, #eeeeee);
  }

  .voice-pill:active:not(:disabled) {
    transform: scale(0.97);
  }

  .voice-pill:disabled {
    cursor: not-allowed;
    opacity: 0.45;
  }

  .voice-pill-active,
  .voice-pill-accent {
    border-color: color-mix(in srgb, var(--voice-accent) 42%, var(--message-border, #e6e6e6));
    background: var(--voice-accent-tint);
    color: var(--voice-accent-text);
  }

  .voice-pill-active:hover:not(:disabled),
  .voice-pill-accent:hover:not(:disabled) {
    background: color-mix(in srgb, var(--voice-accent) 18%, var(--message-surface, #f7f7f7));
  }

  .voice-service-switch {
    display: inline-flex;
    align-items: center;
    padding: 2px;
    border: 1px solid var(--message-border, #e6e6e6);
    border-radius: 999px;
    background: color-mix(in srgb, var(--message-surface, #f7f7f7) 90%, transparent);
  }

  .voice-switch-item {
    height: 1.5rem;
    padding-inline: 0.5rem;
    border: 0;
    border-radius: 999px;
    background: transparent;
    color: var(--message-muted, #737373);
    font-size: 0.7rem;
    font-weight: 600;
    line-height: 1;
    white-space: nowrap;
    cursor: pointer;
    transition:
      background-color 140ms ease-out,
      color 140ms ease-out;
  }

  .voice-switch-item:hover:not(:disabled):not(.selected) {
    color: var(--message-text, #171717);
  }

  .voice-switch-item.selected {
    background: var(--message-bg, #ffffff);
    color: var(--message-text, #171717);
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.08);
  }

  .voice-switch-item:disabled {
    cursor: not-allowed;
    opacity: 0.42;
  }

  @media (max-width: 440px) {
    .voice-pill.icon-compact .voice-pill-label {
      display: none;
    }

    .voice-pill.icon-compact {
      width: 1.875rem;
      padding-inline: 0;
    }
  }

  @supports (container-type: inline-size) {
    @media (max-width: 440px) {
      .voice-pill.icon-compact .voice-pill-label {
        display: inline;
      }

      .voice-pill.icon-compact {
        width: auto;
        padding-inline: 0.625rem;
      }
    }

    @container (max-width: 440px) {
      .voice-pill.icon-compact .voice-pill-label {
        display: none;
      }

      .voice-pill.icon-compact {
        width: 1.875rem;
        padding-inline: 0;
      }
    }

    @container (max-width: 320px) {
      .voice-bar {
        flex-wrap: wrap;
      }

      .voice-controls {
        width: 100%;
        justify-content: flex-end;
      }
    }
  }

  @keyframes voice-trigger-ring {
    0% {
      transform: scale(1);
      opacity: 0.75;
    }
    100% {
      transform: scale(1.32);
      opacity: 0;
    }
  }

  @keyframes voice-eq-speak {
    0%,
    100% {
      transform: scaleY(0.28);
    }
    50% {
      transform: scaleY(0.95);
    }
  }
</style>
