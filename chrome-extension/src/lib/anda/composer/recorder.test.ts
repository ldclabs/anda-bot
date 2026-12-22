import { describe, expect, it, onTestFinished, vi } from 'vitest'
import {
  VoiceRecorder,
  type LocalRecording,
  type PageCaptureBridge,
  type VoicePlatform
} from './recorder.svelte'
import type { VoiceCapabilities, VoiceRecordingInput } from '../client/types'
import type { BrowserSpeechRecognition } from './voice'
import * as continuousVoice from './continuous-voice'

/** A SpeechRecognition stand-in whose events the test drives by hand. */
function fakeRecognition() {
  const recognition: BrowserSpeechRecognition & { started: number; aborted: boolean } = {
    lang: '',
    continuous: false,
    interimResults: false,
    onresult: null,
    onerror: null,
    onend: null,
    started: 0,
    aborted: false,
    start() {
      recognition.started += 1
    },
    stop() {
      recognition.onend?.()
    },
    abort() {
      recognition.aborted = true
    }
  }
  return recognition
}

function fakeRecording(blob: Blob | Promise<Blob>, mimeType = 'audio/webm') {
  const disposed = { value: false }
  const recording: LocalRecording & { disposed: typeof disposed } = {
    blob: Promise.resolve(blob),
    mimeType,
    stop: vi.fn(),
    dispose: vi.fn(() => {
      disposed.value = true
    }),
    disposed
  }
  return recording
}

function createPlatform(overrides: Partial<VoicePlatform> = {}): VoicePlatform {
  const createSpeechRecognition = overrides.createSpeechRecognition || (() => null)
  return {
    language: () => 'en-US',
    speechRecognitionSupported: () => Boolean(createSpeechRecognition()),
    createSpeechRecognition,
    startRecording: () => null,
    meter: () => () => undefined,
    toBase64: async () => 'AAA',
    now: () => 1700000000000,
    ...overrides
  }
}

function createRecorder(
  options: {
    capabilities?: Partial<VoiceCapabilities>
    page?: PageCaptureBridge
    platform?: Partial<VoicePlatform>
    sendError?: Error
  } = {}
) {
  const sent: VoiceRecordingInput[] = []
  const send = vi.fn(async (input: VoiceRecordingInput) => {
    if (options.sendError) {
      throw options.sendError
    }
    sent.push(input)
  })
  const recorder = new VoiceRecorder({
    capabilities: () => ({
      transcription: [],
      daemonTts: [],
      chromeTts: false,
      ...options.capabilities
    }),
    ttsEnabled: () => true,
    send,
    page: options.page ? () => options.page as PageCaptureBridge : undefined,
    platform: createPlatform(options.platform)
  })
  return { recorder, send, sent }
}

describe('VoiceRecorder path selection', () => {
  it('reports no usable service when nothing is available', async () => {
    const { recorder, send } = createRecorder()

    await recorder.start()

    expect(recorder.stage).toBe('idle')
    expect(recorder.error).toBe('Selected voice service is unavailable.')
    expect(send).not.toHaveBeenCalled()
  })

  it('falls back from Chrome speech to Anda audio when recognition will not start', async () => {
    const startAudio = vi.fn(async () => undefined)
    const { recorder } = createRecorder({
      capabilities: { transcription: ['wav'] },
      page: {
        startSpeech: vi.fn(async () => {
          throw new Error('mic blocked by policy')
        }),
        stopSpeech: vi.fn(async () => ''),
        startAudio,
        stopAudio: vi.fn(async () => ({}))
      }
    })
    recorder.provider = 'chrome'

    await recorder.start()

    expect(recorder.provider).toBe('anda')
    expect(startAudio).toHaveBeenCalled()
    expect(recorder.stage).toBe('recording')
  })

  it('does not retry locally when page capture was denied the microphone', async () => {
    const startRecording = vi.fn(() => null)
    const { recorder } = createRecorder({
      capabilities: { transcription: ['wav'] },
      page: {
        startAudio: vi.fn(async () => {
          throw new Error('Microphone access was blocked for the current page.')
        }),
        stopAudio: vi.fn(async () => ({}))
      },
      platform: { startRecording }
    })

    await recorder.start()

    expect(startRecording).not.toHaveBeenCalled()
    expect(recorder.stage).toBe('idle')
  })

  it('falls back to local capture for a non-permission page failure', async () => {
    const recording = fakeRecording(new Blob(['x']))
    const startRecording = vi.fn(() => Promise.resolve(recording))
    const { recorder } = createRecorder({
      capabilities: { transcription: ['wav'] },
      page: {
        startAudio: vi.fn(async () => {
          throw new Error('service worker asleep')
        }),
        stopAudio: vi.fn(async () => ({}))
      },
      platform: { startRecording }
    })

    await recorder.start()

    expect(startRecording).toHaveBeenCalled()
    expect(recorder.stage).toBe('recording')
  })
})

