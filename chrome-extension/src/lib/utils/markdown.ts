import katex from 'katex'
import MarkdownIt, { type MarkdownIt as MarkdownParser } from 'markdown-it'
import { PeleError, render as renderDiagram } from 'pele'
import { KNOWN_PROMPT_COMMANDS } from '$lib/anda/composer/prompt-commands'
import {
  fileIconMarkup,
  inlineCodeFileInfo,
  parseFileUri,
  type FileLinkInfo
} from './file-links'
// Languages load with the renderer: a message rendered before a lazy chunk
// arrived would keep its unhighlighted code until its text changed.
import Prism from './prismjs'

export interface RenderMarkdownOptions {
  promptTokens?: {
    knownSkills?: ReadonlySet<string>
  }
}

interface PromptChipMeta {
  kind: 'command' | 'skill'
  name: string
  label: string
}

const PROMPT_SKILL_ICON_SVG =
  '<svg class="md-prompt-chip-svg" viewBox="0 0 16 16" width="13" height="13" focusable="false">' +
  '<rect x="1.5" y="2.5" width="13" height="11" rx="2.2" fill="none" stroke="currentColor" stroke-width="1.35"/>' +
  '<path fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" d="M6.4 5.7 4.2 8l2.2 2.3M9.6 5.7 11.8 8l-2.2 2.3"/>' +
  '</svg>'

const PROMPT_COMMAND_ICON_SVG =
  '<svg class="md-prompt-chip-svg" viewBox="0 0 16 16" width="13" height="13" focusable="false">' +
  '<rect x="1.5" y="2.5" width="13" height="11" rx="2.2" fill="none" stroke="currentColor" stroke-width="1.35"/>' +
  '<path fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" d="M9.6 5.2 6.4 10.8"/>' +
  '</svg>'

const PROMPT_QUOTE_ICON_SVG =
  '<svg class="md-quote-svg" viewBox="0 0 16 16" width="13" height="13" focusable="false">' +
  '<path fill="currentColor" d="M6.8 3.2c-2.6 1-4.1 3-4.1 5.7 0 2 1.2 3.4 2.9 3.4 1.5 0 2.6-1.1 2.6-2.6 0-1.4-1-2.4-2.3-2.4-.3 0-.6.1-.8.2.2-1.4 1.1-2.5 2.4-3.1l-.7-1.2Zm6.4 0c-2.6 1-4.1 3-4.1 5.7 0 2 1.2 3.4 2.9 3.4 1.5 0 2.6-1.1 2.6-2.6 0-1.4-1-2.4-2.3-2.4-.3 0-.6.1-.8.2.2-1.4 1.1-2.5 2.4-3.1l-.7-1.2Z"/>' +
  '</svg>'

// 创建 MarkdownIt 实例
// typographer 保持关闭：它会把 "(c)" 改成 ©、"+-" 改成 ±，破坏模型输出的 (a)(b)(c) 列表
const md = new MarkdownIt({
  html: false,
  linkify: true,
  typographer: false,
  breaks: true
})

md.linkify.set({ fuzzyLink: false, fuzzyEmail: false })
const defaultValidateLink = md.validateLink.bind(md)
md.validateLink = function (url: string): boolean {
  if (parseFileUri(url)) return true
  return defaultValidateLink(url)
}
// 自定义链接渲染规则，让链接在新页面打开
const defaultLinkOpenRenderer =
  md.renderer.rules['link_open'] ||
  function (tokens, idx, options, env, renderer) {
    return renderer.renderToken(tokens, idx, options)
  }

const defaultLinkCloseRenderer =
  md.renderer.rules['link_close'] ||
  function (tokens, idx, options, env, renderer) {
    return renderer.renderToken(tokens, idx, options)
  }

const defaultCodeInlineRenderer =
  md.renderer.rules['code_inline'] ||
  function (tokens, idx, options, env, renderer) {
    return renderer.renderToken(tokens, idx, options)
  }

// 检查是否为绝对路径
function isAbsoluteUrl(href: string | number | null): boolean {
  return typeof href === 'string' && /^(?:[a-z][a-z0-9+.-]*:|\/\/)/i.test(href)
}

