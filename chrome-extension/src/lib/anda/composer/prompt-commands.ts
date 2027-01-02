import { getMessage } from '$lib/i18n'
import type { PromptSkill } from '../client/types'

export type PromptCommandContext = {
  open: boolean
  mode: 'command' | 'skill'
  query: string
  replaceStart: number
  replaceEnd: number
  key: string
}

export type PromptCommandSuggestion = {
  id: string
  label: string
  insertText: string
  description: string
  detail?: string
  disabled?: boolean
  kind: 'command' | 'skill' | 'status'
}

export type PromptTokenKind = 'command' | 'skill'

export type PromptTokenSpan = {
  start: number
  end: number
  kind: PromptTokenKind
  name: string
}

export type PromptCommandInfo = {
  name: string
  label: string
  description: string
  detail?: string
}

export const KNOWN_PROMPT_COMMANDS = new Set([
  'new',
  'clear',
  'goal',
  'loop',
  'side',
  'btw',
  'steer',
  'skill',
  'stop',
  'cancel',
  'ping'
])

const PROMPT_COMMAND_ALIAS_MAP: Record<string, string> = {
  clear: 'new',
  btw: 'side'
}

export const emptyPromptCommandContext: PromptCommandContext = {
  open: false,
  mode: 'command',
  query: '',
  replaceStart: 0,
  replaceEnd: 0,
  key: 'closed'
}

export const promptSkillsCacheMs = 60_000

// Built fresh on each call so descriptions and details follow the active UI
// language (Anda Desktop can switch it after this module loads).
function promptCommandItems(): PromptCommandSuggestion[] {
  return [
    {
      id: 'command:new',
      label: '/new',
      insertText: '/new ',
      description: getMessage('promptCommandNewDescription'),
      detail: getMessage('promptCommandAliasDetail', '/clear'),
      kind: 'command'
    },
    {
      id: 'command:goal',
      label: '/goal',
      insertText: '/goal ',
      description: getMessage('promptCommandGoalDescription'),
      kind: 'command'
    },
    {
      id: 'command:loop',
      label: '/loop',
      insertText: '/loop ',
      description: getMessage('promptCommandLoopDescription'),
      kind: 'command'
    },
    {
      id: 'command:side',
      label: '/side',
      insertText: '/side ',
      description: getMessage('promptCommandSideDescription'),
      detail: getMessage('promptCommandAliasDetail', '/btw'),
      kind: 'command'
    },
    {
      id: 'command:steer',
      label: '/steer',
      insertText: '/steer ',
      description: getMessage('promptCommandSteerDescription'),
      kind: 'command'
    },
    {
      id: 'command:skill',
      label: '/skill',
      insertText: '/skill ',
      description: getMessage('promptCommandSkillDescription'),
      detail: getMessage('promptCommandShortcutDetail', '$skill-name'),
      kind: 'command'
    },
    {
      id: 'command:stop',
      label: '/stop',
      insertText: '/stop ',
      description: getMessage('promptCommandStopDescription'),
      kind: 'command'
    },
    {
      id: 'command:cancel',
      label: '/cancel',
      insertText: '/cancel ',
      description: getMessage('promptCommandCancelDescription'),
      kind: 'command'
    },
    {
      id: 'command:ping',
      label: '/ping',
      insertText: '/ping ',
      description: getMessage('promptCommandPingDescription'),
      kind: 'command'
    }
  ]
}

export function getPromptCommandInfo(command: string): PromptCommandInfo | null {
  const normalized = command.replace(/^\/+/, '').toLowerCase()
  if (!KNOWN_PROMPT_COMMANDS.has(normalized)) {
    return null
  }
  const canonical = PROMPT_COMMAND_ALIAS_MAP[normalized] || normalized
  const item = promptCommandItems().find((entry) => entry.id === `command:${canonical}`)
  if (!item) {
    return null
  }
  return {
    name: normalized,
    label: `/${normalized}`,
    description: item.description,
    detail:
      canonical !== normalized
        ? getMessage('promptCommandAliasDetail', `/${canonical}`)
        : item.detail
  }
}

