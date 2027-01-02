import { getMessage } from '$lib/i18n'
import type {
  ActionApiOutput,
  ChatAttachment,
  ChatAction,
  ChatActionChoice,
  ChatActionDetail,
  ChatMessage,
  ChatToolCall,
  ContentPart,
  Conversation,
  ExternalUserMessageInfo,
  Json,
  Message,
  MessageGroup,
  Resource
} from './types'

export type NormalizedMessageCache = WeakMap<
  Message,
  {
    conversation: number
    index: number
    noticeKind?: ChatMessage['noticeKind']
    messages: ChatMessage[]
  }
>

export function conversationToGroup(
  conversation: Conversation,
  cache?: NormalizedMessageCache
): MessageGroup {
  const messages = mergeRepeatedActionMessages(
    (conversation.messages || []).flatMap((message, index) => {
      const noticeKind = conversationNoticeKind(conversation, index)
      const cached = cache?.get(message)
      if (
        cached?.conversation === conversation._id &&
        cached.index === index &&
        cached.noticeKind === noticeKind
      )
        return cached.messages
      const messages = normalizeMessages(message, {
        conversation: conversation._id,
        index,
        fallbackTimestamp: conversation.updated_at,
        noticeKind
      })
      cache?.set(message, { conversation: conversation._id, index, noticeKind, messages })
      return messages
    })
  )

  if (conversation.status === 'failed') {
    const text = failureReasonMessage(conversation.failed_reason)
    messages.push({
      id: `m-${conversation._id}-failed`,
      conversation: conversation._id,
      role: 'system',
      text,
      timestamp: conversation.updated_at || Date.now()
    })
  }

  return {
    _id: conversation._id,
    status: conversation.status,
    ancestors: conversation.ancestors || [],
    createdAt: conversation.created_at,
    updatedAt: conversation.updated_at,
    messages,
    current: false
  }
}

/** The engine seeds a compacted child with an assistant handoff and records
 * automatic compaction as a runtime prompt followed by its summary. Use that
 * structure, never keywords in ordinary user/assistant prose. */
export function conversationNoticeKind(
  conversation: Conversation,
  index: number
): ChatMessage['noticeKind'] {
  const raw = conversation.messages?.[index]
  if (raw?.role !== 'assistant' || raw.name) return undefined
  if (index === 0 && conversation.ancestors?.length) return 'handoff'
  const previous = conversation.messages?.[index - 1]
  if (previous?.role !== 'user' || (previous.name && previous.name !== '$system')) return undefined
  const content = previous.content as ContentPart[] | string
  const parts = typeof content === 'string' ? [content] : content
  if (
    parts.length &&
    parts.every((part) => {
      const text = typeof part === 'string' ? part : part.type === 'Text' ? part.text : ''
      return /^\[\$system:\s*kind=\\?"(?:context )?compaction\\?"\]/.test(text.trimStart())
    })
  )
    return 'compact'
  return undefined
}

export function applyActionResponseToGroups(
  groups: MessageGroup[],
  output: ActionApiOutput,
  fallbackRespondedAt = Date.now()
): MessageGroup[] {
  let changed = false
  const nextGroups = groups.map((group) => {
    if (output.conversation && group._id !== output.conversation) {
      return group
    }

    let groupChanged = false
    const messages = group.messages.map((message) => {
      if (!message.actions?.some((action) => action.id === output.action_id)) {
        return message
      }

      groupChanged = true
      return {
        ...message,
        actions: message.actions.map((action) =>
          action.id === output.action_id
            ? {
                ...action,
                status: output.status,
                response: output.response,
                respondedAt: output.responded_at || fallbackRespondedAt
              }
            : action
        )
      }
    })

    if (!groupChanged) {
      return group
    }
    changed = true
    return {
      ...group,
      updatedAt: Math.max(group.updatedAt || 0, output.responded_at || fallbackRespondedAt),
      messages
    }
  })

  return changed ? nextGroups : groups
}