md.renderer.rules['link_open'] = function (tokens, idx, options, env, renderer) {
  const token = tokens[idx]!
  const href = token.attrGet('href')

  // 如果是相对路径，不渲染为链接，只返回空字符串
  if (!isAbsoluteUrl(href)) {
    return ''
  }

  // 对绝对路径添加 target="_blank" 和 rel="noopener noreferrer" 属性
  token.attrSet('target', '_blank')
  token.attrSet('rel', 'noopener noreferrer')

  const fileLink = token.meta?.fileLink as FileLinkInfo | undefined
  if (fileLink) {
    token.attrJoin('class', 'md-file-link')
    token.attrSet('data-file-path', fileLink.path)
    if (fileLink.line) {
      token.attrSet('data-file-line', String(fileLink.line))
    }
    token.attrSet('data-file-kind', fileLink.kind)
    if (!token.attrGet('title')) {
      token.attrSet('title', fileLink.title)
    }
    return `${defaultLinkOpenRenderer(tokens, idx, options, env, renderer)}${fileIconMarkup(fileLink.kind)}`
  }

  return defaultLinkOpenRenderer(tokens, idx, options, env, renderer)
}

md.renderer.rules['code_inline'] = function (tokens, idx, options, env, renderer) {
  const token = tokens[idx]!
  const fileLink = token.meta?.fileLink as FileLinkInfo | undefined
  if (fileLink) {
    const lineAttr = fileLink.line ? ` data-file-line="${fileLink.line}"` : ''
    return `<code class="md-file-link md-file-code" data-file-path="${md.utils.escapeHtml(fileLink.path)}"${lineAttr} data-file-kind="${fileLink.kind}" title="${md.utils.escapeHtml(fileLink.title)}">${fileIconMarkup(fileLink.kind)}${md.utils.escapeHtml(token.content)}</code>`
  }
  return defaultCodeInlineRenderer(tokens, idx, options, env, renderer)
}

// 识别 file:// 链接和表示文件路径的行内代码，注入文件类型图标与元信息
function fileLinksPlugin(md: MarkdownParser) {
  md.core.ruler.after('inline', 'file_links', function (state) {
    for (const block of state.tokens) {
      if (block.type !== 'inline' || !block.children?.length) continue
      const children = block.children
      let linkDepth = 0
      for (let i = 0; i < children.length; i += 1) {
        const token = children[i]!
        if (token.type === 'link_open') {
          linkDepth += 1
          const href = token.attrGet('href')
          const fileInfo = typeof href === 'string' ? parseFileUri(href) : null
          if (fileInfo) {
            token.meta = { ...token.meta, fileLink: fileInfo }
            // 自动链接 <file:///path/to/a.rs> 的文本与 href 相同，显示为文件名更清晰
            const next = children[i + 1]
            const after = children[i + 2]
            if (
              next &&
              after &&
              next.type === 'text' &&
              after.type === 'link_close' &&
              next.content.trim() === href
            ) {
              next.content = fileInfo.name
            }
          }
          continue
        }
        if (token.type === 'link_close') {
          linkDepth = Math.max(0, linkDepth - 1)
          continue
        }
        if (token.type === 'image') {
          // validateLink admits file:// for links and images alike. Never load
          // a local file as an image; show it as a file reference instead.
          const src = String(token.attrGet('src') ?? '')
          const fileInfo = parseFileUri(src)
          if (fileInfo) {
            const text = new state.Token('text', '', 0)
            text.content = token.content || fileInfo.name
            if (linkDepth > 0) {
              children.splice(i, 1, text)
            } else {
              const open = new state.Token('link_open', 'a', 1)
              open.attrSet('href', src)
              open.meta = { fileLink: fileInfo }
              children.splice(i, 1, open, text, new state.Token('link_close', 'a', -1))
              i += 2
            }
          }
          continue
        }
        if (token.type === 'code_inline' && linkDepth === 0) {
          const fileInfo = inlineCodeFileInfo(token.content)
          if (fileInfo) {
            token.meta = { ...token.meta, fileLink: fileInfo }
          }
        }
      }
    }
  })
}

md.renderer.rules['link_close'] = function (tokens, idx, options, env, renderer) {
  // 查找对应的 link_open token 来检查 href
  let level = 1
  let i = idx - 1
  while (i >= 0 && level > 0) {
    if (tokens[i]!.type === 'link_close') level++
    if (tokens[i]!.type === 'link_open') level--
    i--
  }
  i++ // 回到 link_open 的位置

  if (i >= 0 && tokens[i]!.type === 'link_open') {
    const href = tokens[i]!.attrGet('href')
    // 如果是相对路径，不渲染闭合标签
    if (!isAbsoluteUrl(href)) {
      return ''
    }
  }

  return defaultLinkCloseRenderer(tokens, idx, options, env, renderer)
}