describe('VoiceRecorder continuous startup', () => {
  it.each([false, true])(
    'waits for preparation before opening the mic (cancelled: %s)',
    async (cancel) => {
      const { recorder } = createRecorder({ capabilities: { transcription: ['wav'] } })
      const listen = vi.spyOn(continuousVoice, 'listenContinuously').mockResolvedValue({
        setCaption: vi.fn()
      })
      onTestFinished(() => {
        listen.mockRestore()
      })
      const pending = Promise.withResolvers<void>()
      const prepare = vi.fn((_signal: AbortSignal) => pending.promise)

      const starting = recorder.toggleContinuous(prepare)
      expect(recorder.continuous).toBe(true)
      expect(recorder.stage).toBe('processing')
      expect(listen).not.toHaveBeenCalled()

      if (cancel) await recorder.cancel()
      pending.resolve()
      await starting

      expect(prepare.mock.calls[0]?.[0].aborted).toBe(cancel)
      expect(listen).toHaveBeenCalledTimes(cancel ? 0 : 1)
      await recorder.cancel()
    }
  )
})

describe('VoiceRecorder page speech', () => {
  const page = (transcript: string): PageCaptureBridge => ({
    startSpeech: vi.fn(async () => undefined),
    stopSpeech: vi.fn(async () => transcript),
    cancelSpeech: vi.fn(async () => undefined)
  })

  it('sends the recognized transcript and returns to idle', async () => {
    const bridge = page('  ship it  ')
    const { recorder, sent } = createRecorder({ page: bridge })
    recorder.provider = 'chrome'

    await recorder.toggle()
    expect(recorder.stage).toBe('recording')
    expect(bridge.startSpeech).toHaveBeenCalledWith('en-US')

    await recorder.toggle()

    expect(sent).toEqual([{ transcript: 'ship it', ttsEnabled: true, voiceProvider: 'chrome' }])
    expect(recorder.stage).toBe('idle')
    expect(recorder.error).toBe('')
  })

  it('reports when nothing was recognized', async () => {
    const { recorder, send } = createRecorder({ page: page('   ') })
    recorder.provider = 'chrome'

    await recorder.start()
    await recorder.stop()

    expect(send).not.toHaveBeenCalled()
    expect(recorder.error).toBe('No speech was recognized.')
    expect(recorder.stage).toBe('idle')
  })

  it('cancels the page recognition without sending', async () => {
    const bridge = page('ship it')
    const { recorder, send } = createRecorder({ page: bridge })
    recorder.provider = 'chrome'

    await recorder.start()
    await recorder.cancel()

    expect(bridge.cancelSpeech).toHaveBeenCalled()
    expect(send).not.toHaveBeenCalled()
    expect(recorder.stage).toBe('idle')
    expect(recorder.level).toBe(0)
  })

  it('surfaces a send failure as an error and still returns to idle', async () => {
    const { recorder } = createRecorder({
      page: page('ship it'),
      sendError: new Error('daemon offline')
    })
    recorder.provider = 'chrome'

    await recorder.start()
    await recorder.stop()

    expect(recorder.error).toBe('daemon offline')
    expect(recorder.stage).toBe('idle')
  })
})

