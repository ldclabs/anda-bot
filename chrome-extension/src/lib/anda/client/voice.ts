import {
  base64ToBytes as base64ToUint8Array,
  bytesToBase64 as uint8ArrayToBase64
} from '$lib/utils/base64'
import { splitLegacyThoughtText } from './conversations'
import { getMessage } from '$lib/i18n'
import MarkdownIt, { type Token } from 'markdown-it'
import type { Resource, VoiceRecordingInput } from './types'

export const voiceTtsChunkChars = 120

type NormalizedVoiceRecording = {
  audioBase64: string
  fileName: string
}

export type VoiceTtsSynthesizer<TArtifact> = (chunk: string, index: number) => Promise<TArtifact>

export type VoiceTtsPlayer<TArtifact> = (artifact: TArtifact, index: number) => Promise<void>

export function normalizeCapabilityFormats(
  value: boolean | string[] | undefined,
  legacyFallback: string[]
): string[] {
  if (Array.isArray(value)) {
    return normalizeAudioFormats(value)
  }
  return value ? normalizeAudioFormats(legacyFallback) : []
}

export async function normalizeVoiceRecordingAudio(
  recording: VoiceRecordingInput,
  acceptedFormats: string[]
): Promise<NormalizedVoiceRecording> {
  const audioBase64 = recording.audioBase64 || ''
  const fileName = recording.fileName?.trim() || 'chrome_voice.webm'
  if (!audioBase64.trim()) {
    throw new Error(getMessage('audioCaptureMissingData'))
  }
  const accepted = normalizeAudioFormats(acceptedFormats)
  const sourceFormat = recordingAudioFormat(fileName, recording.mimeType)
  if (!sourceFormat) {
    throw new Error(
      getMessage('audioFormatNotSupported', ['unknown', accepted.join(', ') || 'none'])
    )
  }

  const acceptedFormat = acceptedAudioFormat(sourceFormat, accepted)
  if (acceptedFormat) {
    return {
      audioBase64,
      fileName: ensureAudioFileExtension(fileName, acceptedFormat)
    }
  }
  if (!accepted.includes('wav')) {
    throw new Error(
      getMessage('audioFormatNotSupported', [sourceFormat, accepted.join(', ') || 'none'])
    )
  }

  const mimeType = recording.mimeType || audioMimeFromName(fileName) || 'audio/webm'
  const sourceBytes = base64ToUint8Array(audioBase64)
  const sourceBlob = new Blob([sourceBytes], { type: mimeType })
  const wavBytes = await audioBlobToWavBytes(sourceBlob)
  return {
    audioBase64: uint8ArrayToBase64(wavBytes),
    fileName: `${fileStem(fileName) || 'chrome_voice'}.wav`
  }
}

function normalizeAudioFormats(formats: string[]): string[] {
  const seen = new Set<string>()
  const normalized: string[] = []
  for (const format of formats) {
    const next = normalizeAudioFormat(format)
    if (next && !seen.has(next)) {
      seen.add(next)
      normalized.push(next)
    }
  }
  return normalized
}

function acceptedAudioFormat(sourceFormat: string, acceptedFormats: string[]): string {
  for (const alias of audioFormatAliases(sourceFormat)) {
    if (acceptedFormats.includes(alias)) {
      return alias
    }
  }
  return ''
}

function audioFormatAliases(format: string): string[] {
  switch (format) {
    case 'm4a':
    case 'mp4':
      return ['mp4', 'm4a']
    case 'mp3':
      return ['mp3', 'mpeg', 'mpga']
    default:
      return [format]
  }
}

function recordingAudioFormat(fileName: string, mimeType?: string): string {
  return normalizeAudioFormat(mimeType || '') || normalizeAudioFormat(fileExtension(fileName))
}

function normalizeAudioFormat(format: string): string {
  const normalized = format.trim().toLowerCase().split(';', 1)[0]
  switch (normalized) {
    case 'audio/webm':
    case 'webm':
      return 'webm'
    case 'audio/ogg':
    case 'audio/oga':
    case 'oga':
    case 'ogg':
      return 'ogg'
    case 'audio/mp4':
    case 'mp4':
      return 'mp4'
    case 'audio/x-m4a':
    case 'm4a':
      return 'm4a'
    case 'audio/mpeg':
    case 'audio/mp3':
    case 'mpeg':
    case 'mpga':
    case 'mp3':
      return 'mp3'
    case 'audio/wav':
    case 'audio/x-wav':
    case 'wav':
      return 'wav'
    case 'audio/flac':
    case 'flac':
      return 'flac'
    case 'audio/opus':
    case 'opus':
      return 'opus'
    case 'audio/pcm':
    case 'audio/l16':
    case 'pcm':
      return 'pcm'
    default:
      return ''
  }
}