function isSkillNameStart(ch: string | undefined): boolean {
  return Boolean(ch && /[A-Za-z0-9]/.test(ch))
}

function isSkillNameChar(ch: string | undefined): boolean {
  return Boolean(ch && /[A-Za-z0-9_-]/.test(ch))
}

function isValidDollarPrefix(text: string, dollarIndex: number): boolean {
  if (dollarIndex <= 0) {
    return true
  }
  const prev = text[dollarIndex - 1]
  return !/[A-Za-z0-9_\\$/]/.test(prev || '')
}

function scanSkillNameEnd(text: string, start: number): number {
  if (!isSkillNameStart(text[start])) {
    return -1
  }
  let end = start + 1
  while (end < text.length && isSkillNameChar(text[end])) {
    end += 1
  }
  const after = text[end]
  if (after === '$') {
    return -1
  }
  if (after === '.' && isSkillNameStart(text[end + 1])) {
    return -1
  }
  return end
}

function checkCodeFenceLine(
  text: string,
  lineStart: number,
  activeFence: { ch: string; len: number } | null
): { nextIndex: number; nextFence: { ch: string; len: number } | null } | null {
  const len = text.length
  let pos = lineStart
  let spaces = 0
  while (pos < len && text[pos] === ' ' && spaces < 3) {
    pos += 1
    spaces += 1
  }
  const ch = text[pos]
  if (ch !== '`' && ch !== '~') {
    return null
  }
  let count = 0
  while (pos + count < len && text[pos + count] === ch) {
    count += 1
  }
  if (count < 3) {
    return null
  }
  const restStart = pos + count
  const nl = text.indexOf('\n', restStart)
  const lineEnd = nl === -1 ? len : nl
  const rest = text.slice(restStart, lineEnd)
  const nextIndex = lineEnd < len ? lineEnd + 1 : len

  if (activeFence) {
    if (ch === activeFence.ch && count >= activeFence.len && /^[ \t\r]*$/.test(rest)) {
      return { nextIndex, nextFence: null }
    }
    return null
  }

  if (ch === '`' && rest.includes('`')) {
    return null
  }
  return { nextIndex, nextFence: { ch, len: count } }
}

function findInlineCodeClose(text: string, start: number, tickLen: number): number {
  const len = text.length
  let i = start
  while (i < len) {
    if (text[i] === '\n') {
      const next = text[i + 1] === '\r' ? i + 2 : i + 1
      if (text[next] === '\n') {
        return -1
      }
    }
    if (text[i] === '`') {
      let run = 1
      while (i + run < len && text[i + run] === '`') {
        run += 1
      }
      if (run === tickLen) {
        return i + run
      }
      i += run
      continue
    }
    i += 1
  }
  return -1
}

function isOffsetInsideCode(text: string, targetOffset: number): boolean {
  const limit = Math.min(targetOffset, text.length)
  let i = 0
  let atLineStart = true
  let fence: { ch: string; len: number } | null = null

  while (i < limit) {
    if (atLineStart) {
      const checked = checkCodeFenceLine(text, i, fence)
      if (checked) {
        fence = checked.nextFence
        if (checked.nextIndex > limit) {
          return true
        }
        i = checked.nextIndex
        atLineStart = true
        continue
      }
      if (fence) {
        const nl = text.indexOf('\n', i)
        if (nl === -1 || nl + 1 > limit) {
          return true
        }
        i = nl + 1
        atLineStart = true
        continue
      }
    }

    const ch = text[i]
    if (ch === '\n') {
      i += 1
      atLineStart = true
      continue
    }
    atLineStart = false

    if (ch === '`') {
      let tickLen = 1
      while (i + tickLen < text.length && text[i + tickLen] === '`') {
        tickLen += 1
      }
      const closeEnd = findInlineCodeClose(text, i + tickLen, tickLen)
      if (closeEnd !== -1) {
        if (closeEnd > limit) {
          return true
        }
        i = closeEnd
        continue
      }
      // An unclosed inline backtick earlier on the same line still treats
      // subsequent text before a blank line as code while typing.
      if (i + tickLen <= limit) {
        const tail = text.slice(i + tickLen, limit)
        if (!/\n\r?\n/.test(tail)) {
          return true
        }
      }
      i += tickLen
      continue
    }

    i += 1
  }
  return Boolean(fence)
}

