import { getMessage } from '$lib/i18n'
import { Document, isMap, isNode, isScalar, isSeq, parseDocument } from 'yaml'
import type { Pair, YAMLMap, YAMLSeq } from 'yaml'
import type { Json } from './api'

export type JsonObject = { [key: string]: Json }

export type FieldKind =
  | 'text'
  | 'secret'
  | 'number'
  | 'boolean'
  | 'select'
  | 'string-list'
  | 'object'

export interface FieldSchema {
  key: string
  label: string
  kind: FieldKind
  options?: string[]
  placeholder?: string
  defaultValue?: string | boolean
  nullable?: boolean
  fields?: FieldSchema[]
  initialValue?: JsonObject
}

type FieldOpts = Omit<FieldSchema, 'key' | 'label' | 'kind'>

function f(
  key: string,
  label: () => string,
  kind: FieldKind = 'text',
  opts: FieldOpts = {}
): FieldSchema {
  return {
    key,
    get label() {
      return label()
    },
    kind,
    ...opts
  }
}

const msg = (text: () => string, fallback = '') => () => text() || fallback

export const runtimeFields: FieldSchema[] = [
  f('addr', msg(() => getMessage('configFieldGatewayAddress'), 'Gateway address'), 'text', {
    placeholder: '127.0.0.1:8042'
  }),
  f('log_level', msg(() => getMessage('configFieldLogLevel'), 'Log level'), 'select', {
    options: ['error', 'warn', 'info', 'debug']
  }),
  f('https_proxy', msg(() => getMessage('configFieldHTTPSProxy'), 'HTTPS proxy'), 'text', {
    nullable: true
  }),
  f('workspaces', msg(() => getMessage('configFieldExtraWorkspaces'), 'Extra workspaces'), 'string-list')
]

export const userFields: FieldSchema[] = [
  f('id', msg(() => getMessage('configFieldUserId'), 'User id'), 'text', { nullable: true }),
  f('pubkey', msg(() => getMessage('configFieldEd25519PublicKey'), 'Ed25519 public key'), 'secret')
]

const apiKeyField = (placeholder?: string) =>
  f('api_key', msg(() => getMessage('configFieldAPIKey'), 'API key'), 'secret', {
    ...(placeholder ? { placeholder } : {})
  })
const apiUrlField = (placeholder?: string) =>
  f('api_url', msg(() => getMessage('configFieldAPIURL'), 'API URL'), 'text', {
    ...(placeholder ? { placeholder } : {})
  })
const modelField = () => f('model', msg(() => getMessage('configFieldModel'), 'Model'), 'text')
const voiceField = () => f('voice', msg(() => getMessage('configFieldVoice'), 'Voice'), 'text')
const speedField = () => f('speed', msg(() => getMessage('configFieldSpeed'), 'Speed'), 'number')
const langCodeField = () =>
  f('language_code', msg(() => getMessage('configFieldLanguageCode'), 'Language code'), 'text')
const langField = (nullable = false) =>
  f('language', msg(() => getMessage('configFieldLanguage'), 'Language'), 'text', { nullable })

export const modelProviderFields: FieldSchema[] = [
  f('family', msg(() => getMessage('configFieldFamily'), 'Family'), 'select', {
    options: ['anthropic', 'openai', 'openai-response', 'gemini']
  }),
  modelField(),
  f('api_base', msg(() => getMessage('configFieldAPIBase'), 'API base'), 'text'),
  apiKeyField(),
  f('auth', () => getMessage('chatgptAuthorization'), 'object', {
    initialValue: { type: 'api_key' },
    fields: [
      f('type', () => getMessage('chatgptAuthorization'), 'select', {
        options: ['api_key', 'chatgpt']
      }),
      f('profile', () => getMessage('chatgptAccount'), 'text')
    ]
  }),
  f('effort', msg(() => getMessage('configFieldEffort'), 'Effort'), 'select', {
    options: ['minimal', 'low', 'medium', 'high']
  }),
  f('context_window', msg(() => getMessage('configFieldContextWindow'), 'Context window'), 'number'),
  f('max_output', msg(() => getMessage('configFieldMaxOutput'), 'Max output'), 'number'),
  f('labels', msg(() => getMessage('configFieldLabels'), 'Labels'), 'string-list'),
  f('stream', msg(() => getMessage('configFieldStream'), 'Stream'), 'boolean'),
  f('disabled', msg(() => getMessage('configFieldDisabled'), 'Disabled'), 'boolean'),
  f('bearer_auth', msg(() => getMessage('configFieldBearerAuth'), 'Bearer auth'), 'boolean')
]