function ensureAudioFileExtension(fileName: string, format: string): string {
  const extension = normalizeAudioFormat(fileExtension(fileName))
  if (extension === format) {
    return fileName
  }

  return `${fileStem(fileName) || 'chrome_voice'}.${preferredAudioExtension(format)}`
}

function preferredAudioExtension(format: string): string {
  switch (format) {
    case 'mpeg':
    case 'mpga':
      return 'mp3'
    case 'mp4':
      return 'mp4'
    case 'm4a':
      return 'm4a'
    default:
      return format
  }
}

async function audioBlobToWavBytes(blob: Blob): Promise<Uint8Array> {
  const AudioContextCtor = globalThis.AudioContext
  if (!AudioContextCtor) {
    throw new Error(getMessage('audioConversionFailed'))
  }
  // decodeAudioData resamples to the context rate. Downmixing to 16 kHz mono
  // halves upload size for stereo microphones and fits DeepSeek's 8 MiB limit.
  const context = new AudioContextCtor({ sampleRate: 16_000 })
  try {
    const audioBuffer = await context.decodeAudioData(await blob.arrayBuffer())
    return audioBufferToWavBytes(audioBuffer, { mono: true })
  } catch (error) {
    throw new Error(
      getMessage('wavConversionFailed', [error instanceof Error ? error.message : String(error)])
    )
  } finally {
    await context.close().catch(() => undefined)
  }
}

export function audioBufferToWavBytes(
  audioBuffer: AudioBuffer,
  options?: { mono?: boolean }
): Uint8Array<ArrayBuffer> {
  const sourceChannels = Math.min(audioBuffer.numberOfChannels || 1, 2)
  const channelCount = options?.mono ? 1 : sourceChannels
  const sampleRate = audioBuffer.sampleRate
  const bytesPerSample = 2
  const blockAlign = channelCount * bytesPerSample
  const dataSize = audioBuffer.length * blockAlign
  const bytes = new Uint8Array(44 + dataSize)
  const view = new DataView(bytes.buffer)
  let offset = 0

  const writeString = (value: string) => {
    for (let index = 0; index < value.length; index += 1) {
      view.setUint8(offset, value.charCodeAt(index))
      offset += 1
    }
  }

  writeString('RIFF')
  view.setUint32(offset, 36 + dataSize, true)
  offset += 4
  writeString('WAVE')
  writeString('fmt ')
  view.setUint32(offset, 16, true)
  offset += 4
  view.setUint16(offset, 1, true)
  offset += 2
  view.setUint16(offset, channelCount, true)
  offset += 2
  view.setUint32(offset, sampleRate, true)
  offset += 4
  view.setUint32(offset, sampleRate * blockAlign, true)
  offset += 4
  view.setUint16(offset, blockAlign, true)
  offset += 2
  view.setUint16(offset, bytesPerSample * 8, true)
  offset += 2
  writeString('data')
  view.setUint32(offset, dataSize, true)
  offset += 4

  const channels = Array.from({ length: sourceChannels }, (_unused, index) =>
    audioBuffer.getChannelData(index)
  )
  if (options?.mono && sourceChannels > 1) {
    for (let sampleIndex = 0; sampleIndex < audioBuffer.length; sampleIndex += 1) {
      let sum = 0
      for (let channelIndex = 0; channelIndex < sourceChannels; channelIndex += 1) {
        sum += channels[channelIndex][sampleIndex] || 0
      }
      const sample = Math.max(-1, Math.min(1, sum / sourceChannels))
      view.setInt16(offset, sample < 0 ? sample * 0x8000 : sample * 0x7fff, true)
      offset += bytesPerSample
    }
  } else {
    for (let sampleIndex = 0; sampleIndex < audioBuffer.length; sampleIndex += 1) {
      for (let channelIndex = 0; channelIndex < channelCount; channelIndex += 1) {
        const sample = Math.max(-1, Math.min(1, channels[channelIndex][sampleIndex] || 0))
        view.setInt16(offset, sample < 0 ? sample * 0x8000 : sample * 0x7fff, true)
        offset += bytesPerSample
      }
    }
  }

  return bytes
}

