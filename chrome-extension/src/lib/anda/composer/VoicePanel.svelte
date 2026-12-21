<script lang="ts">
  import { getMessage } from '$lib/i18n'
  import type { VoiceProvider } from '$lib/anda/client/types'
  import { badgeClass, buttonClass, cardClass } from '$lib/anda/ui'
  import { ArrowUp, LoaderCircle, Mic, Square } from '@lucide/svelte'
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
    onSelectVoiceProvider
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
  } = $props()

  const active = $derived(voiceStage === 'recording' || voiceStage === 'processing' || sending)
  const toggleLabel = $derived.by(() => {
    if (continuous) return getMessage('voiceEndContinuous')
    if (voiceStage === 'recorded') return getMessage('send')
    return voiceStage === 'recording' ? getMessage('stopRecording') : getMessage('startRecording')
  })
</script>

<div
  class={cardClass(
    `voice-panel relative grid gap-2 min-h-32 place-items-center rounded-md border-emerald-900/10 bg-[#06120f] px-3 py-4 text-white ${
      active ? 'active' : ''
    }`
  )}
>
  <div class="voice-field"></div>
  <button
    type="button"
    class={buttonClass(
      'ghost',
      'default',
      `voice-orb relative grid place-items-center p-0 hover:bg-[#06120f] ${
        voiceStage === 'recording' ? 'recording' : ''
      } ${voiceStage === 'processing' || sending ? 'processing' : ''}`
    )}
    style={voiceOrbStyle}
    disabled={!continuous && !canRecordVoice}
    aria-label={toggleLabel}
    title={toggleLabel}
    onclick={onToggleRecording}
  >
    <span class="voice-orb-core"></span>
    <span class="voice-orb-icon">
      {#if voiceStage === 'processing' || sending}
        <LoaderCircle class="size-5 animate-spin" />
      {:else if voiceStage === 'recording'}
        <Square class="size-4 fill-current" />
      {:else if voiceStage === 'recorded'}
        <ArrowUp class="size-5" />
      {:else}
        <Mic class="size-5" />
      {/if}
    </span>
  </button>

  <div
    class={badgeClass(
      'secondary',
      'relative z-10 gap-2 rounded-full bg-white/10 text-xs font-semibold text-white hover:bg-white/10'
    )}
  >
    <span class="voice-status-dot" class:recording={voiceStage === 'recording'}></span>
    <span>{voiceStatus}</span>
  </div>
  <div class="voice-service relative z-10 flex items-center gap-1 text-xs">
    <div class="voice-service-switch" aria-label="Voice service">
      <button
        type="button"
        class={buttonClass(
          'ghost',
          'xs',
          `min-w-12 rounded-md py-1 text-xs font-bold text-emerald-50/70 hover:bg-emerald-50/10 hover:text-emerald-50 ${
            voiceProvider === 'chrome'
              ? 'bg-emerald-50/90 text-emerald-950 hover:bg-emerald-50/90 hover:text-emerald-950'
              : ''
          }`
        )}
        disabled={!canUseBrowserSpeech || voiceStage !== 'idle'}
        title={getMessage('useBrowserVoice')}
        onclick={() => onSelectVoiceProvider('chrome')}
      >
        {getMessage('browserVoiceProviderLabel')}
      </button>
      <button
        type="button"
        class={buttonClass(
          'ghost',
          'xs',
          `min-w-12 rounded-md py-1 text-xs font-bold text-emerald-50/70 hover:bg-emerald-50/10 hover:text-emerald-50 ${
            voiceProvider === 'anda'
              ? 'bg-emerald-50/90 text-emerald-950 hover:bg-emerald-50/90 hover:text-emerald-950'
              : ''
          }`
        )}
        disabled={!canUseAndaVoice || voiceStage !== 'idle'}
        title={getMessage('useAndaVoice')}
        onclick={() => onSelectVoiceProvider('anda')}
      >
        Anda
      </button>
    </div>
    <span class="voice-service-label"
      >{voiceProvider === 'chrome'
        ? getMessage('browserVoiceService')
        : getMessage('andaVoiceService')}
    </span>
  </div>
  {#if (voiceProvider === 'anda' && canUseAndaVoice) || speaking}
    <div class="relative z-10 flex flex-wrap justify-center gap-2 text-xs">
      {#if voiceProvider === 'anda' && canUseAndaVoice}
        <button
          type="button"
          class="rounded-full border border-emerald-300/40 px-3 py-1.5 text-emerald-50 hover:bg-emerald-50/10 disabled:opacity-50"
          disabled={!continuous && (!canRecordVoice || voiceStage !== 'idle')}
          aria-pressed={continuous}
          onclick={onContinuous}
        >
          {continuous ? getMessage('voiceEndContinuous') : getMessage('voiceStartContinuous')}
        </button>
      {/if}
      {#if speaking}
        <button
          type="button"
          class="rounded-full border border-white/30 px-3 py-1.5 hover:bg-white/10"
          onclick={onInterrupt}
        >
          {getMessage('voiceStopPlayback')}
        </button>
      {/if}
    </div>
  {/if}
  {#if voiceTranscript}
    <div
      class="voice-transcript relative z-10 max-w-full truncate px-3 text-center text-xs text-emerald-50/90"
    >
      {voiceTranscript}
    </div>
  {/if}
</div>

<style>
  :global(.voice-panel) {
    isolation: isolate;
  }

  :global(.voice-panel)::before {
    position: absolute;
    inset: -50% -50%;
    content: '';
    background: conic-gradient(
      from 0deg,
      transparent,
      rgba(16, 185, 129, 0.3),
      rgba(59, 130, 246, 0.3),
      rgba(245, 158, 11, 0.3),
      transparent
    );
    filter: blur(40px);
    opacity: 0;
    transition: opacity 500ms ease-in-out;
    z-index: -2;
  }

  :global(.voice-panel.active)::before {
    opacity: 1;
    animation: voice-panel-rotate 10s linear infinite;
  }

  :global(.voice-panel)::after {
    position: absolute;
    inset: 0;
    content: '';
    background-image: radial-gradient(
      circle at 2px 2px,
      rgba(255, 255, 255, 0.05) 1px,
      transparent 0
    );
    background-size: 24px 24px;
    mask-image: radial-gradient(circle, black 30%, transparent 80%);
    opacity: 0.4;
    z-index: -1;
  }

  .voice-field {
    position: absolute;
    inset: 0;
    border-radius: inherit;
    background: radial-gradient(circle at center, rgba(16, 185, 129, 0.1) 0%, transparent 70%);
    transform: scale(calc(0.5 + var(--voice-level, 0) * 1.2));
    opacity: calc(0.1 + var(--voice-level, 0) * 0.5);
    transition: transform 150ms cubic-bezier(0.2, 0, 0.3, 1);
  }

  :global(.voice-orb) {
    width: 100px;
    height: 100px;
    border: 0;
    border-radius: 999px;
    color: white;
    background: #06120f;
    position: relative;
    display: grid;
    place-items: center;
    transition: transform 0.3s cubic-bezier(0.34, 1.56, 0.64, 1);
  }

  :global(.voice-orb:hover:not(:disabled)) {
    transform: scale(1.05);
  }

  :global(.voice-orb)::before {
    content: '';
    position: absolute;
    inset: -2px;
    border-radius: inherit;
    background: linear-gradient(135deg, #10b981, #3b82f6, #f59e0b);
    padding: 2px;
    mask:
      linear-gradient(#fff 0 0) content-box,
      linear-gradient(#fff 0 0);
    mask-composite: exclude;
    animation: voice-orb-border-rotate 4s linear infinite;
  }

  :global(.voice-orb.recording)::after {
    content: '';
    position: absolute;
    inset: -8px;
    border-radius: inherit;
    border: 2px solid rgba(16, 185, 129, 0.4);
    animation: voice-orb-pulse 2s cubic-bezier(0, 0, 0.2, 1) infinite;
  }

  :global(.voice-orb.recording) {
    transform: scale(calc(1 + var(--voice-level, 0) * 0.2));
  }

  :global(.voice-orb.processing) {
    animation: voice-orb-breathing 2s ease-in-out infinite;
  }

  .voice-orb-core {
    position: absolute;
    inset: 6px;
    border-radius: inherit;
    background: radial-gradient(circle at 30% 30%, rgba(255, 255, 255, 0.1), transparent);
    box-shadow:
      inset 0 0 20px rgba(16, 185, 129, 0.2),
      0 0 30px rgba(16, 185, 129, 0.1);
  }

  .voice-orb-icon {
    position: relative;
    z-index: 2;
    display: grid;
    place-items: center;
    width: 44px;
    height: 44px;
    border-radius: 999px;
    background: rgba(255, 255, 255, 0.05);
    backdrop-filter: blur(4px);
    box-shadow: 0 4px 12px rgba(0, 0, 0, 0.2);
    transition: all 0.3s ease;
  }

  :global(.voice-orb.recording) .voice-orb-icon {
    background: rgba(16, 185, 129, 0.2);
    box-shadow: 0 0 15px rgba(16, 185, 129, 0.4);
  }

  .voice-status-dot {
    width: 8px;
    height: 8px;
    border-radius: 999px;
    background: #10b981;
    box-shadow: 0 0 10px rgba(16, 185, 129, 0.8);
    transition: all 0.3s ease;
  }

  .voice-status-dot.recording {
    background: #f59e0b;
    box-shadow: 0 0 15px rgba(245, 158, 11, 0.9);
    animation: status-dot-blink 1s ease-in-out infinite;
  }

  @keyframes status-dot-blink {
    50% {
      opacity: 0.5;
      transform: scale(0.8);
    }
  }

  @keyframes voice-orb-pulse {
    0% {
      transform: scale(1);
      opacity: 0.8;
    }
    100% {
      transform: scale(1.5);
      opacity: 0;
    }
  }

  @keyframes voice-orb-breathing {
    0%,
    100% {
      transform: scale(1);
      opacity: 0.9;
    }
    50% {
      transform: scale(1.05);
      opacity: 1;
    }
  }

  @keyframes voice-orb-border-rotate {
    from {
      rotate: 0deg;
    }
    to {
      rotate: 360deg;
    }
  }

  @keyframes voice-panel-rotate {
    from {
      transform: rotate(0deg);
    }
    to {
      transform: rotate(360deg);
    }
  }

  .voice-service {
    max-width: 100%;
  }

  .voice-service-label {
    max-width: 136px;
    overflow: hidden;
    color: rgba(236, 253, 245, 0.78);
    font-weight: 650;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .voice-service-switch {
    display: inline-flex;
    padding: 2px;
    border: 1px solid rgba(255, 255, 255, 0.14);
    border-radius: 8px;
    background: rgba(6, 18, 15, 0.42);
    box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.05);
  }
</style>
