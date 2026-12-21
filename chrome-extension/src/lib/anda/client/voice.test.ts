import { afterEach, describe, expect, it, vi } from 'vitest'

import {
  isAudioResource,
  normalizeCapabilityFormats,
  normalizeVoiceRecordingAudio,
  normalTextForSpeech,
  playAudioArtifact,
  playVoiceTtsPipeline,
  prepareVoiceTtsText,
  splitVoiceTtsText,
  voiceTtsChunkChars
} from './voice'
import { chromeSpeechErrorMessage, preferredRecordingMimeType } from '../composer/voice'

afterEach(() => {
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

it('stops audio and settles pending playback when speech is cancelled', async () => {
  const paused = vi.fn()
  const played = vi.fn().mockResolvedValue(undefined)
  vi.stubGlobal(
    'Audio',
    class {
      onended: (() => void) | null = null
      onerror: (() => void) | null = null
      pause = paused
      play = played
    }
  )
  const controller = new AbortController()
  const playback = playAudioArtifact(
    { tags: [], name: 'test.wav', mime_type: 'audio/wav', blob: 'AAAA' },
    controller.signal
  )
  const rejected = expect(playback).rejects.toMatchObject({ name: 'AbortError' })
  controller.abort()
  await rejected
  expect(paused).toHaveBeenCalledOnce()
  expect(played).toHaveBeenCalledOnce()
})

describe('normalizeCapabilityFormats', () => {
  it('normalizes legacy boolean capabilities and de-duplicates formats', () => {
    expect(normalizeCapabilityFormats(true, ['audio/mp3', 'mp3', 'WAV'])).toEqual(['mp3', 'wav'])
    expect(normalizeCapabilityFormats(false, ['mp3'])).toEqual([])
  })
})

describe('normalizeVoiceRecordingAudio', () => {
  it('returns the original recording when its format is already accepted', async () => {
    await expect(
      normalizeVoiceRecordingAudio(
        {
          audioBase64: 'Zm9v',
          fileName: 'speech.mp3',
          mimeType: 'audio/mpeg',
          ttsEnabled: false
        },
        ['mp3', 'wav']
      )
    ).resolves.toEqual({
      audioBase64: 'Zm9v',
      fileName: 'speech.mp3'
    })
  })

  it('adds an extension when the MIME type identifies an accepted recording', async () => {
    await expect(
      normalizeVoiceRecordingAudio(
        {
          audioBase64: 'Zm9v',
          fileName: 'speech',
          mimeType: 'audio/webm',
          ttsEnabled: false
        },
        ['webm']
      )
    ).resolves.toEqual({
      audioBase64: 'Zm9v',
      fileName: 'speech.webm'
    })
  })

  it('treats audio/mp4 and m4a as aliases for browser recordings', async () => {
    await expect(
      normalizeVoiceRecordingAudio(
        {
          audioBase64: 'Zm9v',
          fileName: 'speech.m4a',
          mimeType: 'audio/mp4',
          ttsEnabled: false
        },
        ['m4a']
      )
    ).resolves.toEqual({
      audioBase64: 'Zm9v',
      fileName: 'speech.m4a'
    })
  })

  it.each([
    { provider: 'Google', formats: ['wav', 'flac'] },
    { provider: 'DeepSeek', formats: ['wav', 'ogg'] }
  ])('converts WebM to 16-bit PCM WAV for $provider', async ({ formats }) => {
    const close = vi.fn(async () => undefined)
    vi.stubGlobal(
      'AudioContext',
      class {
        close = close
        readonly sampleRate: number
        constructor(options?: AudioContextOptions) {
          this.sampleRate = options?.sampleRate ?? 48_000
        }
        async decodeAudioData() {
          return {
            numberOfChannels: 2,
            sampleRate: this.sampleRate,
            length: 2,
            getChannelData: (ch: number) =>
              ch === 0 ? new Float32Array([0.5, -0.5]) : new Float32Array([0.5, -0.5])
          }
        }
      }
    )
    const recording = await normalizeVoiceRecordingAudio(
      {
        audioBase64: 'Zm9v',
        fileName: 'speech.webm',
        mimeType: 'audio/webm;codecs=opus',
        ttsEnabled: false
      },
      formats
    )
    expect(recording.fileName).toBe('speech.wav')
    const bytes = Uint8Array.from(atob(recording.audioBase64), (char) => char.charCodeAt(0))
    expect(new TextDecoder().decode(bytes.subarray(0, 4))).toBe('RIFF')
    expect(new TextDecoder().decode(bytes.subarray(8, 12))).toBe('WAVE')
    const header = new DataView(bytes.buffer)
    expect(header.getUint16(20, true)).toBe(1)
    expect(header.getUint16(22, true)).toBe(1)
    expect(header.getUint32(24, true)).toBe(16000)
    expect(header.getUint16(34, true)).toBe(16)
    expect(bytes.length).toBe(48)
    expect(close).toHaveBeenCalledOnce()
  })

  it('rejects missing audio data before attempting format conversion', async () => {
    vi.stubGlobal('chrome', {
      i18n: {
        getMessage: vi.fn((key: string) => key)
      }
    })

    await expect(
      normalizeVoiceRecordingAudio(
        {
          audioBase64: '   ',
          fileName: 'speech.webm',
          mimeType: 'audio/webm',
          ttsEnabled: false
        },
        ['wav']
      )
    ).rejects.toThrow('audioCaptureMissingData')
  })

  it('rejects unknown audio formats before sending them to the daemon', async () => {
    vi.stubGlobal('chrome', {
      i18n: {
        getMessage: vi.fn((key: string, substitutions?: string[]) =>
          substitutions?.length ? `${key}:${substitutions.join(',')}` : key
        )
      }
    })

    await expect(
      normalizeVoiceRecordingAudio(
        {
          audioBase64: 'Zm9v',
          fileName: 'speech.bin',
          mimeType: 'application/octet-stream',
          ttsEnabled: false
        },
        ['wav']
      )
    ).rejects.toThrow('audioFormatNotSupported:unknown,wav')
  })
})

describe('preferredRecordingMimeType', () => {
  it('uses the browser mp4 recorder for m4a-compatible providers', () => {
    vi.stubGlobal('MediaRecorder', {
      isTypeSupported: vi.fn((type: string) => type === 'audio/mp4')
    })

    expect(preferredRecordingMimeType(['m4a'])).toBe('audio/mp4')
  })
})

describe('chromeSpeechErrorMessage', () => {
  it('uses browser-neutral wording for user-visible speech errors', () => {
    expect(chromeSpeechErrorMessage('permission was not accepted')).toBe(
      'Browser speech permission was not accepted.'
    )
  })
})

describe('prepareVoiceTtsText', () => {
  it('preserves literal symbols after markdown is flattened to plain text', () => {
    expect(prepareVoiceTtsText('Use C# and snake_case with `quoted_name`.')).toBe(
      'Use C# and snake_case with quoted_name.'
    )
  })

  it('reads the words of headings, lists, links and entities but not images', () => {
    expect(
      prepareVoiceTtsText('# Title\n- **bold** [link](https://x.y)\n1. a &amp; b ![chart](c.png)')
    ).toBe('Title\nbold link\na & b')
  })

  it('removes emoji and normalizes em dashes for speech', () => {
    expect(prepareVoiceTtsText('Hello🙂 — world')).toBe('Hello , world')
  })
})

describe('normalTextForSpeech', () => {
  it('strips legacy thinking tags from spoken text', () => {
    expect(normalTextForSpeech('Before<thinking>draft</thinking> after')).toBe('Before after')
    expect(normalTextForSpeech('Before<THINK>unfinished')).toBe('Before')
  })
})

describe('splitVoiceTtsText', () => {
  it('starts at a short clause and grows later segments without losing text', () => {
    const lead = '今天北京天气不错，'
    const text = lead + '建议下午出门时带上雨伞。'.repeat(18)
    const chunks = splitVoiceTtsText(text, voiceTtsChunkChars)
    expect(chunks[0].length).toBeLessThanOrEqual(30)
    expect(chunks[0].endsWith('。')).toBe(true)
    expect(chunks[1].length).toBeLessThanOrEqual(60)
    expect(chunks[2].length).toBeGreaterThan(chunks[0].length)
    expect(chunks.join('')).toBe(text)
  })

  it('keeps English words and decimals together at a preferred boundary', () => {
    const text = 'The measurement today was 123.45 millimeters and is stable.'
    const chunks = splitVoiceTtsText(text, voiceTtsChunkChars)
    expect(chunks.join(' ')).toBe(text)
    expect(chunks.some((part) => part.includes('123.45'))).toBe(true)
    expect(splitVoiceTtsText(text, 0)).toEqual([])
  })

  it('splits long lines on sentence boundaries before the hard limit', () => {
    expect(splitVoiceTtsText('Alpha beta. Gamma delta? Final line.', 20)).toEqual([
      'Alpha beta.',
      'Gamma delta?',
      'Final line.'
    ])
  })

  it('prefers shorter sentence chunks for long spoken replies', () => {
    const sentence = '这是一句用于语音播报的较长内容，包含足够上下文，也适合在这里自然停顿。'
    const chunks = splitVoiceTtsText(sentence.repeat(10), voiceTtsChunkChars)

    expect(chunks.length).toBeGreaterThan(1)
    expect(chunks.every((chunk) => Array.from(chunk).length <= voiceTtsChunkChars)).toBe(true)
    expect(Array.from(chunks[0]).length).toBeLessThanOrEqual(180)
  })
})

describe('playVoiceTtsPipeline', () => {
  it('starts synthesizing the next segment while the current segment is playing', async () => {
    const events: string[] = []
    let finishFirstPlay: (() => void) | undefined
    const synthesize = vi.fn(async (_chunk: string, index: number) => {
      events.push(`synthesize:${index}`)
      return `artifact:${index}`
    })
    const play = vi.fn((artifact: string, index: number) => {
      events.push(`play-start:${index}:${artifact}`)
      if (index === 0) {
        return new Promise<void>((resolve) => {
          finishFirstPlay = () => {
            events.push('play-end:0')
            resolve()
          }
        })
      }
      events.push(`play-end:${index}`)
      return Promise.resolve()
    })

    const pipeline = playVoiceTtsPipeline(['first', 'second'], synthesize, play)
    await Promise.resolve()
    await Promise.resolve()
    await Promise.resolve()

    expect(events).toEqual(['synthesize:0', 'synthesize:1', 'play-start:0:artifact:0'])

    const finish = finishFirstPlay
    if (!finish) {
      throw new Error('first playback did not start')
    }
    finish()
    await pipeline

    expect(events).toEqual([
      'synthesize:0',
      'synthesize:1',
      'play-start:0:artifact:0',
      'play-end:0',
      'play-start:1:artifact:1',
      'play-end:1'
    ])
  })
})

describe('isAudioResource', () => {
  it('detects audio artifacts from the file extension when tags and mime type are missing', () => {
    expect(
      isAudioResource({
        name: 'speech.mp3',
        blob: 'Zm9v',
        tags: []
      })
    ).toBe(true)
  })

  it('remains tolerant of malformed runtime payloads without tags', () => {
    expect(
      isAudioResource({
        name: 'speech.wav',
        blob: 'Zm9v'
      } as any)
    ).toBe(true)
  })
})
