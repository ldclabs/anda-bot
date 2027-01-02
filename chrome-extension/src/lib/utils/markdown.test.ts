import { describe, expect, it, vi } from 'vitest'
import { renderMarkdown } from './markdown'

describe('renderMarkdown', () => {
  it('keeps enumerations and plus-minus text as written', () => {
    const html = renderMarkdown('Pick (a), (b) or (c). Range +-5, (tm) (r).')
    expect(html).toContain('(c)')
    expect(html).toContain('+-5')
    expect(html).toContain('(tm) (r)')
    expect(html).not.toMatch(/[©±™®]/)
  })

  it('renders relative links as plain text and opens absolute ones in a new tab', () => {
    expect(renderMarkdown('[doc](./a.md)')).toBe('<p>doc</p>\n')
    expect(renderMarkdown('[site](https://example.com)')).toContain(
      '<a href="https://example.com" target="_blank" rel="noopener noreferrer">site</a>'
    )
  })

  it('renders closed mermaid fences as diagrams', () => {
    const html = renderMarkdown('Flow:\n\n```mermaid\nflowchart LR\n  A[Start] --> B[Done]\n```\n')
    expect(html).toContain('<div class="md-diagram"><svg')
    expect(html).toContain('class="pele pele-flowchart"')
    expect(html).not.toContain('<pre>')

    const quoted = renderMarkdown('> ```mermaid\n> sequenceDiagram\n>   A->>B: Hi\n> ```')
    expect(quoted).toContain('<blockquote>\n<div class="md-diagram"><svg')
  })

  it('accepts a capitalized mermaid tag', () => {
    const html = renderMarkdown('```Mermaid\nflowchart LR\n  A --> B\n```\n')
    expect(html).toContain('<div class="md-diagram"><svg')
    expect(html).not.toContain('<pre>')
  })

  it('lays out tilde-fenced diagrams for the current viewport', () => {
    const markdown =
      '~~~Mermaid\nflowchart LR\n  A[Start] --> B[In progress] --> C[Review] --> D[Done]\n~~~'
    try {
      vi.stubGlobal('window', { innerWidth: 1800 })
      const wide = renderMarkdown(markdown)
      vi.stubGlobal('window', { innerWidth: 240 })
      const narrow = renderMarkdown(markdown)
      expect(wide).toContain('pele-flowchart')
      expect(narrow).toContain('pele-flowchart')
      expect(narrow).not.toEqual(wide)
    } finally {
      vi.unstubAllGlobals()
    }
  })

  it('renders every diagram in a message, not just the first', () => {
    const html = renderMarkdown(
      [
        'One:',
        '',
        '```mermaid',
        'flowchart LR',
        '  A --> B',
        '```',
        '',
        'Two:',
        '',
        '```mermaid',
        'sequenceDiagram',
        '  A->>B: Hi',
        '```'
      ].join('\n')
    )
    expect(html.match(/<svg/g)).toHaveLength(2)
    expect(html).toContain('pele-flowchart')
    expect(html).toContain('pele-sequence')
  })

  it('keeps a streaming mermaid fence as code until it closes', () => {
    for (const partial of [
      '```mermaid\nflowchart LR\n  A --> B',
      '```mermaid\nflowchart LR\n  A --> B\n',
      '````mermaid\nflowchart LR\n  A --> B\n```'
    ]) {
      const html = renderMarkdown(partial)
      expect(html).not.toContain('<svg')
      expect(html).toContain('A --&gt; B')
    }
  })

  it('falls back to escaped code for invalid diagrams', () => {
    const html = renderMarkdown('```mermaid\nflowchart LR\n  A["<img src=x>"] -->\n```')
    expect(html).toBe(
      '<pre><code>flowchart LR\n  A[&quot;&lt;img src=x&gt;&quot;] --&gt;\n</code></pre>'
    )
  })

  it('applies the markdown link policy inside diagrams', () => {
    const html = renderMarkdown(
      [
        '```mermaid',
        'flowchart LR',
        '  A --> B --> C',
        '  click A href "https://example.com" _self',
        '  click B "./notes.md"',
        '  click C "javascript:alert(1)"',
        '```'
      ].join('\n')
    )
    expect(html).toContain(
      '<a href="https://example.com/" rel="noopener noreferrer" target="_blank">'
    )
    expect(html).not.toContain('_self')
    expect(html).not.toContain('notes.md')
    expect(html).not.toContain('javascript:')
  })

  it('renders file:// links and inline file references with file-type icons', () => {
    const fileLink = renderMarkdown(
      'Check [validator_rpc.rs](file:///repo/src/validator_rpc.rs#L10-L20) and `gateway_edge.rs`.'
    )
    expect(fileLink).toContain('class="md-file-link"')
    expect(fileLink).toContain('data-file-path="/repo/src/validator_rpc.rs"')
    expect(fileLink).toContain('data-file-line="10"')
    expect(fileLink).toContain('data-file-kind="rust"')
    expect(fileLink).toContain('<span class="md-file-icon" data-file-kind="rust" aria-hidden="true">')
    expect(fileLink).toContain('class="md-file-link md-file-code" data-file-path="gateway_edge.rs"')

    const codeInsideFileLink = renderMarkdown(
      '[`consensus_node.rs`](file:///repo/consensus_node.rs)'
    )
    expect(codeInsideFileLink.match(/md-file-icon/g)).toHaveLength(1)
    expect(codeInsideFileLink).not.toContain('md-file-code')

    const fileImage = renderMarkdown('![chart](file:///tmp/chart.png)')
    expect(fileImage).not.toContain('<img')
    expect(fileImage).toContain('data-file-path="/tmp/chart.png"')
    expect(fileImage).toContain('chart</a>')
    const linkedFileImage = renderMarkdown('[![chart](file:///tmp/chart.png)](https://example.com)')
    expect(linkedFileImage).not.toContain('<img')
    expect(linkedFileImage).toContain('>chart</a>')

    const nonFiles = renderMarkdown(
      'Route `/pki/vetkd/derive`, ext `.share`, and `signer_vault::masters` stay normal inline code.'
    )
    expect(nonFiles).not.toContain('md-file-link')
    expect(nonFiles).toContain('<code>/pki/vetkd/derive</code>')
    expect(nonFiles).toContain('<code>.share</code>')
    expect(nonFiles).toContain('<code>signer_vault::masters</code>')
  })

  it('renders user prompt command chips, inline $skill chips, and collapsible quote pills', () => {
    const knownSkills = new Set(['review-agent', 'git-assistant'])
    const html = renderMarkdown(
      '/goal 请先用 $review-agent 审查，再用$git-assistant提交，忽略 `$git-assistant` 和 $HOME。',
      { promptTokens: { knownSkills } }
    )

    expect(html).toContain('class="md-prompt-chip md-prompt-chip-command" data-prompt-kind="command" data-prompt-name="goal"')
    expect(html).toContain('class="md-prompt-chip md-prompt-chip-skill" data-prompt-kind="skill" data-prompt-name="review-agent"')
    expect(html).toContain('class="md-prompt-chip md-prompt-chip-skill" data-prompt-kind="skill" data-prompt-name="git-assistant"')
    expect(html).toContain('<code>$git-assistant</code>')
    expect(html).toContain('$HOME')
    expect(html).not.toContain('data-prompt-name="HOME"')

    // Adjacent $skill mentions must not be captured as KaTeX inline math.
    const adjacent = renderMarkdown('Run $review-agent,$git-assistant', {
      promptTokens: { knownSkills }
    })
    expect(adjacent).not.toContain('katex')
    expect(adjacent.match(/md-prompt-chip-skill/g)).toHaveLength(2)

    // Leading /skill renders both the command chip and the known skill chip.
    const skillCmd = renderMarkdown('/skill review-agent review main', {
      promptTokens: { knownSkills }
    })
    expect(skillCmd).toContain('data-prompt-kind="command" data-prompt-name="skill"')
    expect(skillCmd).toContain('data-prompt-kind="skill" data-prompt-name="review-agent"')

    // User blockquotes render as compact collapsible quote pills while assistant
    // blockquotes keep standard blockquote markup.
    const userQuoted = renderMarkdown('> 第一行引用\n> 第二行引用\n\n请按此处理', {
      promptTokens: { knownSkills }
    })
    expect(userQuoted).toContain('<blockquote class="md-quote-chip"')
    expect(userQuoted).toContain('class="md-quote-trigger" data-prompt-kind="quote"')
    expect(userQuoted).toContain('<span class="md-quote-preview">第一行引用 第二行引用</span>')
    expect(userQuoted).toContain('<div class="md-quote-body" hidden>')

    const assistantQuoted = renderMarkdown('> 普通引用\n\n$review-agent')
    expect(assistantQuoted).not.toContain('md-quote-chip')
    expect(assistantQuoted).not.toContain('md-prompt-chip')
  })
})
