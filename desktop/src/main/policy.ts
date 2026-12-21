import { realpath, stat } from 'node:fs/promises'
import { isAbsolute, join, relative, resolve } from 'node:path'
import { workspaceFromCliSource } from '../../../chrome-extension/src/lib/anda/client/workspace'
import type { Preferences } from '../shared/contract'

/**
 * Resolves a folder the workbench (Git and terminals) may open: a saved
 * project, a chat's chosen workspace, or the folder a terminal-started chat's
 * source names (`cli:<path>`), which the chat list carries without a
 * `workspace` of its own. A path the renderer asks for is never enough alone.
 */
export async function authorizeWorkspace(
  path: string,
  preferences: Pick<Preferences, 'projects' | 'chats'>
): Promise<string> {
  if (typeof path !== 'string' || !path || path.length > 8192)
    throw new Error('Choose a workspace first.')
  const allowed = [
    ...new Set(
      [
        ...preferences.projects.map((p) => p.path),
        ...preferences.chats.flatMap((c) => [c.workspace, workspaceFromCliSource(c.source)])
      ].filter((p): p is string => Boolean(p))
    )
  ]
  const resolved = await realpath(path)
  // The panels ask for the path the chat list names; another spelling of an
  // allowed folder (a symlink, a trailing separator) matches by its real path.
  const listed =
    allowed.includes(path) ||
    (await Promise.all(allowed.map((p) => realpath(p).catch(() => '')))).includes(resolved)
  if (!listed || !(await stat(resolved)).isDirectory())
    throw new Error('Select this folder as a project before using the workbench.')
  return resolved
}

/**
 * The folder a file preview resolves its path against: the chat's workspace,
 * or, for a chat without a project, Anda's default workspace
 * (`<ANDA_HOME>/workspace`), where the daemon runs it.
 */
export async function authorizeFileRoot(
  workspace: string | undefined,
  preferences: Pick<Preferences, 'projects' | 'chats'>,
  home: string
): Promise<string> {
  if (workspace) return authorizeWorkspace(workspace, preferences)
  try {
    return await realpath(join(home, 'workspace'))
  } catch {
    throw new Error('Anda’s default workspace was not found.')
  }
}

export function rendererAssetPath(root: string, raw: string): string {
  const url = new URL(raw)
  if (
    url.protocol !== 'anda-app:' ||
    url.hostname !== 'app' ||
    url.port ||
    url.username ||
    url.password
  )
    throw new Error('Invalid application origin')
  const decoded = decodeURIComponent(url.pathname)
  const segments = decoded.split('/').filter(Boolean)
  const path = resolve(root, ...(segments.length ? segments : ['index.html']))
  const child = relative(root, path)
  if (child.startsWith('..') || isAbsolute(child) || decoded.includes(String.fromCharCode(0)))
    throw new Error('Invalid application asset path')
  return path
}

const rpcMethods = new Set([
  'ping',
  'information',
  'capabilities',
  'model_names',
  'set_model',
  'set_approval_mode',
  'reload_models',
  'register_workspace',
  'agent_run',
  'tool_call',
  'voice/open',
  'voice/reply',
  'voice/asr_warm',
  'voice/asr_open',
  'voice/asr_append',
  'voice/asr_commit',
  'voice/asr_cancel',
  'voice/read',
  'voice/cancel',
  'brain_attention',
  'brain_respond',
  'brain_runtime_status',
  'ui_language'
])
const tools = new Set([
  'anda_bot_api',
  'conversations_api',
  'actions_api',
  'skills_api',
  'bookmarks_api',
  'resources_api',
  'transcribe_audio',
  'synthesize_speech',
  'list_cron_jobs',
  'list_cron_runs',
  'create_cron_job',
  'update_cron_job',
  'manage_cron_job'
])
const memoryMethods = new Set([
  'memory_overview',
  'memory_activity',
  'memory_records',
  'memory_record',
  'memory_entity',
  'memory_entity_search',
  'memory_search',
  'memory_watches',
  'memory_watch',
  'memory_watch_cancel',
  'memory_inbox_setup_prepare',
  'memory_inbox_setup_commit',
  'memory_change_prepare',
  'memory_change_commit',
  'memory_change_status',
  'memory_change_discard'
])

export function loopbackBaseUrl(raw: string): string {
  const url = new URL(raw)
  if (
    !['http:', 'https:'].includes(url.protocol) ||
    !['localhost', '127.0.0.1', '[::1]'].includes(url.hostname) ||
    url.username ||
    url.password ||
    url.search ||
    url.hash ||
    url.pathname !== '/'
  ) {
    throw new Error('Desktop requires an authenticated local Anda daemon on a loopback address.')
  }
  return url.origin
}

/** The owner's MCP management; the daemon checks that the caller is the owner. */
const mcpMethods = new Set([
  'mcp_list',
  'mcp_get',
  'mcp_tool_diff',
  'mcp_secrets',
  'mcp_test',
  'mcp_apply',
  'mcp_reconnect',
  'mcp_sign_in',
  'mcp_sign_out',
  'mcp_reload',
  'mcp_import_scan',
  'mcp_import',
  'mcp_registry_search',
  'mcp_events_list',
  'mcp_triggers_list',
  'mcp_trigger_get',
  'mcp_trigger_apply',
  'mcp_resources',
  'mcp_resource_directory',
  'mcp_resource_read'
])