const deepseekTts = {
  api_key: '',
  api_url: 'https://api.deepseek.com/v1/tools/tts',
  voice_id: 'stella',
  filter_markdown: true
}
const deepseekAsr = { api_key: '', api_url: 'https://api.deepseek.com/v1/tools/asr' }
const deepseekSpeechFields = (apiUrl: string): FieldSchema[] => [
  apiKeyField('DEEPSEEK_API_KEY'),
  apiUrlField(apiUrl)
]

export const ttsFields: FieldSchema[] = [
  f('enabled', msg(() => getMessage('configFieldEnabled'), 'Enabled'), 'boolean'),
  f('default_provider', msg(() => getMessage('configFieldDefaultProvider'), 'Default provider'), 'select', {
    options: ['anda_tts', 'edge', 'openai', 'google', 'deepseek', 'stepfun']
  }),
  f('default_format', msg(() => getMessage('configFieldStepFunOutputFormat'), 'StepFun output format'), 'select', {
    options: ['mp3', 'opus', 'wav', 'flac']
  }),
  f('max_text_length', msg(() => getMessage('configFieldMaxTextLength'), 'Max text length'), 'number'),
  f('voice_effort', msg(() => getMessage('configFieldVoiceEffort'), 'Voice reply effort'), 'select', {
    options: ['minimal', 'low', 'medium', 'high', 'max'],
    nullable: true
  })
]

export const ttsProviderSchemas: Record<string, FieldSchema[]> = {
  anda_tts: [
    f('voice', msg(() => getMessage('configFieldVoice'), 'Voice'), 'select', {
      options: ['suqing', 'linxi', 'luchuan'],
      defaultValue: 'suqing'
    }),
    speedField(),
    f('volume', msg(() => getMessage('configFieldVolume'), 'Volume'), 'number'),
    f('filter_markdown', msg(() => getMessage('configFieldMarkdownFilter'), 'Markdown filter'), 'boolean', {
      defaultValue: true
    })
  ],
  edge: [
    f('binary_path', msg(() => getMessage('configFieldBinaryPath'), 'Binary path'), 'text'),
    voiceField()
  ],
  openai: [apiKeyField(), modelField(), speedField(), voiceField()],
  google: [apiKeyField(), langCodeField(), voiceField()],
  deepseek: [
    ...deepseekSpeechFields(deepseekTts.api_url),
    f('voice_id', msg(() => getMessage('configFieldVoice'), 'Voice'), 'select', {
      options: ['stella', 'tide'],
      defaultValue: deepseekTts.voice_id
    }),
    f('filter_markdown', msg(() => getMessage('configFieldMarkdownFilter'), 'Markdown filter'), 'boolean', {
      defaultValue: deepseekTts.filter_markdown
    })
  ],
  stepfun: [
    apiKeyField(),
    apiUrlField(),
    modelField(),
    voiceField(),
    speedField(),
    f('volume', msg(() => getMessage('configFieldVolume'), 'Volume'), 'number'),
    f('instruction', msg(() => getMessage('configFieldInstruction'), 'Instruction'), 'text', {
      nullable: true
    }),
    f('sample_rate', msg(() => getMessage('configFieldSampleRate'), 'Sample rate'), 'number'),
    f('markdown_filter', msg(() => getMessage('configFieldMarkdownFilter'), 'Markdown filter'), 'boolean', {
      nullable: true
    }),
    f('pronunciation_map', msg(() => getMessage('configFieldPronunciationMap'), 'Pronunciation map'), 'object', {
      fields: [
        f('tone', msg(() => getMessage('configFieldToneReplacements'), 'Tone replacements'), 'string-list')
      ]
    })
  ]
}

export const transcriptionFields: FieldSchema[] = [
  f('enabled', msg(() => getMessage('configFieldEnabled'), 'Enabled'), 'boolean'),
  f('default_provider', msg(() => getMessage('configFieldDefaultProvider'), 'Default provider'), 'select', {
    options: ['tinyasr', 'groq', 'openai', 'google', 'deepseek', 'stepfun', 'local_whisper']
  }),
  f('initial_prompt', msg(() => getMessage('configFieldWhisperInitialPrompt'), 'Whisper initial prompt'), 'text', {
    nullable: true
  })
]

