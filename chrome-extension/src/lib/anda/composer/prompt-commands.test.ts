import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { formatUiMessage } from '$lib/i18n'
import enMessages from '../../../../public/_locales/en/messages.json'
import {
  buildPromptCommandSuggestions,
  getPromptCommandInfo,
  readPromptCommandContext,
  scanPromptTokens,
  type PromptCommandContext
} from './prompt-commands'

const messages = enMessages as Record<string, { message?: string }>

beforeEach(() => {
  // Mirror chrome.i18n.getMessage against the bundled English strings so
  // command descriptions and details resolve exactly as they ship.
  vi.stubGlobal('chrome', {
    i18n: {
      getMessage: vi.fn((key: string, substitutions?: string | string[]) => {
        const message = messages[key]?.message
        return message === undefined ? '' : formatUiMessage(message, substitutions)
      })
    }
  })
})

afterEach(() => {
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

describe('readPromptCommandContext', () => {
  it('opens skill completion for dollar-prefixed skill prompts', () => {
    expect(readPromptCommandContext('$front', '$front'.length)).toEqual({
      open: true,
      mode: 'skill',
      query: 'front',
      replaceStart: 1,
      replaceEnd: 6,
      key: 'skill:front:1:6'
    })
  })

  it('closes dollar skill completion once the prompt body starts', () => {
    expect(readPromptCommandContext('$frontend-design polish this', 17)).toEqual({
      open: false,
      mode: 'command',
      query: '',
      replaceStart: 0,
      replaceEnd: 0,
      key: 'closed'
    })
  })

  it('opens dollar skill completion mid-paragraph, on later lines, and after CJK characters', () => {
    const mid = '请用 $rev 审查'
    expect(readPromptCommandContext(mid, 7)).toEqual({
      open: true,
      mode: 'skill',
      query: 'rev',
      replaceStart: 4,
      replaceEnd: 7,
      key: 'skill:rev:4:7'
    })

    const cjkAdjacent = '请用$rev审查'
    expect(readPromptCommandContext(cjkAdjacent, 6)).toEqual({
      open: true,
      mode: 'skill',
      query: 'rev',
      replaceStart: 3,
      replaceEnd: 6,
      key: 'skill:rev:3:6'
    })

    const secondLine = '/goal 先整理计划\n然后调用 $git'
    expect(readPromptCommandContext(secondLine, secondLine.length)).toEqual({
      open: true,
      mode: 'skill',
      query: 'git',
      replaceStart: secondLine.length - 3,
      replaceEnd: secondLine.length,
      key: `skill:git:${secondLine.length - 3}:${secondLine.length}`
    })
  })

  it('does not open mid-paragraph slash commands or dollar tokens inside code/identifiers', () => {
    expect(readPromptCommandContext('请运行 /goal 检查', 9).open).toBe(false)
    expect(readPromptCommandContext('foo$rev', 7).open).toBe(false)
    expect(readPromptCommandContext('\\$rev', 5).open).toBe(false)
    expect(readPromptCommandContext('`$rev', 5).open).toBe(false)
    expect(readPromptCommandContext('```sh\n$rev', 10).open).toBe(false)
    expect(readPromptCommandContext('$x$', 2).open).toBe(false)
  })
})

describe('scanPromptTokens', () => {
  it('scans leading commands and mid-paragraph active skills while skipping code and math', () => {
    const known = new Set(['review-agent', 'git-assistant'])
    const prompt =
      '/goal 先用 $review-agent 审查，忽略 $HOME、`$git-assistant` 和 $x$，最后用$git-assistant提交。'
    const spans = scanPromptTokens(prompt, known)
    expect(
      spans.map((span) => ({
        kind: span.kind,
        name: span.name,
        raw: prompt.slice(span.start, span.end)
      }))
    ).toEqual([
      { kind: 'command', name: '/goal', raw: '/goal' },
      { kind: 'skill', name: 'review-agent', raw: '$review-agent' },
      { kind: 'skill', name: 'git-assistant', raw: '$git-assistant' }
    ])
  })

  it('resolves command metadata including aliases', () => {
    expect(getPromptCommandInfo('/clear')).toMatchObject({
      name: 'clear',
      label: '/clear',
      detail: 'alias: /new'
    })
    expect(getPromptCommandInfo('/unknown')).toBeNull()
  })
})

function commandContext(query: string): PromptCommandContext {
  return {
    open: true,
    mode: 'command',
    query,
    replaceStart: 0,
    replaceEnd: query.length + 1,
    key: `command:${query}:0:${query.length + 1}`
  }
}

describe('buildPromptCommandSuggestions', () => {
  it('matches commands anywhere in the name with prefix matches first', () => {
    const labels = buildPromptCommandSuggestions(commandContext('an'), [], false, '').map(
      (suggestion) => suggestion.label
    )

    // /cancel matches by substring only; no prefix command matches "an".
    expect(labels).toContain('/cancel')
    expect(labels).not.toContain('/steer')

    const stLabels = buildPromptCommandSuggestions(commandContext('e'), [], false, '').map(
      (suggestion) => suggestion.label
    )
    // Substring matches: /new, /steer, /cancel … none starts with "e".
    expect(stLabels).toContain('/new')
    expect(stLabels).toContain('/steer')
  })

  it('ranks alias prefix matches at the top', () => {
    const suggestions = buildPromptCommandSuggestions(commandContext('clear'), [], false, '')
    expect(suggestions[0]).toMatchObject({ label: '/new', detail: 'alias: /clear' })
  })

  it('lists loop as its own command instead of a goal alias', () => {
    const suggestions = buildPromptCommandSuggestions(commandContext('loop'), [], false, '')
    expect(suggestions[0]).toMatchObject({
      label: '/loop',
      description: expect.stringContaining('self-pace')
    })
    expect(suggestions.find((suggestion) => suggestion.label === '/goal')).toBeUndefined()
  })

  it('surfaces matching skills in slash completion with the dollar shorthand', () => {
    const suggestions = buildPromptCommandSuggestions(
      commandContext('ste'),
      [
        { name: 'steel-thread', description: 'Plan a steel thread' },
        { name: 'frontend-design', description: 'Frontend design skill' }
      ],
      false,
      ''
    )

    // Command prefix first, then skill name prefix; unrelated skills hidden.
    expect(suggestions.map((suggestion) => suggestion.label)).toEqual(['/steer', '$steel-thread'])
    expect(suggestions[1]).toMatchObject({
      insertText: '$steel-thread ',
      kind: 'skill'
    })
  })

  it('lists commands before skills when the query is empty', () => {
    const suggestions = buildPromptCommandSuggestions(
      commandContext(''),
      [{ name: 'frontend-design', description: 'Frontend design skill' }],
      false,
      ''
    )
    expect(suggestions[0]?.kind).toBe('command')
    expect(suggestions.at(-1)).toMatchObject({ label: '$frontend-design', kind: 'skill' })
  })

  it('prefers skill name prefix over substring and description matches', () => {
    const context: PromptCommandContext = {
      open: true,
      mode: 'skill',
      query: 'design',
      replaceStart: 1,
      replaceEnd: 7,
      key: 'skill:design:1:7'
    }

    const labels = buildPromptCommandSuggestions(
      context,
      [
        { name: 'writing', description: 'Polish design documents' },
        { name: 'frontend-design', description: 'Frontend design skill' },
        { name: 'design-review', description: 'Review designs' }
      ],
      false,
      ''
    ).map((suggestion) => suggestion.label)

    expect(labels).toEqual(['design-review', 'frontend-design', 'writing'])
  })

  it('inserts only the skill token for dollar-prefixed skill prompts', () => {
    const context: PromptCommandContext = {
      open: true,
      mode: 'skill',
      query: 'front',
      replaceStart: 1,
      replaceEnd: 6,
      key: 'skill:front:1:6'
    }

    expect(
      buildPromptCommandSuggestions(
        context,
        [{ name: 'frontend-design', description: 'Frontend design skill' }],
        false,
        ''
      )[0]
    ).toMatchObject({
      label: 'frontend-design',
      insertText: 'frontend-design ',
      kind: 'skill'
    })
  })
})