// 修复类似 **“财多身弱”** 这种“标点紧邻分隔符”导致的加粗失效
// CommonMark 的强调规则在“前一个字符不是空白/标点、下一个字符是标点”时会拒绝把 ** 当作开启分隔符
// 这在中文排版里很常见（例如：这叫**“……”**）。这里做一个有界的补丁，处理中文引号/书名号/括号等场景。
function strongCjkQuotePlugin(md: MarkdownParser) {
  const openQuotes = new Set(['“', '‘', '「', '『', '《', '（', '【', '〖', '［', '｛'])

  md.inline.ruler.before('emphasis', 'strong_cjk_quote', function (state, silent) {
    const start = state.pos
    const src = state.src

    if (start + 2 >= state.posMax) return false

    // 处理 ** 或 *
    let isStrong = false
    let markerLen = 0
    if (src[start] === '*' && src[start + 1] === '*') {
      isStrong = true
      markerLen = 2
    } else if (src[start] === '*') {
      isStrong = false
      markerLen = 1
    } else {
      return false
    }

    // 不要抢在 *** 这种更长的前缀前面处理，让默认 emphasis 处理
    if (start + markerLen < state.posMax && src[start + markerLen] === '*') {
      return false
    }
    // 支持转义 \* 不触发
    if (start > 0 && src[start - 1] === '\\') return false

    const afterLeft = src[start + markerLen]
    if (!afterLeft || !openQuotes.has(afterLeft)) return false

    // 查找右侧的闭合标签（不允许跨行）
    const marker = isStrong ? '**' : '*'
    let pos = start + markerLen
    const nextNewline = src.indexOf('\n', pos)
    const lineEnd = nextNewline === -1 ? state.posMax : Math.min(nextNewline, state.posMax)

    while (pos < lineEnd) {
      const close = src.indexOf(marker, pos + 1)
      if (close === -1 || close >= lineEnd) break

      // 支持转义
      if (close > 0 && src[close - 1] === '\\') {
        pos = close + marker.length
        continue
      }

      // 确保闭合标记后不是同样的 marker（例如防止 ** 匹配 *** 的前两个）
      if (close + marker.length < state.posMax && src[close + marker.length] === '*') {
        pos = close + marker.length
        continue
      }

      const content = src.slice(start + markerLen, close)
      if (!content.trim()) break

      if (!silent) {
        const tag = isStrong ? 'strong' : 'em'
        const tokenOpen = state.push(tag + '_open', tag, 1)
        tokenOpen.markup = marker

        const oldMax = state.posMax
        state.pos = start + markerLen
        state.posMax = close
        state.md.inline.tokenize(state)
        state.posMax = oldMax

        const tokenClose = state.push(tag + '_close', tag, -1)
        tokenClose.markup = marker
      }

      state.pos = close + marker.length
      return true
    }

    return false
  })
}