export function mergeRepeatedActionMessages(messages: ChatMessage[]): ChatMessage[] {
  const actionIndex = new Map<string, { messageIndex: number; actionIndex: number }>()
  const output: ChatMessage[] = []

  for (const message of messages) {
    if (!message.actions?.length) {
      output.push(message)
      continue
    }

    let removedDuplicateAction = false
    const keptActions: ChatAction[] = []
    for (const action of message.actions) {
      const existing = actionIndex.get(action.id)
      if (existing) {
        mergeActionIntoOutput(output, existing, action)
        removedDuplicateAction = true
        continue
      }

      actionIndex.set(action.id, {
        messageIndex: output.length,
        actionIndex: keptActions.length
      })
      keptActions.push(action)
    }

    if (!removedDuplicateAction) {
      output.push(message)
      continue
    }

    if (!keptActions.length && isActionOnlyMessage(message)) {
      continue
    }

    output.push({
      ...message,
      actions: keptActions.length ? keptActions : undefined
    })
  }

  return output
}

export function mergeKnownActionState(
  group: MessageGroup,
  previous: MessageGroup | undefined
): void {
  if (!previous) {
    return
  }

  const knownActions = new Map<string, ChatAction>()
  for (const message of previous.messages) {
    for (const action of message.actions || []) {
      const known = knownActions.get(action.id)
      knownActions.set(action.id, known ? mergeChatAction(known, action) : action)
    }
  }
  if (!knownActions.size) {
    return
  }

  let changed = false
  group.messages = group.messages.map((message) => {
    if (!message.actions?.length) {
      return message
    }

    let messageChanged = false
    const actions = message.actions.map((action) => {
      const known = knownActions.get(action.id)
      if (!known) {
        return action
      }

      messageChanged = true
      return shouldPreferKnownActionState(action, known)
        ? mergeChatAction(action, known)
        : mergeChatAction(known, action)
    })

    if (!messageChanged) {
      return message
    }
    changed = true
    return { ...message, actions }
  })

  if (changed) {
    group.messages = mergeRepeatedActionMessages(group.messages)
  }
}

function mergeActionIntoOutput(
  output: ChatMessage[],
  existing: { messageIndex: number; actionIndex: number },
  incoming: ChatAction
): void {
  const message = output[existing.messageIndex]
  const action = message?.actions?.[existing.actionIndex]
  if (!message || !action) {
    return
  }

  const actions = [...message.actions!]
  actions[existing.actionIndex] = mergeChatAction(action, incoming)
  output[existing.messageIndex] = { ...message, actions }
}

function mergeChatAction(base: ChatAction, incoming: ChatAction): ChatAction {
  return {
    ...base,
    ...incoming,
    tool: incoming.tool ?? base.tool,
    title: incoming.title || base.title,
    message: incoming.message ?? base.message,
    summary: incoming.summary || base.summary,
    details: incoming.details?.length ? incoming.details : base.details,
    approval: incoming.approval ?? base.approval,
    command: incoming.command || base.command,
    workspace: incoming.workspace || base.workspace,
    background: incoming.background ?? base.background,
    choices: incoming.choices?.length ? incoming.choices : base.choices,
    response: incoming.response ?? base.response,
    createdAt: incoming.createdAt ?? base.createdAt,
    expiresAt: incoming.expiresAt ?? base.expiresAt,
    respondedAt: incoming.respondedAt ?? base.respondedAt,
    payload: { ...base.payload, ...incoming.payload }
  }
}

function shouldPreferKnownActionState(current: ChatAction, known: ChatAction): boolean {
  if (!actionHasResponse(known)) {
    return false
  }
  if (!actionHasResponse(current)) {
    return true
  }
  return Boolean(
    known.respondedAt && current.respondedAt && known.respondedAt > current.respondedAt
  )
}

function actionHasResponse(action: ChatAction): boolean {
  return (
    action.status !== 'pending' || action.response !== undefined || action.respondedAt !== undefined
  )
}

function isActionOnlyMessage(message: ChatMessage): boolean {
  return Boolean(
    !message.text.trim() &&
    !message.thinkingText?.trim() &&
    !message.tools?.length &&
    !message.attachments?.length &&
    message.actions?.length
  )
}

export function failureReasonMessage(reason?: string | null): string {
  const trimmed = reason?.trim()
  return trimmed
    ? getMessage('conversationFailed', [trimmed])
    : getMessage('conversationFailedNoReason')
}

