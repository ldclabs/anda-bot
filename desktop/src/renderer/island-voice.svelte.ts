import { VoiceRecorder } from '$lib/anda/composer/recorder.svelte'
import type { IslandVoicePhase, IslandVoiceState } from '../shared/computer'
import type { VoiceCapabilities, VoiceRecordingInput } from '$lib/anda/client/types'
import type { OpenSpeechInput } from '$lib/anda/client/live-transcription'

export interface IslandVoiceHost {
  authorized: () => boolean
  capabilities: () => VoiceCapabilities
  speaking: () => boolean
  refreshCapabilities: () => Promise<VoiceCapabilities>
  openSpeechInput: OpenSpeechInput
  warmSpeechInput: () => void
  stopSpeaking: () => void
  duckSpeaking: () => void
  unduckSpeaking: () => void
  playCommitCue: () => void
  sendVoiceTurn: (recording: VoiceRecordingInput) => Promise<void>
  report: (state: IslandVoiceState) => void
  unavailableMessage: () => string
}

const LEVEL_THROTTLE_MS = 50
const ERROR_DISPLAY_MS = 4_000

/**
 * Explicit push-to-talk / hands-free voice driver for the Dynamic Island & Floating Pill.
 *
 * Keeps microphone capture and TTS playback strictly inside the main desktop window
 * (preserving its sandboxed media permission boundary) and reports compact reactive
 * state (`phase`, `level`, live ASR `transcript`, `error`) to the floating island.
 * Never opens the microphone until the user clicks the mic button or presses the hotkey.
 */
export class IslandVoiceController {
  readonly recorder: VoiceRecorder
  #host: IslandVoiceHost
  #stopEffect: (() => void) | null = null
  #lastSentKey = ''
  #lastLevelAt = 0
  #errorTimer: ReturnType<typeof setTimeout> | undefined
  #disposed = false
  #customError = $state('')

  constructor(host: IslandVoiceHost) {
    this.#host = host
    this.recorder = new VoiceRecorder({
      capabilities: () => host.capabilities(),
      ttsEnabled: () => true,
      send: (recording) => host.sendVoiceTurn(recording),
      interrupt: () => host.stopSpeaking(),
      duck: () => host.duckSpeaking(),
      unduck: () => host.unduckSpeaking(),
      commitCue: () => host.playCommitCue(),
      openSpeechInput: (signal, caption) => host.openSpeechInput(signal, caption),
      warmSpeechInput: () => host.warmSpeechInput()
    })
    this.recorder.selectProvider('anda')

    this.#stopEffect = $effect.root(() => {
      $effect(() => {
        const snapshot = this.snapshot()
        this.#publish(snapshot)
      })
    })
  }

  snapshot(): IslandVoiceState {
    const available =
      this.#host.authorized() && this.#host.capabilities().transcription.length > 0
    const error = (this.#customError || this.recorder.error).trim()
    let phase: IslandVoicePhase = 'idle'
    if (this.recorder.stage === 'recording') {
      phase = 'listening'
    } else if (this.recorder.stage === 'processing') {
      phase = 'processing'
    } else if (this.#host.speaking()) {
      phase = 'speaking'
    } else if (error) {
      phase = 'error'
    }
    const rawLevel =
      phase === 'listening'
        ? this.recorder.level
        : phase === 'speaking'
          ? 0.45
          : 0
    return {
      available,
      phase,
      continuous: this.recorder.continuous,
      level: Math.max(0, Math.min(1, Number.isFinite(rawLevel) ? rawLevel : 0)),
      transcript: this.recorder.transcript.trim() || undefined,
      error: phase === 'error' ? error : undefined
    }
  }

  async handleCommand(command: 'toggle' | 'continuous' | 'cancel'): Promise<void> {
    if (this.#disposed) return
    if (command === 'cancel') {
      this.#clearError()
      this.#host.stopSpeaking()
      await this.recorder.cancel()
      this.#publish(this.snapshot(), true)
      return
    }

    if (command === 'toggle' && this.recorder.stage === 'idle' && this.#host.speaking()) {
      this.#host.stopSpeaking()
      return
    }

    if (this.recorder.stage === 'idle' && !this.recorder.continuous) {
      this.#clearError()
      if (!this.#host.authorized()) {
        this.#showError(this.#host.unavailableMessage())
        return
      }
      if (this.#host.capabilities().transcription.length === 0) {
        await this.#host.refreshCapabilities().catch(() => {})
      }
      if (this.#host.capabilities().transcription.length === 0) {
        this.#showError(this.#host.unavailableMessage())
        return
      }
    }

    if (command === 'continuous') {
      await this.recorder.toggleContinuous()
    } else {
      await this.recorder.toggle()
    }
  }

  dispose(): void {
    this.#disposed = true
    clearTimeout(this.#errorTimer)
    this.#stopEffect?.()
    this.#stopEffect = null
    void this.recorder.cancel()
  }

  #clearError(): void {
    clearTimeout(this.#errorTimer)
    this.#errorTimer = undefined
    this.#customError = ''
    if (this.recorder.error) this.recorder.error = ''
  }

  #showError(message: string): void {
    clearTimeout(this.#errorTimer)
    this.#customError = message
    this.#errorTimer = setTimeout(() => {
      this.#clearError()
    }, ERROR_DISPLAY_MS)
  }

  #publish(state: IslandVoiceState, force = false): void {
    if (this.#disposed) return
    if (state.phase === 'error' && !this.#errorTimer) {
      this.#errorTimer = setTimeout(() => {
        this.#clearError()
      }, ERROR_DISPLAY_MS)
    } else if (state.phase !== 'error' && this.#errorTimer) {
      clearTimeout(this.#errorTimer)
      this.#errorTimer = undefined
    }

    const quantizedLevel = Math.round(state.level * 20) / 20
    const structuralKey = [
      state.available,
      state.phase,
      state.continuous,
      state.transcript ?? '',
      state.error ?? ''
    ].join('|')
    const now = Date.now()
    if (!force && structuralKey === this.#lastSentKey) {
      if (state.phase !== 'listening' || now - this.#lastLevelAt < LEVEL_THROTTLE_MS) {
        return
      }
    }
    this.#lastSentKey = structuralKey
    this.#lastLevelAt = now
    this.#host.report({ ...state, level: quantizedLevel })
  }
}