// KaTeX 插件 - 处理数学公式
function katexPlugin(md: MarkdownParser) {
  const isWhitespace = (ch: string | undefined): boolean => {
    if (!ch) return true
    return /\s/.test(ch)
  }

  const looksLikeInlineMathForDollar = (raw: string): boolean => {
    const content = raw.trim()
    if (!content || content.length > 500) return false

    // 纯数字（含千分位/小数/百分号/货币单位等常见组合）通常不当作公式
    if (/^[\d,.$¥€£%]+$/.test(content)) return false

    // 常见日期/时间/编号
    if (/^\d{4}-\d{2}-\d{2}$/.test(content)) return false
    if (/^\d{4}\/\d{1,2}\/\d{1,2}$/.test(content)) return false
    if (/^\d{1,2}:\d{2}(?::\d{2})?$/.test(content)) return false
    if (/^#\d+$/.test(content)) return false

    // 含有中文字符的极大概率不是数学公式（KaTeX 虽支持但此处应用场景主要是排除货币/文案）
    if (/[\u4e00-\u9fa5]/.test(content)) return false

    // 只要出现 KaTeX 命令，必然是数学
    if (/\\[a-zA-Z]+/.test(content)) return true

    // 典型数学符号/运算符/结构
    if (/[=<>^_+\-*/]/.test(content)) {
      // 避免把 **（加粗标记）误判为乘方（虽然 TeX 用 ^ 但 markdown 习惯里 ** 很常见）
      // 如果只有数字和 **，更可能是被错误包围的金额
      if (content.includes('**') && /^[\d.** ]+$/.test(content)) return false
      return true
    }
    if (/[(){}\[\]|]/.test(content)) return true
    if (/[±×÷∑∫√∞≈≠≤≥]/.test(content)) return true

    // 变量名：含字母/希腊字母（允许 $x$ 这类最常见写法）
    if (/[a-zA-Z]/.test(content)) return true
    if (/[Α-Ωα-ω]/.test(content)) return true

    return false
  }

  // 定义支持的分隔符
  const delimiters = [
    { left: '$$', right: '$$', block: true, inline: true },
    { left: '$', right: '$', block: false, inline: true },
    { left: '\\(', right: '\\)', block: true, inline: true },
    { left: '\\[', right: '\\]', block: true, inline: true }
  ]

  // 行内数学公式解析器
  md.inline.ruler.before('escape', 'math_inline', function (state, silent) {
    const start = state.pos
    const src = state.src

    // 检查所有行内分隔符
    for (const delimiter of delimiters) {
      if (!delimiter.inline) continue // 跳过块级分隔符

      const leftDelim = delimiter.left
      const rightDelim = delimiter.right

      // 检查是否匹配左分隔符
      if (!src.startsWith(leftDelim, start)) continue

      // 支持用户写 \$ 或 \\( 等进行转义：此时不当作公式分隔符
      if (start > 0 && src[start - 1] === '\\') continue

      // 行内公式：分隔符内侧不能是空白，否则很容易把货币 $9.99 ... $99.9 误判为一整个公式
      const afterLeft = src[start + leftDelim.length]
      if (isWhitespace(afterLeft)) continue

      let pos = start + leftDelim.length
      let found = false

      // 查找右分隔符
      while (pos < state.posMax) {
        // 行内公式不允许跨行，避免把后续文本吞进去
        if (src[pos] === '\n') break

        if (src.startsWith(rightDelim, pos)) {
          // 右分隔符前不能是空白（否则更像是文本中的 $ 号而不是公式闭合）
          const beforeRight = src[pos - 1]
          if (!isWhitespace(beforeRight)) {
            found = true
            break
          }
        }
        if (src[pos] === '\\') pos++ // 跳过转义字符
        pos++
      }

      if (!found) continue

      const content = src.slice(start + leftDelim.length, pos)
      if (!content.trim()) continue

      // 仅对 $...$ 启用更严格的启发式，避免把货币/编号误当作公式
      if (leftDelim === '$' && !looksLikeInlineMathForDollar(content)) {
        continue
      }

      if (!silent) {
        const token = state.push('math_inline', 'math', 0)
        token.content = content
        token.markup = leftDelim
      }

      state.pos = pos + rightDelim.length
      return true
    }

    return false
  })

  // 块级数学公式解析器
  md.block.ruler.before('fence', 'math_block', function (state, start, end, silent) {
    let pos = state.bMarks[start]! + state.tShift[start]!
    let max = state.eMarks[start]!
    const src = state.src

    // 检查所有块级分隔符
    for (const delimiter of delimiters) {
      if (!delimiter.block) continue // 跳过行内分隔符

      const leftDelim = delimiter.left
      const rightDelim = delimiter.right

      // 检查是否匹配左分隔符
      if (!src.startsWith(leftDelim, pos)) continue

      pos += leftDelim.length
      const firstLine = src.slice(pos, max).trim()

      // 处理单行情况（如 $$formula$$）
      if (firstLine.endsWith(rightDelim)) {
        const content = firstLine.slice(0, -rightDelim.length).trim()

        if (!silent) {
          const token = state.push('math_block', 'math', 0)
          token.content = content
          token.markup = leftDelim
          token.map = [start, start + 1]
        }

        state.line = start + 1
        return true
      }

      // 处理多行情况
      let nextLine = start + 1
      let content = firstLine
      let found = false

      while (nextLine < end) {
        pos = state.bMarks[nextLine]! + state.tShift[nextLine]!
        max = state.eMarks[nextLine]!

        if (pos < max && state.tShift[nextLine]! < state.blkIndent) break

        const line = src.slice(pos, max)

        // 检查是否包含右分隔符
        const rightIndex = line.indexOf(rightDelim)
        if (rightIndex !== -1) {
          // 找到右分隔符
          const beforeRight = line.slice(0, rightIndex).trim()
          if (beforeRight) {
            content += '\n' + beforeRight
          }
          found = true
          break
        }

        content += '\n' + line.trim()
        nextLine++
      }

      if (found) {
        if (!silent) {
          const token = state.push('math_block', 'math', 0)
          token.content = content
          token.markup = leftDelim
          token.map = [start, nextLine + 1]
        }

        state.line = nextLine + 1
        return true
      }
    }

    return false
  })

  // 渲染器
  md.renderer.rules['math_inline'] = function (tokens, idx) {
    const token = tokens[idx]!
    try {
      return katex.renderToString(token.content, { displayMode: false })
    } catch {
      return `<span class="katex-error">${md.utils.escapeHtml(token.content)}</span>`
    }
  }

  md.renderer.rules['math_block'] = function (tokens, idx) {
    const token = tokens[idx]!
    try {
      return `<div class="katex-block">${katex.renderToString(token.content.trim(), { displayMode: true })}</div>`
    } catch {
      return `<div class="katex-error">${md.utils.escapeHtml(token.content.trim())}</div>`
    }
  }
}

// 代码高亮插件
function prismPlugin(md: MarkdownParser) {
  const langAliases: Record<string, string> = {
    js: 'javascript',
    mjs: 'javascript',
    cjs: 'javascript',
    jsx: 'jsx',
    ts: 'typescript',
    tsx: 'tsx',
    sh: 'bash',
    shell: 'bash',
    zsh: 'bash',
    yml: 'yaml',
    jsonc: 'json'
  }

  md.renderer.rules.fence = function (tokens, idx, options, env, renderer) {
    const token = tokens[idx]!
    const info = token.info ? token.info.trim() : ''
    let langName = info.split(/\s+/g)[0] || ''
    if (langName === 'katex') {
      try {
        return `<div class="katex-block">${katex.renderToString(token.content.trim(), { displayMode: true })}</div>`
      } catch {
        return `<div class="katex-error">${md.utils.escapeHtml(token.content)}</div>`
      }
    } else if (langName) {
      langName = langAliases[langName] || langName
      if (langName && Prism.languages[langName]) {
        try {
          const highlighted = Prism.highlight(token.content, Prism.languages[langName]!, langName)
          return `<pre class="language-${langName}"><code class="language-${langName}">${highlighted}</code></pre>`
        } catch (err) {
          console.warn('Prism highlighting failed:', err)
        }
      }
    }

    // 回退到默认渲染
    return `<pre><code>${md.utils.escapeHtml(token.content)}</code></pre>`
  }
}

// Mermaid 图表插件 - pele 把 ```mermaid 代码块同步渲染为 SVG
function mermaidPlugin(md: MarkdownParser) {
  const closingFence = /^[\s>]*(`{3,}|~{3,})\s*$/

  // 流式输出时最后一个代码块还没闭合，半截图表会在代码与 SVG 之间来回闪烁，
  // 所以只渲染已闭合的代码块（markdown-it 把未闭合的代码块延伸到文末，不做标记）
  md.core.ruler.after('block', 'mermaid_fence', function (state) {
    let lines: string[] | undefined
    for (const token of state.tokens) {
      if (token.type !== 'fence' || !token.map) continue
      // 语言标记不区分大小写：模型有时写成 ```Mermaid
      if (token.info.trim().split(/\s+/g)[0]?.toLowerCase() !== 'mermaid') continue
      const [start, end] = token.map
      if (end - 1 <= start) continue
      lines ??= state.src.split('\n')
      const marker = closingFence.exec(lines[end - 1] || '')?.[1]
      if (marker && marker[0] === token.markup[0] && marker.length >= token.markup.length) {
        token.meta = { ...token.meta, mermaid: true }
      }
    }
  })

  // 图中链接与正文链接一致：绝对地址在新标签页打开，其余不可点击（否则侧边栏自身会被导航走）
  const diagramLinks = (svg: string): string =>
    svg.replace(/<a ([^>]*)>/g, (_tag, attrs: string) => {
      const href = /\bhref="([^"]*)"/.exec(attrs)?.[1] || ''
      if (!isAbsoluteUrl(href)) return '<a>'
      return `<a ${attrs.replace(/\s*\btarget="[^"]*"/g, '')} target="_blank">`
    })

  // pele 按字体测量标签宽度，需与页面实际字体一致，否则文字会溢出节点
  let fontFamily: string | undefined
  const diagramFont = (): string | undefined => {
    if (fontFamily === undefined && typeof document !== 'undefined' && document.body) {
      fontFamily = getComputedStyle(document.body).fontFamily
    }
    return fontFamily || undefined
  }

  // 流式输出时每条增量都重新渲染整段 markdown，同一个已闭合的图表会被反复布局
  // （120 个节点的流程图每次约 3.8ms）。按源码、宽度和字体缓存布局结果；颜色来自
  // --pele-* 变量，不进入缓存键，明暗主题切换无需重绘。
  const DIAGRAM_CACHE_SIZE = 32
  const diagramCache = new Map<string, string>()

  const rememberDiagram = (key: string, svg: string): string => {
    // 页面字体还在加载时测出的宽度会变，这种布局不能留下。
    if (typeof document !== 'undefined' && document.fonts?.status === 'loading') return svg
    if (diagramCache.has(key)) diagramCache.delete(key)
    else if (diagramCache.size >= DIAGRAM_CACHE_SIZE) {
      const oldest = diagramCache.keys().next().value
      if (oldest !== undefined) diagramCache.delete(oldest)
    }
    diagramCache.set(key, svg)
    return svg
  }

  const diagram = (source: string): string => {
    const font = diagramFont()
    // 渲染时拿不到容器宽度，以视口宽度近似：窄侧边栏里横向图改为纵向布局，而不是缩成小字
    const width = (typeof window !== 'undefined' && window.innerWidth) || undefined
    const key = `${width ?? ''}\u0000${font ?? ''}\u0000${source}`
    const cached = diagramCache.get(key)
    if (cached !== undefined) {
      diagramCache.delete(key)
      diagramCache.set(key, cached)
      return cached
    }
    const { svg } = renderDiagram(source, {
      fontFamily: font,
      maxWidth: width,
      linkRel: 'noopener noreferrer'
    })
    return rememberDiagram(key, svg)
  }

  const fence = md.renderer.rules.fence!
  md.renderer.rules.fence = function (tokens, idx, options, env, renderer) {
    const token = tokens[idx]!
    if (token.meta?.mermaid) {
      try {
        return `<div class="md-diagram">${diagramLinks(diagram(token.content))}</div>`
      } catch (error) {
        // 语法错误等回退为普通代码块；错误信息含图表源码，不插入 HTML
        if (!(error instanceof PeleError)) console.warn('Mermaid rendering failed:', error)
      }
    }
    return fence(tokens, idx, options, env, renderer)
  }
}