const liveAsrUrlField = (placeholder: string) =>
  f('stream_url', msg(() => getMessage('configFieldLiveAsrUrl'), 'Live ASR WebSocket URL (optional)'), 'text', {
    nullable: true,
    placeholder
  })

export const transcriptionProviderSchemas: Record<string, FieldSchema[]> = {
  tinyasr: [
    f('language', msg(() => getMessage('configFieldLanguage'), 'Language'), 'text', {
      placeholder: 'auto',
      defaultValue: 'auto'
    }),
    f('candidate_languages', msg(() => getMessage('configFieldCandidateLanguages'), 'Candidate languages'), 'string-list'),
    f('hotwords', msg(() => getMessage('configFieldHotwords'), 'Hotwords'), 'string-list'),
    f('live', msg(() => getMessage('configFieldLiveCaptions'), 'Live streaming captions'), 'boolean', {
      defaultValue: true
    }),
    f('paragraphing', msg(() => getMessage('configFieldParagraphing'), 'Paragraph formatting'), 'boolean', {
      defaultValue: true
    }),
    f('auto_download', msg(() => getMessage('configFieldAutoDownload'), 'Auto-download models'), 'boolean', {
      defaultValue: true
    }),
    f('base_url', msg(() => getMessage('configFieldURL'), 'URL'), 'text', {
      placeholder: 'https://huggingface.co/TelegramMessenger/TinyASR/resolve/main'
    })
  ],
  deepseek: deepseekSpeechFields(deepseekAsr.api_url),
  groq: [apiKeyField(), apiUrlField(), modelField(), langField(true)],
  openai: [
    apiKeyField(),
    modelField(),
    liveAsrUrlField('wss://api.openai.com/v1/realtime?intent=transcription'),
    f('stream_model', msg(() => getMessage('configFieldLiveAsrModel'), 'Live ASR model'), 'text', {
      placeholder: 'gpt-4o-mini-transcribe'
    }),
    langField(true)
  ],
  google: [apiKeyField(), langCodeField()],
  stepfun: [
    apiKeyField(),
    apiUrlField(),
    liveAsrUrlField('wss://api.stepfun.com/v1/realtime/asr/stream'),
    modelField(),
    langField(),
    f('hotwords', msg(() => getMessage('configFieldHotwords'), 'Hotwords'), 'string-list'),
    f('prompt', msg(() => getMessage('configFieldPrompt'), 'Prompt'), 'text', { nullable: true }),
    f('enable_itn', msg(() => getMessage('configFieldEnableITN'), 'Enable ITN'), 'boolean'),
    f('pcm_codec', msg(() => getMessage('configFieldPCMCodec'), 'PCM codec'), 'text'),
    f('pcm_rate', msg(() => getMessage('configFieldPCMRate'), 'PCM rate'), 'number'),
    f('pcm_bits', msg(() => getMessage('configFieldPCMBits'), 'PCM bits'), 'number'),
    f('pcm_channel', msg(() => getMessage('configFieldPCMChannels'), 'PCM channels'), 'number')
  ],
  local_whisper: [
    f('url', msg(() => getMessage('configFieldURL'), 'URL'), 'text'),
    f('bearer_token', msg(() => getMessage('configFieldBearerToken'), 'Bearer token'), 'secret', {
      nullable: true
    }),
    f('max_audio_bytes', msg(() => getMessage('configFieldMaxAudioBytes'), 'Max audio bytes'), 'number'),
    f('timeout_secs', msg(() => getMessage('configFieldTimeoutSeconds'), 'Timeout seconds'), 'number')
  ]
}

const channelHead = (): FieldSchema[] => [
  f('id', msg(() => getMessage('configFieldID'), 'ID'), 'text', { nullable: true }),
  f('user', msg(() => getMessage('configFieldUserBinding'), 'User binding'), 'text', { nullable: true })
]
const botTokenHead = (): FieldSchema[] => [
  ...channelHead(),
  f('bot_token', msg(() => getMessage('configFieldBotToken'), 'Bot token'), 'secret'),
  f('username', msg(() => getMessage('configFieldUsername'), 'Username'), 'text', { nullable: true })
]
const channelAccess = (): FieldSchema[] => [
  f('allowed_users', msg(() => getMessage('configFieldAllowedUsers'), 'Allowed users'), 'string-list'),
  f('allow_external_users', msg(() => getMessage('configFieldAllowExternalUsers'), 'Allow external users'), 'boolean')
]
const mentionField = () =>
  f('mention_only', msg(() => getMessage('configFieldMentionOnly'), 'Mention only'), 'boolean')
