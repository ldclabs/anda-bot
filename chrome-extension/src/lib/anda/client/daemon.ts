import { errorToError } from '$lib/service-worker/settings'
import type {
  ActionApiOutput,
  DaemonModelState,
  ModelState,
  Resource,
  RpcOutput,
  ToolOutput
} from './types'

/**
 * The daemon transport, as seen by the feature modules built on top of it.
 *
 * This is the seam that keeps skills, bookmarks, and everything else off the
 * `chrome.*` surface: the side panel client is the production adapter (it
 * tunnels calls through the service worker's WebSocket), while tests supply a
 * three-line object. A module that takes a `DaemonApi` never needs a fake
 * `chrome` global.
 *
 * Both verbs reject when the daemon reports an error, so callers only handle
 * the success shape. `authorized` is false until a token is configured; calling
 * `rpc` or `toolCall` before then throws.
 */
export interface DaemonApi {
  readonly authorized: boolean

  /** Invokes a daemon JSON-RPC method with positional arguments. */
  rpc<Result>(method: string, tupleArgs: unknown[]): Promise<Result>

  /** Invokes a daemon tool, rejecting when the tool reports an error. */
  toolCall<Result>(
    name: string,
    args: Record<string, unknown>,
    resources?: Resource[],
    meta?: Record<string, unknown>
  ): Promise<ToolOutput<Result>>

  /** Optional subscription to asynchronous streaming ASR caption pushes. */
  onVoiceAsrDelta?(listener: (id: string, text: string) => void): () => void
}

/**
 * Unwraps the `{ output: { result } }` envelope every `*_api` daemon tool
 * returns. Feature modules call this instead of repeating the destructuring at
 * every call site.
 */
export async function apiResult<Result>(
  daemon: DaemonApi,
  name: string,
  args: Record<string, unknown>
): Promise<Result> {
  const {
    output: { result }
  } = await daemon.toolCall<RpcOutput<Result>>(name, args)
  return result
}

/** Same as `apiResult`, but guarantees an array even when the daemon sends null. */
export async function apiResultList<Item>(
  daemon: DaemonApi,
  name: string,
  args: Record<string, unknown>
): Promise<Item[]> {
  const result = await apiResult<Item[] | null | undefined>(daemon, name, args)
  return Array.isArray(result) ? result : []
}

/** Unwraps a cursor-paged `*_api` list into its items plus the next cursor. */
export async function apiResultPage<Item>(
  daemon: DaemonApi,
  name: string,
  args: Record<string, unknown>
): Promise<{ items: Item[]; nextCursor: string | null }> {
  const {
    output: { result, next_cursor }
  } = await daemon.toolCall<RpcOutput<Item[]>>(name, args)
  return { items: result || [], nextCursor: next_cursor || null }
}

/** Shared `tool_call` RPC wrapper with consistent error unwrapping for all clients. */
export async function daemonToolCall<Result>(
  rpc: DaemonApi['rpc'],
  name: string,
  args: Record<string, unknown>,
  resources: Resource[] = [],
  meta?: Record<string, unknown>
): Promise<ToolOutput<Result>> {
  const input: Record<string, unknown> = { name, args, resources }
  if (meta) input.meta = meta
  const result = await rpc<ToolOutput<Result>>('tool_call', [input])
  const error = (result.output as { error?: unknown })?.error
  if (error != null) throw errorToError(error)
  return result
}

export interface ActionResponseInput {
  actionId: string
  approve?: boolean
  choiceId?: string
  choiceText?: string
  remember?: boolean
}

/** Submits a user's approval or choice response through `actions_api`. */
export async function respondDaemonAction(
  daemon: DaemonApi,
  input: ActionResponseInput,
  meta?: Record<string, unknown>
): Promise<ActionApiOutput> {
  const args = {
    type: 'RespondAction',
    action_id: input.actionId,
    approve: input.approve ?? null,
    choice_id: input.choiceId ?? null,
    choice_text: input.choiceText ?? null,
    ...(input.remember ? { remember: true } : {})
  }
  const { output } = meta
    ? await daemon.toolCall<ActionApiOutput>('actions_api', args, [], meta)
    : await daemon.toolCall<ActionApiOutput>('actions_api', args)
  return output
}

export function emptyModelState(): ModelState {
  return { activeModel: null, modelNames: [] }
}

export function normalizeModelState(state: DaemonModelState | null | undefined): ModelState {
  const seen = new Set<string>()
  const modelNames = (Array.isArray(state?.model_names) ? state.model_names : [])
    .map((name) => String(name || '').trim())
    .filter((name) => {
      if (!name || seen.has(name)) return false
      seen.add(name)
      return true
    })
  const activeModel = typeof state?.active_model === 'string' ? state.active_model.trim() : ''
  if (activeModel && !seen.has(activeModel)) modelNames.push(activeModel)
  return {
    activeModel: activeModel || null,
    modelNames
  }
}

export async function fetchDaemonModelState(
  daemon: Pick<DaemonApi, 'rpc'>,
  reload = false
): Promise<ModelState> {
  const state = await daemon.rpc<DaemonModelState>(reload ? 'reload_models' : 'model_names', [])
  return normalizeModelState(state)
}

export async function selectDaemonModel(
  daemon: Pick<DaemonApi, 'rpc'>,
  modelName: string
): Promise<ModelState> {
  const state = await daemon.rpc<DaemonModelState>('set_model', [modelName])
  return normalizeModelState(state)
}