// 渲染用户提示词中的指令与段中 $skill-name 胶囊
function promptCommandsPlugin(md: MarkdownParser) {
  const isValidDollarPrefix = (src: string, index: number): boolean =>
    index === 0 || !/[A-Za-z0-9_\\$/]/.test(src[index - 1] || '')

  const scanSkillEnd = (src: string, start: number): number => {
    const first = src[start]
    if (!first || !/[A-Za-z0-9]/.test(first)) return -1
    let end = start + 1
    while (end < src.length && /[A-Za-z0-9_-]/.test(src[end]!)) {
      end += 1
    }
    const after = src[end]
    if (after === '$') return -1
    if (after === '.' && src[end + 1] && /[A-Za-z0-9]/.test(src[end + 1]!)) return -1
    return end
  }

  // 在 math_inline 之前识别已知 $skill-name，避免多个 $skill 被 KaTeX 吞成行内公式
  md.inline.ruler.before('math_inline', 'prompt_skill_inline', function (state, silent) {
    const promptTokens = state.env?.promptTokens as
      | RenderMarkdownOptions['promptTokens']
      | undefined
    const knownSkills = promptTokens?.knownSkills
    if (!knownSkills || knownSkills.size === 0) return false

    const start = state.pos
    const src = state.src
    if (src[start] !== '$' || !isValidDollarPrefix(src, start)) return false

    const end = scanSkillEnd(src, start + 1)
    if (end === -1) return false

    const name = src.slice(start + 1, end)
    if (!knownSkills.has(name)) return false

    if (!silent) {
      const token = state.push('prompt_chip', '', 0)
      token.meta = {
        promptChip: {
          kind: 'skill',
          name,
          label: name
        } satisfies PromptChipMeta
      }
    }
    state.pos = end
    return true
  })

  // 仅处理用户消息开头第一个段落的首个 /command（以及 /skill <name>）
  md.core.ruler.after('inline', 'prompt_leading_command', function (state) {
    const promptTokens = state.env?.promptTokens as
      | RenderMarkdownOptions['promptTokens']
      | undefined
    if (!promptTokens) return
    const knownSkills = promptTokens.knownSkills

    const firstBlock = state.tokens[0]
    const firstInline = state.tokens[1]
    if (
      !firstBlock ||
      firstBlock.type !== 'paragraph_open' ||
      !firstInline ||
      firstInline.type !== 'inline' ||
      !firstInline.children?.length
    ) {
      return
    }

    const firstChild = firstInline.children[0]
    if (!firstChild || firstChild.type !== 'text') return

    const match = /^([ \t]*)(\/([A-Za-z0-9_-]+))([\s\S]*)$/.exec(firstChild.content)
    if (!match) return
    const leadingWs = match[1] || ''
    const rawCmd = match[2]!
    const cmdLower = match[3]!.toLowerCase()
    const remainder = match[4] || ''

    // 命令后面必须紧接空白或结尾（避免把 /tmp/foo 或 /a/b 误认成命令）
    if (remainder && !/^\s/.test(remainder)) return
    if (!KNOWN_PROMPT_COMMANDS.has(cmdLower)) return

    const replacement: typeof firstInline.children = []
    if (leadingWs) {
      const wsToken = new state.Token('text', '', 0)
      wsToken.content = leadingWs
      replacement.push(wsToken)
    }

    const cmdToken = new state.Token('prompt_chip', '', 0)
    cmdToken.meta = {
      promptChip: {
        kind: 'command',
        name: cmdLower,
        label: rawCmd.toLowerCase()
      } satisfies PromptChipMeta
    }
    replacement.push(cmdToken)

    let rest = remainder
    if (cmdLower === 'skill' && knownSkills && knownSkills.size > 0) {
      const skillMatch = /^([ \t]+)([A-Za-z0-9][A-Za-z0-9_-]*)([\s\S]*)$/.exec(rest)
      if (skillMatch) {
        const spaces = skillMatch[1]!
        const skillName = skillMatch[2]!
        const afterSkill = skillMatch[3] || ''
        const validBoundary =
          !afterSkill ||
          (afterSkill[0] !== '$' &&
            !(afterSkill[0] === '.' && Boolean(afterSkill[1] && /[A-Za-z0-9]/.test(afterSkill[1]))))
        if (validBoundary && knownSkills.has(skillName)) {
          const spaceToken = new state.Token('text', '', 0)
          spaceToken.content = spaces
          replacement.push(spaceToken)

          const skillToken = new state.Token('prompt_chip', '', 0)
          skillToken.meta = {
            promptChip: {
              kind: 'skill',
              name: skillName,
              label: skillName
            } satisfies PromptChipMeta
          }
          replacement.push(skillToken)
          rest = afterSkill
        }
      }
    }

    if (rest) {
      const restToken = new state.Token('text', '', 0)
      restToken.content = rest
      replacement.push(restToken)
    }

    firstInline.children.splice(0, 1, ...replacement)
  })

  // 将用户消息中的顶层引用块渲染为紧凑可展开的蓝色引用胶囊
  const extractQuoteText = (tokens: ReturnType<MarkdownParser['parse']>, openIdx: number, closeIdx: number): string => {
    const blocks: string[] = []
    for (let i = openIdx + 1; i < closeIdx; i += 1) {
      const tok = tokens[i]!
      if (tok.type === 'inline') {
        if (tok.children?.length) {
          let line = ''
          for (const child of tok.children) {
            if (child.type === 'text' || child.type === 'code_inline' || child.type === 'math_inline') {
              line += child.content
            } else if (child.type === 'softbreak' || child.type === 'hardbreak') {
              line += '\n'
            } else if (child.type === 'prompt_chip') {
              const meta = child.meta?.promptChip as PromptChipMeta | undefined
              if (meta) line += meta.kind === 'skill' ? `$${meta.name}` : meta.label
            }
          }
          if (line.trim()) blocks.push(line.trim())
        } else if (tok.content.trim()) {
          blocks.push(tok.content.trim())
        }
      } else if (tok.type === 'fence' || tok.type === 'code_block' || tok.type === 'math_block') {
        const trimmed = tok.content.trim()
        if (trimmed) blocks.push(trimmed)
      }
    }
    return blocks.join('\n\n').trim()
  }

  md.core.ruler.after('prompt_leading_command', 'prompt_user_quotes', function (state) {
    if (!state.env?.promptTokens) return
    const tokens = state.tokens
    let depth = 0
    let topOpenIdx = -1
    for (let i = 0; i < tokens.length; i += 1) {
      const token = tokens[i]!
      if (token.type === 'blockquote_open') {
        if (depth === 0) topOpenIdx = i
        depth += 1
      } else if (token.type === 'blockquote_close') {
        depth = Math.max(0, depth - 1)
        if (depth === 0 && topOpenIdx !== -1) {
          const fullText = extractQuoteText(tokens, topOpenIdx, i)
          const preview = fullText.replace(/\s+/g, ' ').trim()
          if (preview) {
            const openToken = tokens[topOpenIdx]!
            openToken.meta = { ...openToken.meta, userQuote: { preview, fullText } }
            token.meta = { ...token.meta, userQuoteClose: true }
          }
          topOpenIdx = -1
        }
      }
    }
  })

  const defaultBlockquoteOpen =
    md.renderer.rules['blockquote_open'] ||
    function (tokens, idx, options, env, renderer) {
      return renderer.renderToken(tokens, idx, options)
    }
  const defaultBlockquoteClose =
    md.renderer.rules['blockquote_close'] ||
    function (tokens, idx, options, env, renderer) {
      return renderer.renderToken(tokens, idx, options)
    }

  md.renderer.rules['blockquote_open'] = function (tokens, idx, options, env, renderer) {
    const quote = tokens[idx]?.meta?.userQuote as
      | { preview: string; fullText: string }
      | undefined
    if (!quote) {
      return defaultBlockquoteOpen(tokens, idx, options, env, renderer)
    }
    const escapedFull = md.utils.escapeHtml(quote.fullText)
    const escapedPreview = md.utils.escapeHtml(quote.preview)
    return `<blockquote class="md-quote-chip" data-quote-text="${escapedFull}"><button type="button" class="md-quote-trigger" data-prompt-kind="quote" data-quote-text="${escapedFull}" aria-expanded="false"><span class="md-quote-icon" aria-hidden="true">${PROMPT_QUOTE_ICON_SVG}</span><span class="md-quote-preview">${escapedPreview}</span></button><div class="md-quote-body" hidden>`
  }

  md.renderer.rules['blockquote_close'] = function (tokens, idx, options, env, renderer) {
    if (tokens[idx]?.meta?.userQuoteClose) {
      return '</div></blockquote>\n'
    }
    return defaultBlockquoteClose(tokens, idx, options, env, renderer)
  }

  md.renderer.rules['prompt_chip'] = function (tokens, idx) {
    const meta = tokens[idx]?.meta?.promptChip as PromptChipMeta | undefined
    if (!meta) return ''
    const kind = meta.kind
    const icon = kind === 'skill' ? PROMPT_SKILL_ICON_SVG : PROMPT_COMMAND_ICON_SVG
    const escapedName = md.utils.escapeHtml(meta.name)
    const escapedLabel = md.utils.escapeHtml(meta.label)
    return `<button type="button" class="md-prompt-chip md-prompt-chip-${kind}" data-prompt-kind="${kind}" data-prompt-name="${escapedName}"><span class="md-prompt-chip-icon" aria-hidden="true">${icon}</span><span class="md-prompt-chip-label">${escapedLabel}</span></button>`
  }
}