const ackField = () =>
  f('ack_reactions', msg(() => getMessage('configFieldACKReactions'), 'ACK reactions'), 'boolean')

export const channelSchemas: Record<string, FieldSchema[]> = {
  telegram: [...botTokenHead(), ...channelAccess(), mentionField(), ackField()],
  wechat: [
    ...botTokenHead(),
    ...channelAccess(),
    f('route_tag', msg(() => getMessage('configFieldRouteTag'), 'Route tag'), 'number', {
      nullable: true
    })
  ],
  discord: [
    ...botTokenHead(),
    f('guild_id', msg(() => getMessage('configFieldGuildID'), 'Guild ID'), 'text', { nullable: true }),
    ...channelAccess(),
    f('listen_to_bots', msg(() => getMessage('configFieldListenToBots'), 'Listen to bots'), 'boolean'),
    mentionField(),
    ackField()
  ],
  lark: [
    ...channelHead(),
    f('app_id', msg(() => getMessage('configFieldAppID'), 'App ID'), 'text'),
    f('app_secret', msg(() => getMessage('configFieldAppSecret'), 'App secret'), 'secret'),
    f('username', msg(() => getMessage('configFieldUsername'), 'Username'), 'text', { nullable: true }),
    f('verification_token', msg(() => getMessage('configFieldVerificationToken'), 'Verification token'), 'secret', {
      nullable: true
    }),
    f('port', msg(() => getMessage('configFieldWebhookPort'), 'Webhook port'), 'number', {
      nullable: true
    }),
    ...channelAccess(),
    mentionField(),
    f('platform', msg(() => getMessage('configFieldPlatform'), 'Platform'), 'select', {
      options: ['lark', 'feishu']
    }),
    f('receive_mode', msg(() => getMessage('configFieldReceiveMode'), 'Receive mode'), 'select', {
      options: ['websocket', 'webhook']
    }),
    ackField()
  ]
}

export function normalizeConfigDraft(value: Json): JsonObject {
  const draft = cloneJson(asObject(value))
  for (const key of ['model', 'tts', 'transcription', 'channels']) ensureObject(draft, key)
  for (const key of ['users', 'workspaces']) ensureArray(draft, key)
  ensureArray(getObject(draft, 'model'), 'providers')
  const channels = getObject(draft, 'channels')
  for (const channel of Object.keys(channelSchemas)) ensureArray(channels, channel)
  return draft
}

export function asObject(value: Json | undefined): JsonObject {
  return value && typeof value === 'object' && !Array.isArray(value) ? (value as JsonObject) : {}
}

export function getObject(target: JsonObject, key: string, fallback: JsonObject = {}): JsonObject {
  return optionalObject(target, key) ?? fallback
}

export function optionalObject(target: JsonObject, key: string): JsonObject | null {
  const value = target[key]
  return value && typeof value === 'object' && !Array.isArray(value) ? (value as JsonObject) : null
}

export function ensureObject(
  target: JsonObject,
  key: string,
  initialValue: JsonObject = {}
): JsonObject {
  if (!optionalObject(target, key)) target[key] = cloneJson(initialValue)
  return target[key] as JsonObject
}

export function ensureArray(target: JsonObject, key: string): Json[] {
  if (!Array.isArray(target[key])) target[key] = []
  return target[key] as Json[]
}

export function objectArray(target: JsonObject, key: string): JsonObject[] {
  const items = target[key]
  return (Array.isArray(items) ? items : []).filter(
    (item): item is JsonObject => Boolean(item) && typeof item === 'object' && !Array.isArray(item)
  )
}

export function stringValue(target: JsonObject, key: string): string {
  const value = target[key]
  return value == null ? '' : String(value)
}

export function numberValue(target: JsonObject, key: string): string {
  const value = target[key]
  return typeof value === 'number' && Number.isFinite(value) ? String(value) : ''
}

export function stringListValue(target: JsonObject, key: string): string {
  const value = target[key]
  return Array.isArray(value) ? value.map((item) => String(item ?? '')).join('\n') : ''
}

export function setStringValue(
  target: JsonObject,
  key: string,
  value: string,
  nullable = false
): void {
  target[key] = nullable && !value.trim() ? null : value
}