/** Encodes mono Float32 PCM frames directly into a 16-bit WAV without creating
 * a temporary AudioContext or AudioBuffer. */
export function pcmFramesToWavBytes(
  frames: Float32Array[],
  sampleRate: number
): Uint8Array<ArrayBuffer> {
  const totalSamples = frames.reduce((sum, frame) => sum + frame.length, 0)
  const dataSize = totalSamples * 2
  const bytes = new Uint8Array(44 + dataSize)
  const view = new DataView(bytes.buffer)
  let offset = 0
  const writeString = (value: string) => {
    for (let i = 0; i < value.length; i += 1) view.setUint8(offset++, value.charCodeAt(i))
  }
  writeString('RIFF')
  view.setUint32(offset, 36 + dataSize, true)
  offset += 4
  writeString('WAVE')
  writeString('fmt ')
  view.setUint32(offset, 16, true)
  offset += 4
  view.setUint16(offset, 1, true)
  offset += 2
  view.setUint16(offset, 1, true)
  offset += 2
  view.setUint32(offset, sampleRate, true)
  offset += 4
  view.setUint32(offset, sampleRate * 2, true)
  offset += 4
  view.setUint16(offset, 2, true)
  offset += 2
  view.setUint16(offset, 16, true)
  offset += 2
  writeString('data')
  view.setUint32(offset, dataSize, true)
  offset += 4
  for (const frame of frames) {
    for (const raw of frame) {
      const sample = Math.max(-1, Math.min(1, raw))
      view.setInt16(offset, sample < 0 ? sample * 0x8000 : sample * 0x7fff, true)
      offset += 2
    }
  }
  return bytes
}

function fileExtension(fileName: string): string {
  return fileName.includes('.') ? fileName.split('.').pop()?.toLowerCase() || '' : ''
}

function fileStem(fileName: string): string {
  return fileName.includes('.') ? fileName.slice(0, fileName.lastIndexOf('.')) : fileName
}

export function isAudioResource(resource: Resource): boolean {
  const tags = Array.isArray(resource.tags) ? resource.tags : []
  return (
    tags.some((tag) => tag.toLowerCase() === 'audio') ||
    Boolean(resource.mime_type?.toLowerCase().startsWith('audio/')) ||
    Boolean(audioMimeFromName(resource.name))
  )
}

export async function playAudioArtifact(resource: Resource, signal?: AbortSignal): Promise<void> {
  if (!resource.blob) {
    throw new Error('Audio artifact is missing inline data.')
  }
  const mimeType = resource.mime_type || audioMimeFromName(resource.name) || 'audio/mpeg'
  // The daemon sends `b64:`-prefixed base64url, which a data: URL cannot carry.
  const url = URL.createObjectURL(new Blob([base64ToUint8Array(resource.blob)], { type: mimeType }))
  const audio = new Audio(url)
  await new Promise<void>((resolve, reject) => {
    let settled = false
    const settle = (error?: unknown) => {
      if (settled) {
        return
      }
      settled = true
      URL.revokeObjectURL(url)
      signal?.removeEventListener('abort', abort)
      audio.onended = null
      audio.onerror = null
      if (error) {
        reject(error instanceof Error ? error : new Error(String(error)))
      } else {
        resolve()
      }
    }
    const abort = () => {
      audio.pause()
      settle(new DOMException('Speech stopped', 'AbortError'))
    }
    if (signal?.aborted) {
      abort()
      return
    }
    signal?.addEventListener('abort', abort, { once: true })
    audio.onended = () => settle()
    audio.onerror = () => settle(new Error(getMessage('audioPlaybackFailed')))
    void audio.play().catch(settle)
  })
}

function audioMimeFromName(name: string): string | null {
  const extension = name.includes('.') ? name.split('.').pop()?.toLowerCase() : ''
  switch (extension) {
    case 'flac':
      return 'audio/flac'
    case 'm4a':
    case 'mp4':
      return 'audio/mp4'
    case 'ogg':
    case 'oga':
      return 'audio/ogg'
    case 'opus':
      return 'audio/opus'
    case 'wav':
      return 'audio/wav'
    case 'webm':
      return 'audio/webm'
    case 'mp3':
    case 'mpeg':
    case 'mpga':
      return 'audio/mpeg'
    default:
      return null
  }
}

// Speech only needs the words, so this parser carries none of the chat
// renderer's KaTeX or Prism plugins (which also kept them out of every bundle
// that imports the client).
const speechMarkdown = new MarkdownIt({ html: false, linkify: false, typographer: false })