// 应用插件
md.use(strongCjkQuotePlugin)
md.use(katexPlugin)
md.use(promptCommandsPlugin)
md.use(prismPlugin)
md.use(mermaidPlugin)
md.use(fileLinksPlugin)

const MARKDOWN_CACHE_SIZE = 256
const MARKDOWN_CACHE_MAX_CHARS = 64 * 1024
const markdownCache = new Map<string, string>()

/**
 * 渲染 Markdown 文本为 HTML
 * @param markdown - Markdown 文本
 * @param options - 可选渲染配置（如用户消息中的提示词指令胶囊）
 * @returns 渲染后的 HTML 字符串
 */
export function renderMarkdown(markdown: string, options?: RenderMarkdownOptions): string {
  if (!markdown || typeof markdown !== 'string') return ''
  const hasPromptTokens = Boolean(options?.promptTokens)
  const cacheable =
    !hasPromptTokens &&
    markdown.length <= MARKDOWN_CACHE_MAX_CHARS &&
    // Both backtick and tilde fences can contain width-dependent diagrams.
    !/mermaid/i.test(markdown) &&
    !(typeof document !== 'undefined' && document.fonts?.status === 'loading')
  if (cacheable) {
    const cached = markdownCache.get(markdown)
    if (cached !== undefined) {
      markdownCache.delete(markdown)
      markdownCache.set(markdown, cached)
      return cached
    }
  }
  try {
    const env = hasPromptTokens ? { promptTokens: options?.promptTokens } : {}
    const html = md.render(markdown.replace(/\r\n?/g, '\n'), env)
    if (cacheable) {
      if (markdownCache.size >= MARKDOWN_CACHE_SIZE) {
        const oldest = markdownCache.keys().next().value
        if (oldest !== undefined) markdownCache.delete(oldest)
      }
      markdownCache.set(markdown, html)
    }
    return html
  } catch (error) {
    console.error('Markdown rendering failed:', error)
    return `<pre>${md.utils.escapeHtml(markdown)}</pre>`
  }
}
