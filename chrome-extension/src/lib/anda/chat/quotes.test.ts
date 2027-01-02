import { describe, expect, it } from 'vitest'
import { renderMarkdown } from '$lib/utils/markdown'
import { parsePromptCommand } from '../client/commands'
import {
  applyQuoteToDraft,
  extractFragmentText,
  formatMarkdownBlockquote,
  formatQuotedPrompt,
  normalizeQuoteText,
  quoteSingleLineText
} from './quotes'

describe('conversation quotes', () => {
  it('normalizes whitespace and keeps paragraphs inside a blockquote', () => {
    expect(normalizeQuoteText('  hello \r\n\r\n\r\nworld  ')).toBe('hello\n\nworld')
    expect(normalizeQuoteText('if (ok) {\n  run()\n}')).toBe('if (ok) {\n  run()\n}')
    expect(formatMarkdownBlockquote('first line\n\nsecond line')).toBe(
      '> first line\n>\n> second line'
    )
    expect(quoteSingleLineText('first line\n\n  second   line')).toBe('first line second line')
  })

  it('formats plain text with one or more quotes as Markdown blockquotes', () => {
    const single = formatQuotedPrompt('好的，按此执行', [{ text: '按此把 8 项 P1 修好' }])
    expect(single).toBe('> 按此把 8 项 P1 修好\n\n好的，按此执行')
    expect(renderMarkdown(single)).toContain('<blockquote>')

    const multi = formatQuotedPrompt('请分别说明', [{ text: '第一段' }, { text: '第二段' }])
    expect(multi).toBe('> 第一段\n\n> 第二段\n\n请分别说明')
    expect(renderMarkdown(multi).match(/<blockquote>/g)).toHaveLength(2)

    expect(formatQuotedPrompt('', [{ text: '只发引用' }])).toBe('> 只发引用')
    expect(formatQuotedPrompt('  普通消息  ', [])).toBe('普通消息')
  })

  it('preserves leading slash and skill commands ahead of blockquotes', () => {
    const side = formatQuotedPrompt('/side 这里的 P1 具体指什么？', [
      { text: '8 项 P1 + 12 项 P2' }
    ])
    expect(side).toBe('/side\n> 8 项 P1 + 12 项 P2\n\n这里的 P1 具体指什么？')
    expect(parsePromptCommand(side)).toEqual({ kind: 'side', prompt: side })
    expect(renderMarkdown(side)).toContain('<blockquote>')

    const sideOnlyQuote = formatQuotedPrompt('/side ', [{ text: 'signer_vault::masters' }])
    expect(sideOnlyQuote).toBe('/side\n> signer_vault::masters')
    expect(parsePromptCommand(sideOnlyQuote)).toEqual({ kind: 'side', prompt: sideOnlyQuote })

    const newWithQuote = formatQuotedPrompt('/new 继续处理这个', [{ text: '方案二' }])
    expect(newWithQuote).toBe('/new\n> 方案二\n\n继续处理这个')
    expect(parsePromptCommand(newWithQuote)).toEqual({ kind: 'new', prompt: newWithQuote })

    const skillWithQuote = formatQuotedPrompt('/skill review 检查这段', [{ text: '代码片段' }])
    expect(skillWithQuote).toBe('/skill review\n> 代码片段\n\n检查这段')

    const dollarSkill = formatQuotedPrompt('$review 检查这段', [{ text: '代码片段' }])
    expect(dollarSkill).toBe('$review\n> 代码片段\n\n检查这段')

    // A filesystem path starting with `/` is NOT a slash command.
    const pathText = formatQuotedPrompt('/tmp/report.txt 看下这个文件', [{ text: '结论' }])
    expect(pathText).toBe('> 结论\n\n/tmp/report.txt 看下这个文件')
  })

  it('adds quotes to a draft, deduplicates, and sets /side for side questions', () => {
    const first = applyQuoteToDraft([], '', { id: 'q1', text: '  alpha\n\nbeta  ', mode: 'quote' })
    expect(first).toEqual({
      quotes: [{ id: 'q1', text: 'alpha\n\nbeta' }],
      text: '',
      added: true
    })

    const dup = applyQuoteToDraft(first.quotes, 'hi', { id: 'q2', text: 'alpha\n\nbeta' })
    expect(dup.added).toBe(false)
    expect(dup.quotes).toHaveLength(1)

    const side = applyQuoteToDraft([], '', { id: 'q3', text: 'detail', mode: 'side' })
    expect(side).toEqual({
      quotes: [{ id: 'q3', text: 'detail' }],
      text: '/side ',
      added: true
    })

    const sideExistingText = applyQuoteToDraft([], '什么意思？', {
      id: 'q4',
      text: 'detail',
      mode: 'side'
    })
    expect(sideExistingText.text).toBe('/side 什么意思？')

    const sideAlready = applyQuoteToDraft([], '/btw 什么意思？', {
      id: 'q5',
      text: 'detail',
      mode: 'side'
    })
    expect(sideAlready.text).toBe('/btw 什么意思？')
  })

  it('extracts clean text from DOM fragments while stripping chrome and preserving KaTeX source', () => {
    type FakeNode = {
      nodeType: number
      nodeValue?: string
      tagName?: string
      classList?: { contains: (name: string) => boolean }
      childNodes?: FakeNode[]
      previousElementSibling?: FakeNode | null
      textContent?: string
      querySelector?: (selector: string) => { textContent: string } | null
      closest?: (selector: string) => FakeNode | null
    }
    const text = (value: string): FakeNode => ({ nodeType: 3, nodeValue: value })
    const el = (
      tag: string,
      classes: string[],
      children: FakeNode[],
      extra: Partial<FakeNode> = {}
    ): FakeNode => ({
      nodeType: 1,
      tagName: tag.toUpperCase(),
      classList: { contains: (name) => classes.includes(name) },
      childNodes: children,
      previousElementSibling: null,
      querySelector: () => null,
      closest: () => null,
      ...extra
    })
    const fragment = {
      nodeType: 11,
      childNodes: [
        el('p', [], [
          el('span', ['md-file-icon'], [text('ignored')]),
          text('validator_rpc.rs 满足 '),
          el('span', ['katex'], [text('E=mc2E = m c^2')], {
            querySelector: (sel) =>
              sel.includes('annotation') ? { textContent: 'E = mc^2' } : null
          })
        ]),
        el('pre', [], [
          el('code', [], [text('let x = 1;')]),
          el('button', ['md-code-copy'], [text('Copy')])
        ]),
        el('div', ['chat-message-meta'], [text('13m ago')])
      ]
    } as unknown as DocumentFragment

    expect(extractFragmentText(fragment)).toBe('validator_rpc.rs 满足 $E = mc^2$\nlet x = 1;')
  })

  it('extracts $skill syntax and full quote text from rendered prompt chips', () => {
    type FakeNode = {
      nodeType: number
      nodeValue?: string
      tagName?: string
      classList?: { contains: (name: string) => boolean }
      childNodes?: FakeNode[]
      hasAttribute?: (name: string) => boolean
      getAttribute?: (name: string) => string | null
    }
    const text = (value: string): FakeNode => ({ nodeType: 3, nodeValue: value })
    const el = (
      tag: string,
      classes: string[],
      children: FakeNode[],
      attrs: Record<string, string> = {}
    ): FakeNode => ({
      nodeType: 1,
      tagName: tag.toUpperCase(),
      classList: { contains: (name) => classes.includes(name) },
      childNodes: children,
      hasAttribute: (name) => Object.prototype.hasOwnProperty.call(attrs, name),
      getAttribute: (name) => attrs[name] ?? null
    })
    const fragment = {
      nodeType: 11,
      childNodes: [
        el('blockquote', ['md-quote-chip'], [], { 'data-quote-text': '第一行\n第二行' }),
        el('p', [], [
          el(
            'button',
            ['md-prompt-chip', 'md-prompt-chip-skill'],
            [
              el('span', ['md-prompt-chip-icon'], [text('icon')]),
              el('span', ['md-prompt-chip-label'], [text('review-agent')])
            ],
            { 'data-prompt-kind': 'skill', 'data-prompt-name': 'review-agent' }
          ),
          text(' 请审查')
        ])
      ]
    } as unknown as DocumentFragment

    expect(extractFragmentText(fragment)).toBe('第一行\n第二行\n$review-agent 请审查')
  })
})