export function normalizeMessage(
  raw: Message,
  context: { conversation: number; index: number; fallbackTimestamp?: number }
): ChatMessage | null {
  return normalizeMessages(raw, context)[0] || null
}

export function normalizeMessages(
  raw: Message,
  context: {
    conversation: number
    index: number
    fallbackTimestamp?: number
    noticeKind?: ChatMessage['noticeKind']
  }
): ChatMessage[] {
  const attachments = resourcesToAttachments(messageResources(raw))
  const content = contentToMessageContent(raw.content, {
    hideSystemRuntimeText: Boolean(raw.name?.startsWith('$') && attachments.length > 0)
  })
  const externalUser = content.externalUser || externalUserFromName(raw.name)
  const noticeKind =
    raw.role === 'assistant' && !externalUser
      ? raw.name === 'supervisor_agent'
        ? 'goal'
        : context.noticeKind
      : undefined
  if (
    raw.name?.startsWith('$') &&
    attachments.length === 0 &&
    content.actions.length === 0 &&
    !externalUser &&
    !content.runtimeToolText
  ) {
    return []
  }
  if (
    !content.text &&
    !content.thinkingText &&
    !content.runtimeToolText &&
    content.tools.length === 0 &&
    attachments.length === 0 &&
    content.actions.length === 0
  ) {
    return []
  }
  const timestamp = raw.timestamp || context.fallbackTimestamp || Date.now()
  // The id must stay stable across poll ticks: `fallbackTimestamp` follows
  // `conversation.updated_at`, so embedding it would regenerate every message
  // id on each delta and force keyed re-renders, scroll jumps, and lost
  // expanded-details state.
  const baseId = `m-${context.conversation}-${context.index}`
  const messages: ChatMessage[] = []
  if (
    content.text ||
    content.thinkingText ||
    content.tools.length > 0 ||
    attachments.length > 0 ||
    content.actions.length > 0
  ) {
    messages.push({
      id: baseId,
      conversation: context.conversation,
      role: externalUser ? 'external_user' : noticeKind ? 'tool' : raw.role,
      text: noticeKind ? '' : content.text,
      externalUser,
      thinkingText: noticeKind
        ? [content.text, content.thinkingText].filter(Boolean).join('\n\n')
        : content.thinkingText,
      noticeKind,
      tools: content.tools.length ? content.tools : undefined,
      attachments: attachments.length ? attachments : undefined,
      actions: content.actions.length ? content.actions : undefined,
      timestamp
    })
  }

  if (content.runtimeToolText) {
    messages.push({
      id: `${baseId}-tool`,
      conversation: context.conversation,
      role: 'tool',
      text: '',
      thinkingText: content.runtimeToolText,
      timestamp
    })
  }

  return messages
}

function contentToMessageContent(
  content: ContentPart[] | string,
  options: { hideSystemRuntimeText?: boolean } = {}
): {
  text: string
  thinkingText: string
  runtimeToolText?: string
  externalUser?: ExternalUserMessageInfo
  tools: ChatToolCall[]
  actions: ChatAction[]
} {
  const parts: Array<ContentPart | string> =
    typeof content === 'string' ? [content] : Array.isArray(content) ? content : []
  const textParts: string[] = []
  const thinkingParts: string[] = []
  const runtimeToolParts: string[] = []
  const tools: ChatToolCall[] = []
  const actions: ChatAction[] = []
  let externalUser: ExternalUserMessageInfo | undefined

  for (const part of parts) {
    if (typeof part === 'string' || part.type === 'Text') {
      const text = typeof part === 'string' ? part : part.text
      const ext = parseExternalUserPrompt(text)
      if (ext) {
        externalUser ||= ext.externalUser
        if (ext.body) textParts.push(ext.body)
      } else if (isSystemRuntimeText(text)) {
        if (!options.hideSystemRuntimeText) runtimeToolParts.push(text.trim())
      } else {
        const split = splitLegacyThoughtText(text)
        if (split.text) textParts.push(split.text)
        if (split.thinkingText) thinkingParts.push(split.thinkingText)
      }
      continue
    }
    if (part.type === 'Reasoning') thinkingParts.push(part.text)
    else if (part.type === 'ToolOutput')
      tools.push({ callId: part.callId, name: part.name, output: part.output ?? null })
    else if (part.type === 'ToolCall')
      tools.push({ callId: part.callId, name: part.name, args: part.args })
    else if (part.type === 'Action') actions.push(normalizeAction(part))
  }

  const runtimeToolText = runtimeToolParts.filter(Boolean).join('\n\n---\n\n').trim()
  return {
    text: textParts.filter(Boolean).join('\n\n').trim(),
    thinkingText: thinkingParts.filter(Boolean).join('\n\n').trim(),
    runtimeToolText: typeof content === 'string' ? runtimeToolText || undefined : runtimeToolText,
    externalUser,
    tools,
    actions
  }
}