/**
 * Scans a user prompt for leading known `/command` tokens (plus `/skill <name>`)
 * and inline `$skill-name` tokens outside code blocks and inline code spans.
 * When `knownSkills` is supplied, only active skills in that set are emitted.
 */
export function scanPromptTokens(
  text: string,
  knownSkills?: ReadonlySet<string>
): PromptTokenSpan[] {
  const tokens: PromptTokenSpan[] = []
  let scanStart = 0

  const leadingMatch = /^\s*/.exec(text)
  const firstNonWs = leadingMatch ? leadingMatch[0].length : 0
  if (text[firstNonWs] === '/') {
    const afterSlash = firstNonWs + 1
    const wsRel = text.slice(afterSlash).search(/\s/)
    const cmdEnd = wsRel === -1 ? text.length : afterSlash + wsRel
    const cmdLower = text.slice(afterSlash, cmdEnd).toLowerCase()
    if (KNOWN_PROMPT_COMMANDS.has(cmdLower)) {
      tokens.push({
        start: firstNonWs,
        end: cmdEnd,
        kind: 'command',
        name: `/${cmdLower}`
      })
      scanStart = cmdEnd

      if (cmdLower === 'skill') {
        let skillStart = cmdEnd
        while (skillStart < text.length && (text[skillStart] === ' ' || text[skillStart] === '\t')) {
          skillStart += 1
        }
        if (skillStart > cmdEnd) {
          const skillEnd = scanSkillNameEnd(text, skillStart)
          if (skillEnd !== -1) {
            const skillName = text.slice(skillStart, skillEnd)
            if (!knownSkills || knownSkills.has(skillName)) {
              tokens.push({
                start: skillStart,
                end: skillEnd,
                kind: 'skill',
                name: skillName
              })
            }
            scanStart = skillEnd
          }
        }
      }
    }
  }

  const len = text.length
  let i = 0
  let atLineStart = true
  let fence: { ch: string; len: number } | null = null

  while (i < len) {
    if (atLineStart) {
      const checked = checkCodeFenceLine(text, i, fence)
      if (checked) {
        fence = checked.nextFence
        i = checked.nextIndex
        atLineStart = true
        continue
      }
      if (fence) {
        const nl = text.indexOf('\n', i)
        i = nl === -1 ? len : nl + 1
        atLineStart = true
        continue
      }
    }

    const ch = text[i]
    if (ch === '\n') {
      i += 1
      atLineStart = true
      continue
    }
    atLineStart = false

    if (ch === '`') {
      let tickLen = 1
      while (i + tickLen < len && text[i + tickLen] === '`') {
        tickLen += 1
      }
      const closeEnd = findInlineCodeClose(text, i + tickLen, tickLen)
      i = closeEnd !== -1 ? closeEnd : i + tickLen
      continue
    }

    if (ch === '$' && i >= scanStart && isValidDollarPrefix(text, i)) {
      const end = scanSkillNameEnd(text, i + 1)
      if (end !== -1) {
        const name = text.slice(i + 1, end)
        if (!knownSkills || knownSkills.has(name)) {
          tokens.push({
            start: i,
            end,
            kind: 'skill',
            name
          })
        }
        i = end
        continue
      }
    }

    i += 1
  }

  return tokens
}

