import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  isElectronRuntime,
  speechRecognitionConstructor,
  speechRecognitionSupported
} from './voice'

class FakeSpeechRecognition {}

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('browser speech recognition support detection', () => {
  it('returns the constructor in standard Chrome runtimes', () => {
    vi.stubGlobal('navigator', {
      userAgent:
        'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36'
    })
    vi.stubGlobal('webkitSpeechRecognition', FakeSpeechRecognition)

    expect(isElectronRuntime()).toBe(false)
    expect(speechRecognitionSupported()).toBe(true)
    expect(speechRecognitionConstructor()).toBe(FakeSpeechRecognition)
  })

  it('disables Chromium webkitSpeechRecognition inside Electron desktop runtimes', () => {
    vi.stubGlobal('navigator', {
      userAgent:
        'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Anda/0.16.7 Chrome/136.0.0.0 Electron/36.0.0 Safari/537.36'
    })
    vi.stubGlobal('webkitSpeechRecognition', FakeSpeechRecognition)

    expect(isElectronRuntime()).toBe(true)
    expect(speechRecognitionSupported()).toBe(false)
    expect(speechRecognitionConstructor()).toBeNull()
  })
})