const asRecord = (v: unknown): Record<string, unknown> | null =>
  v && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : null
const stringFromJson = (v: unknown): string | undefined =>
  typeof v === 'string' && v.trim() ? v : undefined
const nullableStringFromJson = (v: unknown): string | null | undefined =>
  v === null ? null : stringFromJson(v)
const numberFromJson = (v: unknown): number | undefined =>
  typeof v === 'number' && Number.isFinite(v) ? v : undefined
const booleanFromJson = (v: unknown): boolean | undefined =>
  typeof v === 'boolean' ? v : undefined

function jsonFromUnknown(value: unknown): Json {
  if (value === null || ['string', 'number', 'boolean'].includes(typeof value)) return value as Json
  if (Array.isArray(value)) return value.map(jsonFromUnknown)
  const rec = asRecord(value)
  return rec
    ? Object.fromEntries(Object.entries(rec).map(([k, v]) => [k, jsonFromUnknown(v)]))
    : null
}

function normalizeAction(part: Extract<ContentPart, { type: 'Action' }>): ChatAction {
  const payload = part.payload || {}
  const toolRec = asRecord(payload.tool)
  const toolName = typeof payload.tool === 'string' ? payload.tool : stringFromJson(toolRec?.name)
  const approvalRec = asRecord(payload.approval)
  const details = Array.isArray(payload.details)
    ? payload.details.flatMap((item): ChatActionDetail[] => {
        const raw = asRecord(item)
        const label = stringFromJson(raw?.label)
        return raw && label
          ? [{ label, value: jsonFromUnknown(raw.value), format: nullableStringFromJson(raw.format) }]
          : []
      })
    : []
  const choices = Array.isArray(payload.choices)
    ? payload.choices.flatMap((item): ChatActionChoice[] => {
        const raw = asRecord(item)
        const id = stringFromJson(raw?.id)
        const label = stringFromJson(raw?.label)
        const inputRec = asRecord(raw?.input)
        return raw && id && label
          ? [
              {
                id,
                label,
                value: nullableStringFromJson(raw.value),
                description: nullableStringFromJson(raw.description),
                input: inputRec
                  ? {
                      placeholder: nullableStringFromJson(inputRec.placeholder),
                      required: booleanFromJson(inputRec.required) ?? false,
                      multiline: booleanFromJson(inputRec.multiline) ?? false
                    }
                  : undefined,
                url: nullableStringFromJson(raw.url)
              }
            ]
          : []
      })
    : []

  return {
    id: stringFromJson(payload.id) || part.name,
    name: part.name,
    kind: stringFromJson(payload.kind),
    status: stringFromJson(payload.status) || 'pending',
    tool: toolName
      ? { name: toolName, ...(toolRec ? { label: nullableStringFromJson(toolRec.label) } : {}) }
      : undefined,
    title: stringFromJson(payload.title),
    message: nullableStringFromJson(payload.message),
    summary: stringFromJson(payload.summary),
    details: details.length ? details : undefined,
    approval: approvalRec
      ? {
          approveLabel: nullableStringFromJson(approvalRec.approve_label ?? approvalRec.approveLabel),
          denyLabel: nullableStringFromJson(approvalRec.deny_label ?? approvalRec.denyLabel),
          rememberLabel: nullableStringFromJson(approvalRec.remember_label ?? approvalRec.rememberLabel)
        }
      : undefined,
    command: stringFromJson(payload.command),
    workspace: stringFromJson(payload.workspace),
    background: booleanFromJson(payload.background),
    choices: choices.length ? choices : undefined,
    response: payload.response,
    createdAt: numberFromJson(payload.created_at),
    expiresAt: numberFromJson(payload.expires_at),
    respondedAt: numberFromJson(payload.responded_at),
    payload
  }
}