describe('VoiceRecorder local speech', () => {
  it('accumulates final results and restarts recognition across pauses', async () => {
    const recognition = fakeRecognition()
    const { recorder, sent } = createRecorder({
      platform: { createSpeechRecognition: () => recognition }
    })
    recorder.provider = 'chrome'

    await recorder.start()
    expect(recorder.stage).toBe('recording')

    recognition.onresult?.({
      resultIndex: 0,
      results: [{ isFinal: true, 0: { transcript: 'hello' } }]
    })
    expect(recorder.transcript).toBe('hello')

    // Chrome ends recognition on a pause; the recorder restarts it.
    recognition.onend?.()
    await Promise.resolve()
    expect(recognition.started).toBe(2)

    recognition.onresult?.({
      resultIndex: 0,
      results: [{ isFinal: true, 0: { transcript: 'there' } }]
    })
    expect(recorder.transcript).toBe('hello there')

    await recorder.stop()
    await Promise.resolve()

    expect(sent).toEqual([{ transcript: 'hello there', ttsEnabled: true, voiceProvider: 'chrome' }])
  })

  it('keeps recording through a no-speech error', async () => {
    const recognition = fakeRecognition()
    const { recorder } = createRecorder({
      platform: { createSpeechRecognition: () => recognition }
    })
    recorder.provider = 'chrome'
    await recorder.start()

    recognition.onerror?.({ error: 'no-speech' })

    expect(recorder.error).toBe('')
    expect(recorder.stage).toBe('recording')
  })

  it('stops on a fatal recognition error without sending', async () => {
    const recognition = fakeRecognition()
    const { recorder, send } = createRecorder({
      platform: { createSpeechRecognition: () => recognition }
    })
    recorder.provider = 'chrome'
    await recorder.start()

    recognition.onerror?.({ error: 'not-allowed' })
    expect(recorder.error).toBe('Microphone access was blocked.')

    recognition.onend?.()
    await Promise.resolve()

    expect(send).not.toHaveBeenCalled()
    expect(recorder.stage).toBe('idle')
  })

  it('aborts the recognition on cancel', async () => {
    const recognition = fakeRecognition()
    const { recorder, send } = createRecorder({
      platform: { createSpeechRecognition: () => recognition }
    })
    recorder.provider = 'chrome'
    await recorder.start()

    await recorder.cancel()

    expect(recognition.aborted).toBe(true)
    expect(send).not.toHaveBeenCalled()
    expect(recorder.stage).toBe('idle')
  })
})

describe('VoiceRecorder local audio', () => {
  it('sends the captured blob with a derived file name', async () => {
    const recording = fakeRecording(new Blob(['abcd']), 'audio/ogg')
    const { recorder, sent } = createRecorder({
      capabilities: { transcription: ['ogg'] },
      platform: { startRecording: () => Promise.resolve(recording) }
    })

    await recorder.toggle()
    expect(recorder.stage).toBe('recording')

    await recorder.toggle()

    expect(recording.stop).toHaveBeenCalled()
    expect(sent).toHaveLength(1)
    expect(sent[0]).toMatchObject({
      voiceProvider: 'anda',
      mimeType: 'audio/ogg',
      fileName: 'chrome_voice_1700000000000.ogg',
      ttsEnabled: true
    })
    expect(recording.disposed.value).toBe(true)
  })

  it('reports an empty capture instead of sending it', async () => {
    vi.stubGlobal('chrome', { i18n: { getMessage: (key: string) => key } })
    const recording = fakeRecording(new Blob([]))
    const { recorder, send } = createRecorder({
      capabilities: { transcription: ['webm'] },
      platform: { startRecording: () => Promise.resolve(recording) }
    })

    await recorder.start()
    await recorder.stop()

    expect(send).not.toHaveBeenCalled()
    expect(recorder.stage).toBe('idle')
    expect(recorder.error).toBe('noVoiceCaptured')
    vi.unstubAllGlobals()
  })

  it('reports a refused microphone', async () => {
    const { recorder } = createRecorder({
      capabilities: { transcription: ['webm'] },
      platform: {
        startRecording: () => Promise.reject(new Error('Permission dismissed'))
      }
    })

    await recorder.start()

    expect(recorder.stage).toBe('idle')
    expect(recorder.error).toContain('Microphone permission was dismissed')
  })

  it('releases the stream on cancel without sending', async () => {
    const recording = fakeRecording(new Blob(['abcd']))
    const { recorder, send } = createRecorder({
      capabilities: { transcription: ['webm'] },
      platform: { startRecording: () => Promise.resolve(recording) }
    })

    await recorder.start()
    await recorder.cancel()

    expect(send).not.toHaveBeenCalled()
    expect(recording.disposed.value).toBe(true)
    expect(recorder.stage).toBe('idle')
  })
})