export function validateRpc(method: unknown, params: unknown): asserts params is unknown[] {
  if (
    typeof method !== 'string' ||
    (!rpcMethods.has(method) && !memoryMethods.has(method) && !mcpMethods.has(method))
  )
    throw new Error('RPC method is not available to the desktop UI')
  if (!Array.isArray(params) || params.length > 8) throw new Error('Invalid RPC arguments')
  if (Buffer.byteLength(JSON.stringify(params)) > 32 * 1024 * 1024)
    throw new Error('Request exceeds 32 MiB')
  if (method.startsWith('voice/')) {
    const count =
      method === 'voice/reply' || method === 'voice/asr_open' || method === 'voice/asr_warm'
        ? 0
        : method === 'voice/asr_append'
          ? 2
          : 1
    if (
      params.length !== count ||
      params.some((p) => typeof p !== 'string') ||
      (count === 2 && params[1].length > 42668)
    )
      throw new Error('Invalid voice request')
  }
  if (method === 'tool_call') {
    const input = params[0] as
      { name?: unknown; args?: unknown; meta?: { source?: unknown } } | undefined
    if (
      !input ||
      typeof input.name !== 'string' ||
      !tools.has(input.name) ||
      !input.args ||
      typeof input.args !== 'object'
    )
      throw new Error('Tool is not available to the desktop UI')
    if (input.name === 'actions_api' && String(input.meta?.source || '').includes(':reply_target:'))
      throw new Error('Channel conversations are read-only in the desktop client.')
  }
  if (method === 'agent_run') {
    const input = params[0] as
      { name?: unknown; prompt?: unknown; meta?: { source?: unknown } } | undefined
    if (
      !input ||
      (input.name !== '' && input.name !== undefined) ||
      typeof input.prompt !== 'string'
    )
      throw new Error('Invalid chat submission')
    if (String(input.meta?.source || '').includes(':reply_target:'))
      throw new Error('Channel conversations are read-only. Start a new local chat to respond.')
  }
  if (method === 'set_approval_mode') {
    const input = params[0] as
      { source?: unknown; conversation?: unknown; mode?: unknown } | undefined
    if (
      !input ||
      typeof input.source !== 'string' ||
      !input.source.trim() ||
      !Number.isSafeInteger(input.conversation) ||
      Number(input.conversation) < 0 ||
      !['request_approval', 'on_risk', 'full_access', 'custom'].includes(String(input.mode))
    )
      throw new Error('Invalid approval mode update')
    if (input.source.includes(':reply_target:'))
      throw new Error('Channel conversations are read-only in the desktop client.')
  }
}

export function externalUrl(raw: unknown): string {
  if (typeof raw !== 'string' || raw.length > 8192) throw new Error('Invalid external URL')
  const url = new URL(raw)
  if (!['https:', 'http:', 'mailto:'].includes(url.protocol) || url.username || url.password)
    throw new Error('URL scheme is not allowed')
  return url.href
}

export function navigationSource(raw: string): string | null {
  try {
    const url = new URL(raw)
    if (url.protocol !== 'anda:' || url.hostname !== 'chat' || url.username || url.password)
      return null
    const source = url.searchParams.get('source')
    return source && source.length <= 2048 ? source : null
  } catch {
    return null
  }
}
/** A server offered by `anda://mcp/install?name=<id>&config=<base64url JSON>`. */
export interface McpInstallLink {
  name: string
  /** The decoded configuration, as pretty JSON for the add dialog. */
  config: string
}
/**
 * Reads an MCP install link. The renderer opens it in the add dialog, where the owner checks
 * and saves it: a link never installs anything by itself. Bounded, and the configuration must
 * be a JSON object.
 */
export function mcpInstallLink(raw: string): McpInstallLink | null {
  try {
    const url = new URL(raw)
    if (
      url.protocol !== 'anda:' ||
      url.hostname !== 'mcp' ||
      url.pathname !== '/install' ||
      url.username ||
      url.password
    )
      return null
    const name = (url.searchParams.get('name') || '').trim()
    const encoded = url.searchParams.get('config') || ''
    if (name.length > 128 || !encoded || encoded.length > 32 * 1024) return null
    const base64 = encoded.replace(/-/g, '+').replace(/_/g, '/')
    const config: unknown = JSON.parse(Buffer.from(base64, 'base64').toString('utf8'))
    if (!config || typeof config !== 'object' || Array.isArray(config)) return null
    return { name, config: JSON.stringify(config, null, 2) }
  } catch {
    return null
  }
}
/**
 * Only the application's top-level document may use its audio capability or write the
 * clipboard. Session permission checks and requests share this policy.
 */
export function appPermissionAllowed(
  appId: number,
  requesterId: number | undefined,
  permission: string,
  details: { isMainFrame?: boolean; mediaType?: string; mediaTypes?: string[] }
): boolean {
  if (requesterId !== appId || !details.isMainFrame) return false
  // A check names one media type; a request lists every type it asks for.
  return permission === 'media'
    ? (details.mediaTypes ?? [details.mediaType]).every((type) => type === 'audio')
    : ['speaker-selection', 'clipboard-sanitized-write'].includes(permission)
}