export function setNumberValue(
  target: JsonObject,
  key: string,
  value: string,
  nullable = false
): void {
  const trimmed = value.trim()
  if (!trimmed) {
    target[key] = nullable ? null : 0
    return
  }
  const num = Number(trimmed)
  if (Number.isFinite(num)) target[key] = num
}

export function setStringListValue(target: JsonObject, key: string, value: string): void {
  target[key] = value
    .split(/\r?\n/)
    .map((item) => item.trim())
    .filter(Boolean)
}

export function createModelProvider(): JsonObject {
  return {
    family: 'openai',
    model: '',
    api_base: '',
    api_key: '',
    effort: 'high',
    context_window: 128000,
    max_output: 32000,
    labels: [],
    stream: true,
    disabled: false,
    bearer_auth: false
  }
}

export function createUser(): JsonObject {
  return { id: '', pubkey: '' }
}

const TTS_DEFAULTS: Record<string, JsonObject> = {
  anda_tts: { voice: 'suqing', speed: 1.0, volume: 1.0, filter_markdown: true },
  deepseek: deepseekTts,
  edge: { binary_path: 'edge-tts', voice: 'en-US-AriaNeural' },
  openai: { api_key: '', model: 'tts-1', speed: 1.0, voice: 'alloy' },
  google: { api_key: '', language_code: 'en-US', voice: 'en-US-Standard-A' },
  stepfun: {
    api_key: '',
    api_url: 'https://api.stepfun.com/v1/audio/speech',
    model: 'stepaudio-2.5-tts',
    voice: 'ruyananshi',
    speed: 1.0,
    volume: 1.0,
    instruction: null,
    sample_rate: 24000,
    markdown_filter: null,
    pronunciation_map: { tone: [] }
  }
}

const ASR_DEFAULTS: Record<string, JsonObject> = {
  tinyasr: {
    language: 'auto',
    candidate_languages: [],
    hotwords: [],
    live: true,
    paragraphing: true,
    auto_download: true,
    base_url: 'https://huggingface.co/TelegramMessenger/TinyASR/resolve/main'
  },
  deepseek: deepseekAsr,
  groq: {
    api_key: '',
    api_url: 'https://api.groq.com/openai/v1/audio/transcriptions',
    model: 'whisper-large-v3-turbo',
    language: null,
    language_code: 'en-US'
  },
  openai: {
    api_key: '',
    model: 'whisper-1',
    stream_url: null,
    stream_model: 'gpt-4o-mini-transcribe',
    language: null
  },
  google: { api_key: '', language_code: 'en-US' },
  stepfun: {
    api_key: '',
    api_url: 'https://api.stepfun.com/v1/audio/asr/sse',
    stream_url: null,
    model: 'stepaudio-2.5-asr',
    language: 'zh',
    hotwords: [],
    prompt: null,
    enable_itn: true,
    pcm_codec: 'pcm_s16le',
    pcm_rate: 16000,
    pcm_bits: 16,
    pcm_channel: 1
  },
  local_whisper: {
    url: 'http://127.0.0.1:8001/v1/transcribe',
    bearer_token: null,
    max_audio_bytes: 26214400,
    timeout_secs: 300
  }
}

const CHANNEL_BASE: JsonObject = {
  user: null,
  allowed_users: ['*'],
  allow_external_users: false
}

const CHANNEL_DEFAULTS: Record<string, JsonObject> = {
  telegram: {
    id: 'personal',
    ...CHANNEL_BASE,
    bot_token: '',
    username: 'anda_bot',
    mention_only: false,
    ack_reactions: true
  },
  wechat: {
    id: 'personal',
    ...CHANNEL_BASE,
    bot_token: '',
    username: 'anda-wechat',
    route_tag: null
  },
  discord: {
    id: 'server',
    ...CHANNEL_BASE,
    bot_token: '',
    username: 'anda-discord',
    guild_id: null,
    listen_to_bots: false,
    mention_only: true,
    ack_reactions: true
  },
  lark: {
    id: 'work',
    ...CHANNEL_BASE,
    app_id: '',
    app_secret: '',
    username: 'anda-lark',
    verification_token: null,
    port: null,
    mention_only: true,
    platform: 'lark',
    receive_mode: 'websocket',
    ack_reactions: true
  }
}