describe('VoiceRecorder page audio', () => {
  it('sends the captured audio from the page', async () => {
    const { recorder, sent } = createRecorder({
      capabilities: { transcription: ['webm'] },
      page: {
        startAudio: vi.fn(async () => undefined),
        stopAudio: vi.fn(async () => ({
          audioBase64: 'AAA',
          mimeType: 'audio/mp4',
          size: 3
        })),
        cancelAudio: vi.fn(async () => undefined)
      }
    })

    await recorder.start()
    await recorder.stop()

    expect(sent[0]).toMatchObject({
      voiceProvider: 'anda',
      audioBase64: 'AAA',
      mimeType: 'audio/mp4',
      fileName: 'chrome_voice_1700000000000.m4a'
    })
  })

  it('reports when the page produced no audio', async () => {
    vi.stubGlobal('chrome', { i18n: { getMessage: (key: string) => key } })
    const { recorder, send } = createRecorder({
      capabilities: { transcription: ['webm'] },
      page: {
        startAudio: vi.fn(async () => undefined),
        stopAudio: vi.fn(async () => ({}))
      }
    })

    await recorder.start()
    await recorder.stop()

    expect(send).not.toHaveBeenCalled()
    expect(recorder.error).toBe('noVoiceCaptured')
    expect(recorder.stage).toBe('idle')
    vi.unstubAllGlobals()
  })
})

describe('VoiceRecorder.selectProvider', () => {
  it('marks the choice as explicit and clears the error', () => {
    const { recorder } = createRecorder()
    recorder.error = 'stale'

    recorder.selectProvider('chrome')

    expect(recorder.provider).toBe('chrome')
    expect(recorder.providerSelected).toBe(true)
    expect(recorder.error).toBe('')
  })
})

