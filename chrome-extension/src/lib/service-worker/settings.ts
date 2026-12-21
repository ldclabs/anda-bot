import type {
  AppearanceTheme,
  ApprovalMode,
  ChromeApi,
  SettingsState,
  SubmitKeyMode
} from './types'
import { getCurrentBrowser } from './chrome'

export const defaultSettings: SettingsState = {
  baseUrl: 'http://127.0.0.1:8042',
  token: '',
  submitKeyMode: 'enter',
  appearanceTheme: 'system',
  approvalMode: 'on_risk'
}

const browserSessionStorageKey = 'browserSessionId'

/**
 * Sent by the worker to the extension's pages when the daemon reports a
 * change for this profile's user, or after its socket reconnects.
 */
export const daemonStateChangedMessageType = 'anda_daemon_state_changed'

/**
 * Sent by the worker to extension pages when the daemon pushes an interim
 * streaming ASR caption update (`voice/asr_delta`).
 */
export const daemonVoiceAsrDeltaMessageType = 'anda_daemon_voice_asr_delta'

export const settingsKeys = [
  'baseUrl',
  'token',
  'submitKeyMode',
  'appearanceTheme',
  'approvalMode'
] as const

export interface SettingsStorage {
  get(keys: string[]): Promise<Partial<SettingsState>>
}

export async function loadSettingsFromStorage(storage: SettingsStorage): Promise<SettingsState> {
  const saved = await storage.get([...settingsKeys])
  return normalizeSettings({ ...defaultSettings, ...saved })
}

export function loadSettings(chromeApi: Pick<ChromeApi, 'storage'>): Promise<SettingsState> {
  return loadSettingsFromStorage(chromeApi.storage.local)
}

const browserSessions = new WeakMap<ChromeApi, Promise<string>>()

/**
 * The stable id this browser profile registers with the daemon. It never
 * changes for a context, so it is resolved once and reused by every caller.
 */
export function browserSession(chromeApi: ChromeApi): Promise<string> {
  let session = browserSessions.get(chromeApi)
  if (!session) {
    session = loadBrowserSession(chromeApi)
    browserSessions.set(chromeApi, session)
    session.catch(() => browserSessions.delete(chromeApi))
  }
  return session
}

async function loadBrowserSession(chromeApi: ChromeApi): Promise<string> {
  const saved = await chromeApi.storage.local.get([browserSessionStorageKey])
  let id = saved.browserSessionId || '0'
  // Regenerate when the stored value is missing, too small, or not numeric (NaN fails the check).
  if (!(parseInt(id, 10) >= 1000)) {
    id = Date.now().toString()
    await chromeApi.storage.local.set({ browserSessionId: id })
  }
  const scope = await browserSessionScope(chromeApi)
  return `browser:${scope}:${id}`
}

async function browserSessionScope(chromeApi: ChromeApi): Promise<string> {
  const browser = await getCurrentBrowser()
  return chromeApi.extension?.inIncognitoContext ? `incognito_${browser}` : browser
}

export function websocketUrl(settings: SettingsState): string {
  const base = trimTrailingSlash(settings.baseUrl)
  const wsBase = base.replace(/^http:/i, 'ws:').replace(/^https:/i, 'wss:')
  return `${wsBase}/ws/engine/default?token=${encodeURIComponent(settings.token)}`
}

export function connectionKey(settings: SettingsState): string {
  return `${trimTrailingSlash(settings.baseUrl)}\n${settings.token}`
}

export function normalizeSettings(settings: SettingsState): SettingsState {
  return {
    baseUrl: trimTrailingSlash(settings.baseUrl.trim() || defaultSettings.baseUrl),
    token: settings.token.trim(),
    submitKeyMode: normalizeSubmitKeyMode(settings.submitKeyMode),
    appearanceTheme: normalizeAppearanceTheme(settings.appearanceTheme),
    approvalMode: normalizeApprovalMode(settings.approvalMode)
  }
}

function normalizeSubmitKeyMode(value: unknown): SubmitKeyMode {
  return value === 'modifier-enter' ? 'modifier-enter' : 'enter'
}

export function normalizeAppearanceTheme(value: unknown): AppearanceTheme {
  return value === 'light' || value === 'dark' ? value : 'system'
}

export function normalizeApprovalMode(value: unknown): ApprovalMode {
  return value === 'request_approval' ||
    value === 'full_access' ||
    value === 'custom' ||
    value === 'on_risk'
    ? value
    : 'on_risk'
}

function trimTrailingSlash(value: string): string {
  return String(value || '').replace(/\/+$/, '')
}

export function errorToMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

export function errorToCode(error: unknown): string | undefined {
  if (!error || typeof error !== 'object') {
    return undefined
  }
  const code = (error as { code?: unknown }).code
  return typeof code === 'string' && code.trim() ? code.trim() : undefined
}

export function errorToError(error: unknown): Error {
  return error instanceof Error ? error : new Error(String(error))
}

export function isTransientWebSocketError(error: unknown): boolean {
  const message = errorToMessage(error).toLowerCase()
  return (
    message.includes('websocket') &&
    (message.includes('timed out') ||
      message.includes('timeout') ||
      message.includes('closed') ||
      message.includes('disconnected') ||
      message.includes('not connected'))
  )
}