export function createTtsProvider(provider: string): JsonObject {
  return cloneJson(TTS_DEFAULTS[provider] ?? {})
}

export function createTranscriptionProvider(provider: string): JsonObject {
  return cloneJson(ASR_DEFAULTS[provider] ?? {})
}

export function createChannel(channel: string): JsonObject {
  return cloneJson(CHANNEL_DEFAULTS[channel] ?? {})
}

export function removeArrayItem(target: JsonObject, key: string, index: number): void {
  ensureArray(target, key).splice(index, 1)
}

export function renderConfigYaml(config: JsonObject, previousSource = ''): string {
  let doc = parseDocument(previousSource)
  if (doc.errors.length > 0 || !isMap(doc.contents)) {
    doc = new Document({}) as typeof doc
  }
  syncMapNode(doc, doc.contents as YAMLMap, config)
  return doc.toString({ lineWidth: 0, flowCollectionPadding: false })
}

export function parseConfigDraft(source: string): JsonObject | null {
  const doc = parseDocument(source)
  if (doc.errors.length > 0 || !isMap(doc.contents)) return null
  try {
    return normalizeConfigDraft(doc.toJS() as Json)
  } catch {
    return null
  }
}

function syncMapNode(doc: Document, map: YAMLMap, json: JsonObject, keepUnknown = true): void {
  if (!keepUnknown) {
    map.items = map.items.filter((pair) => Object.hasOwn(json, pairKey(pair)))
  }
  const pairs = map.items as Pair[]
  for (const [key, value] of Object.entries(json)) {
    const pair = pairs.find((item) => pairKey(item) === key)
    if (!pair) {
      if (!isEmptyDraftValue(value)) map.items.push(doc.createPair(key, value))
      continue
    }
    if (value === null && (isMap(pair.value) || isSeq(pair.value))) {
      map.items.splice(map.items.indexOf(pair), 1)
      continue
    }
    pair.value = syncNode(doc, pair.value, value, keepUnknown)
  }
}

function syncNode(doc: Document, node: unknown, value: Json, keepUnknown = true): unknown {
  if (Array.isArray(value)) {
    if (isSeq(node)) {
      syncSeqNode(doc, node, value)
      return node
    }
    return isNullScalar(node) && isEmptyDraftValue(value) ? node : replaceNode(doc, node, value)
  }
  if (value !== null && typeof value === 'object') {
    if (isMap(node)) {
      syncMapNode(doc, node, value, keepUnknown)
      return node
    }
    return isNullScalar(node) && isEmptyDraftValue(value) ? node : replaceNode(doc, node, value)
  }
  if (isScalar(node)) {
    if (typeof node.value !== typeof value) node.type = undefined
    node.value = value
    return node
  }
  return replaceNode(doc, node, value)
}

function syncSeqNode(doc: Document, seq: YAMLSeq, values: Json[]): void {
  const previous = [...seq.items]
  const used = new Set<number>()
  const matches = values.map((value) => {
    const index = previous.findIndex(
      (node, idx) =>
        !used.has(idx) &&
        JSON.stringify(isNode(node) ? node.toJSON() : node) === JSON.stringify(value)
    )
    if (index >= 0) used.add(index)
    return index
  })
  seq.items = values.map((value, index) => {
    const match = matches[index]
    if (match >= 0) return previous[match]
    if (previous.length === values.length && !used.has(index)) {
      used.add(index)
      return syncNode(doc, previous[index], value, false)
    }
    return doc.createNode(value)
  })
}

function replaceNode(doc: Document, node: unknown, value: Json): unknown {
  const next = doc.createNode(value)
  if (isNode(node)) {
    if (node.commentBefore) next.commentBefore = node.commentBefore
    if (node.comment) next.comment = node.comment
    if (node.spaceBefore) next.spaceBefore = node.spaceBefore
  }
  return next
}

function pairKey(pair: Pair): string {
  return isScalar(pair.key) ? String(pair.key.value) : String(pair.key)
}

function isNullScalar(node: unknown): boolean {
  return node == null || (isScalar(node) && node.value == null)
}

function isEmptyDraftValue(value: Json): boolean {
  if (value === null || value === '') return true
  if (Array.isArray(value)) return value.length === 0
  if (typeof value === 'object') return Object.values(value).every(isEmptyDraftValue)
  return false
}

function cloneJson<T extends Json>(value: T): T {
  return JSON.parse(JSON.stringify(value)) as T
}