describe('VoiceRecorder live push-to-talk streaming', () => {
  it('streams PCM during push-to-talk, shows live captions, and commits without WAV upload', async () => {
    const append = vi.fn()
    const commit = vi.fn(async () => '实时转写完成')
    const startAudio = vi.fn(async () => undefined)
    let onCaption: ((text: string) => void) | undefined
    let pushFrames: ((chunks: Float32Array[]) => void) | undefined
    const sent: VoiceRecordingInput[] = []
    const recorder = new VoiceRecorder({
      capabilities: () => ({ transcription: ['wav'], daemonTts: [], chromeTts: false }),
      ttsEnabled: () => true,
      send: async (input) => {
        sent.push(input)
      },
      openSpeechInput: (_signal, caption) => {
        onCaption = caption
        return { append, commit }
      },
      // The extension wires a page recorder even when live ASR is enabled.
      page: () => ({ startAudio, stopAudio: async () => ({}) }),
      platform: createPlatform({
        startLivePcm: async (_signal, callbacks) => {
          pushFrames = callbacks.append
          return {
            stop: () => [new Float32Array(320).fill(0.2)],
            dispose: vi.fn()
          }
        }
      })
    })

    await recorder.start()
    expect(recorder.stage).toBe('recording')
    expect(startAudio).not.toHaveBeenCalled()
    pushFrames?.([new Float32Array(320).fill(0.1)])
    expect(append).toHaveBeenCalledOnce()
    onCaption?.('实时转写')
    expect(recorder.transcript).toBe('实时转写')

    await recorder.stop()
    expect(commit).toHaveBeenCalledOnce()
    expect(sent).toEqual([
      {
        voiceProvider: 'anda',
        transcript: '实时转写完成',
        ttsEnabled: true
      }
    ])
    expect(recorder.stage).toBe('idle')
  })

  it('aborts live ASR while waiting for microphone access', async () => {
    const opening = Promise.withResolvers<{ stop(): Float32Array[]; dispose(): void }>()
    const dispose = vi.fn()
    const cancelled = vi.fn()
    const recorder = new VoiceRecorder({
      capabilities: () => ({ transcription: ['wav'], daemonTts: [], chromeTts: false }),
      ttsEnabled: () => false,
      send: vi.fn(),
      openSpeechInput: (signal) => {
        signal.addEventListener('abort', cancelled)
        return { append: vi.fn(), commit: vi.fn() }
      },
      platform: createPlatform({ startLivePcm: () => opening.promise })
    })
    const starting = recorder.start()
    await recorder.cancel()
    expect(cancelled).toHaveBeenCalledOnce()
    opening.resolve({ stop: () => [], dispose })
    await starting
    expect(dispose).toHaveBeenCalledOnce()
    expect(recorder.stage).toBe('idle')
  })

  it('falls back to the page when a live worklet cannot load', async () => {
    const startAudio = vi.fn(async () => undefined)
    const cancelled = vi.fn()
    const recorder = new VoiceRecorder({
      capabilities: () => ({ transcription: ['wav'], daemonTts: [], chromeTts: false }),
      ttsEnabled: () => false,
      send: vi.fn(),
      openSpeechInput: (signal) => {
        signal.addEventListener('abort', cancelled)
        return { append: vi.fn(), commit: vi.fn() }
      },
      page: () => ({ startAudio, stopAudio: async () => ({}) }),
      platform: createPlatform({
        startLivePcm: async () => {
          throw new Error('worklet not supported')
        }
      })
    })
    await recorder.start()
    expect(cancelled).toHaveBeenCalledOnce()
    expect(startAudio).toHaveBeenCalledOnce()
    expect(recorder.stage).toBe('recording')
    await recorder.cancel()
  })

  it('falls back to local 16 kHz mono WAV when live push-to-talk commit returns undefined', async () => {
    const sent: VoiceRecordingInput[] = []
    const recorder = new VoiceRecorder({
      capabilities: () => ({ transcription: ['wav'], daemonTts: [], chromeTts: false }),
      ttsEnabled: () => false,
      send: async (input) => {
        sent.push(input)
      },
      openSpeechInput: () => ({
        append: vi.fn(),
        commit: vi.fn(async () => undefined)
      }),
      platform: createPlatform({
        startLivePcm: async () => ({
          stop: () => [new Float32Array(320).fill(0.25)],
          dispose: vi.fn()
        })
      })
    })

    await recorder.start()
    await recorder.stop()
    expect(sent).toHaveLength(1)
    expect(sent[0]).toMatchObject({
      voiceProvider: 'anda',
      mimeType: 'audio/wav',
      fileName: 'chrome_voice_1700000000000.wav',
      size: 44 + 320 * 2,
      ttsEnabled: false
    })
    expect(sent[0].audioBase64?.length).toBeGreaterThan(0)
  })

  it('aborts an in-flight live push-to-talk commit when cancelled after stop()', async () => {
    let streamSignal: AbortSignal | undefined
    const pendingCommit = Promise.withResolvers<string | undefined>()
    const send = vi.fn(async () => undefined)
    const recorder = new VoiceRecorder({
      capabilities: () => ({ transcription: ['wav'], daemonTts: [], chromeTts: false }),
      ttsEnabled: () => true,
      send,
      openSpeechInput: (signal) => {
        streamSignal = signal
        signal.addEventListener('abort', () => pendingCommit.resolve(undefined), { once: true })
        return {
          append: vi.fn(),
          commit: () => pendingCommit.promise
        }
      },
      platform: createPlatform({
        startLivePcm: async () => ({
          stop: () => [new Float32Array(320).fill(0.2)],
          dispose: vi.fn()
        })
      })
    })

    await recorder.start()
    const stopping = recorder.stop()
    await Promise.resolve()
    expect(streamSignal?.aborted).toBe(false)

    await recorder.cancel()
    expect(streamSignal?.aborted).toBe(true)
    await stopping
    expect(send).not.toHaveBeenCalled()
    expect(recorder.stage).toBe('idle')
  })
})