function messageResources(raw: Message): Resource[] {
  return Array.isArray(raw.content)
    ? raw.content.flatMap((part) => {
        if (typeof part === 'string' || part.type !== 'Resource') return []
        const { type: _type, ...resource } = part
        return [resource]
      })
    : []
}

function resourcesToAttachments(resources: Resource[]): ChatAttachment[] {
  return resources.map((resource, index) => {
    const name =
      resource.name?.trim() || resource.uri?.trim() || `resource-${resource._id || index + 1}`
    return {
      id: resource._id ? `resource-${resource._id}` : `${name}-${resource.size || 0}-${index}`,
      name,
      type: resource.mime_type,
      size: resource.size,
      resource
    }
  })
}

function isSystemRuntimeText(text: string): boolean {
  return text.trimStart().startsWith('[$system:')
}

function parseExternalUserPrompt(
  text: string
): { externalUser: ExternalUserMessageInfo; body: string } | null {
  const trimmed = text.trimStart()
  if (!trimmed.startsWith('[$external_user:')) {
    return null
  }

  const headerEnd = trimmed.indexOf(']')
  if (headerEnd < 0) {
    return null
  }

  const header = trimmed.slice('[$external_user:'.length, headerEnd)
  const bodyText = trimmed.slice(headerEnd + 1).trim()
  return {
    externalUser: parseExternalUserHeader(header),
    body: extractExternalUserBody(bodyText)
  }
}

function parseExternalUserHeader(header: string): ExternalUserMessageInfo {
  const externalUser: ExternalUserMessageInfo = {}
  const fieldPattern = /(\w+)\s*=\s*("(?:\\.|[^"\\])*"|[^,\s]+)/g
  for (const match of header.matchAll(fieldPattern)) {
    const key = match[1]
    const value = decodeQuotedString(match[2] || '').trim()
    if (!value) {
      continue
    }
    if (key === 'channel' || key === 'sender' || key === 'space') {
      externalUser[key] = value
    }
  }
  return externalUser
}

function extractExternalUserBody(text: string): string {
  const separator = text.lastIndexOf('\n\n')
  const body = (separator >= 0 ? text.slice(separator + 2) : text).trim()
  return decodeQuotedString(body).trim()
}

export function decodeQuotedString(value: string): string {
  const trimmed = value.trim()
  if (trimmed.length >= 2 && trimmed.startsWith('"') && trimmed.endsWith('"')) {
    try {
      return JSON.parse(trimmed)
    } catch (_error) {
      return trimmed.slice(1, -1).replace(/\\"/g, '"').replace(/\\\\/g, '\\')
    }
  }
  return trimmed
}

function externalUserFromName(name: string | undefined): ExternalUserMessageInfo | undefined {
  const trimmed = name?.trim()
  if (!trimmed?.startsWith('$external_user')) {
    return undefined
  }

  const externalUser: ExternalUserMessageInfo = {}
  const scopeMatch = trimmed.match(/^\$external_user:(.+)$/)
  if (scopeMatch?.[1]) {
    externalUser.scope = decodeQuotedString(scopeMatch[1])
  }
  return externalUser
}

export function splitLegacyThoughtText(content: string): { text: string; thinkingText: string } {
  const thinkingParts: string[] = []
  const text = content
    .replace(/<think(?:ing)?\b[^>]*>([\s\S]*?)<\/think(?:ing)?>/gi, (_match, thinking) => {
      if (typeof thinking === 'string' && thinking.trim()) {
        thinkingParts.push(thinking.trim())
      }
      return ''
    })
    .trim()
  return { text, thinkingText: thinkingParts.join('\n\n').trim() }
}