export function readPromptCommandContext(value: string, caret: number): PromptCommandContext {
  const safeCaret = Math.max(0, Math.min(caret, value.length))
  const inlineDollar = readInlineDollarSkillContext(value, safeCaret)
  if (inlineDollar.open) {
    return inlineDollar
  }

  const firstLineBreak = value.indexOf('\n')
  const commandLineEnd = firstLineBreak === -1 ? value.length : firstLineBreak
  if (safeCaret > commandLineEnd) {
    return emptyPromptCommandContext
  }

  const commandLine = value.slice(0, commandLineEnd)
  const leadingWhitespace = commandLine.match(/^\s*/)?.[0] || ''
  const slashIndex = leadingWhitespace.length
  if (commandLine[slashIndex] !== '/' || safeCaret < slashIndex + 1) {
    return emptyPromptCommandContext
  }

  const commandBody = commandLine.slice(slashIndex + 1)
  const commandToken = commandBody.match(/^\S*/)?.[0] || ''
  const commandTokenEnd = slashIndex + 1 + commandToken.length
  const commandName = commandToken.toLowerCase()

  if (commandName === 'skill' && safeCaret >= commandTokenEnd) {
    const afterCommand = commandLine.slice(commandTokenEnd)
    const spacesAfterCommand = afterCommand.match(/^\s+/)?.[0] || ''
    if (spacesAfterCommand.length > 0) {
      const skillStart = commandTokenEnd + spacesAfterCommand.length
      const skillToken = commandLine.slice(skillStart).match(/^\S*/)?.[0] || ''
      const skillEnd = skillStart + skillToken.length
      if (safeCaret >= skillStart && safeCaret <= skillEnd) {
        const query = commandLine.slice(skillStart, safeCaret)
        return {
          open: true,
          mode: 'skill',
          query,
          replaceStart: skillStart,
          replaceEnd: skillEnd,
          key: `skill:${query}:${skillStart}:${skillEnd}`
        }
      }
      return emptyPromptCommandContext
    }
  }

  if (safeCaret > commandTokenEnd) {
    return emptyPromptCommandContext
  }

  let replaceEnd = commandTokenEnd
  while (replaceEnd < commandLineEnd && /[ \t]/.test(value[replaceEnd])) {
    replaceEnd += 1
  }
  const query = commandLine.slice(slashIndex + 1, Math.min(safeCaret, commandTokenEnd))
  return {
    open: true,
    mode: 'command',
    query,
    replaceStart: slashIndex,
    replaceEnd,
    key: `command:${query}:${slashIndex}:${replaceEnd}`
  }
}

function readInlineDollarSkillContext(value: string, safeCaret: number): PromptCommandContext {
  let tokenStart = safeCaret
  while (tokenStart > 0 && isSkillNameChar(value[tokenStart - 1])) {
    tokenStart -= 1
  }
  const dollarIndex = tokenStart - 1
  if (dollarIndex < 0 || value[dollarIndex] !== '$') {
    return emptyPromptCommandContext
  }
  if (!isValidDollarPrefix(value, dollarIndex)) {
    return emptyPromptCommandContext
  }
  if (isOffsetInsideCode(value, dollarIndex)) {
    return emptyPromptCommandContext
  }

  let skillEnd = safeCaret
  while (skillEnd < value.length && isSkillNameChar(value[skillEnd])) {
    skillEnd += 1
  }
  if (value[skillEnd] === '$') {
    return emptyPromptCommandContext
  }

  const query = value.slice(tokenStart, safeCaret)
  return {
    open: true,
    mode: 'skill',
    query,
    replaceStart: tokenStart,
    replaceEnd: skillEnd,
    key: `skill:${query}:${tokenStart}:${skillEnd}`
  }
}

const maxSkillSuggestions = 20

// Tier of a command for the given query; lower sorts first, -1 means no match.
// Prefix matches (label or alias) outrank anywhere-in-the-name matches.
function commandMatchTier(item: PromptCommandSuggestion, query: string): number {
  if (!query) {
    return 0
  }
  const label = item.label.slice(1).toLowerCase()
  const aliases = (item.detail?.toLowerCase().match(/\/[a-z0-9_-]+/g) || []).map((alias) =>
    alias.slice(1)
  )
  if (label.startsWith(query) || aliases.some((alias) => alias.startsWith(query))) {
    return 0
  }
  if (label.includes(query) || aliases.some((alias) => alias.includes(query))) {
    return 2
  }
  return -1
}