/** The readable text of one markdown line: no markers, links, or images. */
function markdownLineText(line: string): string {
  const parts: string[] = []
  const collect = (tokens: Token[]) => {
    for (const token of tokens) {
      if (token.type === 'image') continue
      if (token.children) collect(token.children)
      else if (['text', 'code_inline', 'code_block', 'fence'].includes(token.type))
        parts.push(token.content)
      else if (token.type === 'softbreak' || token.type === 'hardbreak') parts.push(' ')
    }
  }
  collect(speechMarkdown.parse(line, {}))
  return parts.join('')
}

export function prepareVoiceTtsText(text: string): string {
  return text
    .split(/\r?\n/)
    .map(markdownLineText)
    .map((line) =>
      Array.from(line)
        .map(normalizeVoiceTtsCharacter)
        .filter((character): character is string => Boolean(character))
        .join('')
        .replace(/\s+/g, ' ')
        .trim()
    )
    .filter(Boolean)
    .join('\n')
}

export function normalTextForSpeech(text: string | undefined): string {
  if (!text) return ''
  return splitLegacyThoughtText(text)
    .text.replace(/<think(?:ing)?\b[\s\S]*$/i, '')
    .trim()
}

function normalizeVoiceTtsCharacter(character: string): string | null {
  const codePoint = character.codePointAt(0) || 0
  if (
    codePoint === 0x200d ||
    codePoint === 0xfe0e ||
    codePoint === 0xfe0f ||
    (codePoint >= 0x2600 && codePoint <= 0x27bf) ||
    (codePoint >= 0x1f000 && codePoint <= 0x1faff) ||
    (codePoint >= 0xe0020 && codePoint <= 0xe007f)
  ) {
    return null
  }
  if (character === '\r' || character === '\u00a0') {
    return ' '
  }
  if (codePoint === 0x2013 || codePoint === 0x2014) {
    return ','
  }
  return character
}

/** A short first phrase reduces time to first audio. Let later segments
 * grow so we don't pay a request (and reset prosody) for every clause. */
export function splitVoiceTtsText(text: string, maxChars: number): string[] {
  if (maxChars < 1) return []
  const chars = Array.from(text.trim())
  const chunks: string[] = []
  let start = 0
  while (start < chars.length) {
    const limit = Math.min(maxChars, chunks.length === 0 ? 30 : chunks.length === 1 ? 60 : 120)
    const end = Math.min(chars.length, start + limit)
    const minimum = Math.min(Math.ceil(limit / 2), chunks.length ? 60 : 12)
    let cut = end
    let sentence = false
    let soft = 0
    let space = 0
    for (let i = start; i < end; i++) {
      const c = chars[i]
      const next = chars[i + 1] || ''
      if (/\s/u.test(c)) space = i + 1
      if (/[.,]/.test(c) && /[a-zA-Z0-9]/.test(next)) continue
      if (/[。！？.!?\n]/u.test(c) && i + 1 - start >= minimum) {
        cut = i + 1
        sentence = true
        break
      }
      if (/[，、,；;：:。！？.!?\n]/u.test(c)) soft = i + 1
    }
    if (!sentence && end < chars.length) {
      if (soft - start >= Math.min(minimum, 8)) cut = soft
      else if (space > start) cut = space
      else {
        // A long English word or number may cross the preferred limit.
        while (
          cut < chars.length &&
          cut - start < maxChars &&
          /[a-zA-Z0-9.]/.test(chars[cut - 1]) &&
          /[a-zA-Z0-9.]/.test(chars[cut])
        )
          cut++
      }
    }
    const chunk = chars.slice(start, cut).join('').trim()
    if (chunk) chunks.push(chunk)
    start = cut
    while (start < chars.length && /\s/u.test(chars[start])) start++
  }
  return chunks
}

export async function playVoiceTtsPipeline<TArtifact>(
  chunks: string[],
  synthesize: VoiceTtsSynthesizer<TArtifact>,
  play: VoiceTtsPlayer<TArtifact>
): Promise<void> {
  if (!chunks.length) {
    return
  }

  let current = await synthesize(chunks[0], 0)
  for (let index = 1; index < chunks.length; index += 1) {
    const next = synthesize(chunks[index], index)
    next.catch(() => undefined)
    await play(current, index - 1)
    current = await next
  }
  await play(current, chunks.length - 1)
}