// Rank of a skill for the given query: 0 name prefix, 1 name substring,
// 2 description substring, -1 no match.
function skillMatchRank(skill: PromptSkill, query: string): number {
  if (!query) {
    return 0
  }
  const name = skill.name.toLowerCase()
  if (name.startsWith(query)) {
    return 0
  }
  if (name.includes(query)) {
    return 1
  }
  if ((skill.description || '').toLowerCase().includes(query)) {
    return 2
  }
  return -1
}

function skillSuggestion(skill: PromptSkill, insertPrefix: string): PromptCommandSuggestion {
  return {
    id: `skill:${skill.name}`,
    label: `${insertPrefix}${skill.name}`,
    insertText: `${insertPrefix}${skill.name} `,
    description: skill.description || getMessage('promptSkillDescription'),
    detail: '/skill',
    kind: 'skill'
  }
}

// `/` mode mixes commands and skills. Tier order: command prefix (0), skill
// name prefix (1), command substring (2), skill name substring (3), skill
// description substring (4).
function buildCommandModeSuggestions(
  query: string,
  skills: PromptSkill[],
  skillsLoading: boolean
): PromptCommandSuggestion[] {
  const entries: Array<{ suggestion: PromptCommandSuggestion; tier: number }> = []
  for (const item of promptCommandItems()) {
    const tier = commandMatchTier(item, query)
    if (tier >= 0) {
      entries.push({ suggestion: item, tier })
    }
  }

  const skillTierByRank = [1, 3, 4]
  let skillCount = 0
  for (const skill of skills) {
    if (skillCount >= maxSkillSuggestions) {
      break
    }
    const rank = skillMatchRank(skill, query)
    if (rank < 0) {
      continue
    }
    skillCount += 1
    // The replace range spans the whole `/token`, so insert the `$name`
    // shorthand to produce a valid skill invocation.
    entries.push({ suggestion: skillSuggestion(skill, '$'), tier: skillTierByRank[rank]! })
  }

  if (!entries.length) {
    if (skillsLoading && skills.length === 0) {
      return [promptCommandStatus('skills-loading', getMessage('promptSkillsLoading'))]
    }
    return [promptCommandStatus('commands-empty', getMessage('promptCommandsEmpty'))]
  }

  entries.sort((a, b) => a.tier - b.tier)
  return entries.map((entry) => entry.suggestion)
}

export function buildPromptCommandSuggestions(
  context: PromptCommandContext,
  skills: PromptSkill[],
  skillsLoading: boolean,
  skillsError: string
): PromptCommandSuggestion[] {
  if (!context.open) {
    return []
  }

  const query = context.query.trim().toLowerCase()
  if (context.mode === 'command') {
    return buildCommandModeSuggestions(query, skills, skillsLoading)
  }

  if (skillsLoading && skills.length === 0) {
    return [promptCommandStatus('skills-loading', getMessage('promptSkillsLoading'))]
  }
  if (skillsError) {
    return [promptCommandStatus('skills-error', skillsError)]
  }

  const ranked = skills
    .map((skill, index) => ({ skill, rank: skillMatchRank(skill, query), index }))
    .filter((entry) => entry.rank >= 0)
  ranked.sort((a, b) => a.rank - b.rank || a.index - b.index)
  const matches = ranked.slice(0, maxSkillSuggestions)
  return matches.length
    ? matches.map((entry) => skillSuggestion(entry.skill, ''))
    : [promptCommandStatus('skills-empty', getMessage('promptSkillsEmpty'))]
}

function promptCommandStatus(id: string, description: string): PromptCommandSuggestion {
  return {
    id,
    label: '',
    insertText: '',
    description,
    kind: 'status',
    disabled: true
  }
}

export function firstEnabledPromptCommandIndex(suggestions: PromptCommandSuggestion[]): number {
  const index = suggestions.findIndex((suggestion) => !suggestion.disabled)
  return index === -1 ? 0 : index
}
