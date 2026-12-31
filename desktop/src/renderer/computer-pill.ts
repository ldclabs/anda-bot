import type { ComputerPillBridge, ComputerPillDock, ComputerPillView } from '../shared/computer'

declare global {
  interface Window {
    andaPill?: ComputerPillBridge
  }
}

interface PillCopy {
  stop: string
  expand: string
  deny: string
  denyAndStop: string
  approveOnce: string
  allow: string
  dragHandle: string
  movedLeft: string
  movedRight: string
  movedUp: string
  movedDown: string
  docked: Record<ComputerPillDock, string>
}

function copyFor(lang: string): PillCopy {
  if (lang.toLowerCase().startsWith('zh')) {
    return {
      stop: '停止执行',
      expand: '展开 Anda 窗口',
      deny: '拒绝',
      denyAndStop: '拒绝并停止',
      approveOnce: '批准一次',
      allow: '允许',
      dragHandle: '拖动或使用方向键移动 Anda 状态条，单击切换停靠位置',
      movedLeft: '状态条已向左移动',
      movedRight: '状态条已向右移动',
      movedUp: '状态条已向上移动',
      movedDown: '状态条已向下移动',
      docked: {
        'top-center': '状态条已停靠到顶部居中',
        'top-right': '状态条已停靠到右上角',
        'top-left': '状态条已停靠到左上角',
        'bottom-center': '状态条已停靠到底部居中'
      }
    }
  }
  return {
    stop: 'Stop task',
    expand: 'Open Anda window',
    deny: 'Deny',
    denyAndStop: 'Deny & Stop',
    approveOnce: 'Approve Once',
    allow: 'Allow',
    dragHandle: 'Move Anda status bar. Drag, use arrow keys, or click to cycle dock position.',
    movedLeft: 'Status bar moved left',
    movedRight: 'Status bar moved right',
    movedUp: 'Status bar moved up',
    movedDown: 'Status bar moved down',
    docked: {
      'top-center': 'Status bar docked top center',
      'top-right': 'Status bar docked top right',
      'top-left': 'Status bar docked top left',
      'bottom-center': 'Status bar docked bottom center'
    }
  }
}

/** Electron's `CommandOrControl+Shift+Escape`, as the keyboard spells it. */
function hotkeyLabel(accelerator: string): string {
  return accelerator
    .replace(/CommandOrControl|CmdOrCtrl/, navigator.platform.startsWith('Mac') ? 'Cmd' : 'Ctrl')
    .replace('Escape', 'Esc')
}

const pill = document.getElementById('pill') as HTMLElement
const dragHandle = document.getElementById('drag-handle') as HTMLButtonElement
const titleEl = document.getElementById('pill-title') as HTMLElement
const subtitleEl = document.getElementById('pill-subtitle') as HTMLElement
const actionsEl = document.getElementById('pill-actions') as HTMLElement
const bodyEl = document.getElementById('pill-body') as HTMLElement
const liveEl = document.getElementById('live-status') as HTMLElement

const bridge = window.andaPill
let currentState: ComputerPillView | null = null
let currentCopy = copyFor('en')
let liveClearTimer: number | undefined
const dockOrder: ComputerPillDock[] = ['top-center', 'top-right', 'top-left', 'bottom-center']
let dockIndex = 0

function announce(message: string): void {
  liveEl.textContent = message
  window.clearTimeout(liveClearTimer)
  liveClearTimer = window.setTimeout(() => {
    liveEl.textContent = ''
  }, 1000)
}

function makeSvg(pathData: string, size = 14): SVGSVGElement {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg')
  svg.setAttribute('width', String(size))
  svg.setAttribute('height', String(size))
  svg.setAttribute('viewBox', '0 0 24 24')
  svg.setAttribute('fill', 'none')
  svg.setAttribute('aria-hidden', 'true')
  const path = document.createElementNS('http://www.w3.org/2000/svg', 'path')
  path.setAttribute('d', pathData)
  path.setAttribute('fill', 'currentColor')
  svg.appendChild(path)
  return svg
}

function iconButton(
  label: string,
  svgPath: string,
  className: string,
  onClick: () => void,
  tooltip?: string
): HTMLButtonElement {
  const btn = document.createElement('button')
  btn.type = 'button'
  btn.className = className
  btn.setAttribute('aria-label', label)
  if (tooltip) btn.title = tooltip
  btn.appendChild(makeSvg(svgPath))
  btn.addEventListener('click', onClick)
  return btn
}

const EXPAND_SVG =
  'M14 4h6v6h-2V7.41l-5.29 5.3-1.42-1.42L16.59 6H14V4ZM5 7h5v2H7v8h8v-3h2v5H5V7Z'
const STOP_SVG = 'M7 7h10v10H7V7Z'

let shownActions = ''

/**
 * The header's buttons. They stay in place while a step update leaves them the same: replacing
 * one between press and release would lose the click, and one of them is Stop.
 */
function renderActions(state: ComputerPillView, hotkey: string): void {
  const ended = state.mode === 'handoff' || state.mode === 'completed'
  const actions = `${ended} ${state.language} ${hotkey}`
  if (actions === shownActions) return
  shownActions = actions

  actionsEl.replaceChildren()
  if (ended) {
    const expandBtn = document.createElement('button')
    expandBtn.type = 'button'
    expandBtn.className = 'text-pill-btn'
    expandBtn.textContent = state.language.toLowerCase().startsWith('zh') ? '展开对话' : 'Open Anda'
    expandBtn.addEventListener('click', () => void bridge?.invoke({ action: 'expand_main' }))
    actionsEl.appendChild(expandBtn)
  } else {
    actionsEl.appendChild(
      iconButton(
        currentCopy.expand,
        EXPAND_SVG,
        'icon-btn',
        () => void bridge?.invoke({ action: 'expand_main' }),
        currentCopy.expand
      )
    )
    actionsEl.appendChild(
      iconButton(
        `${currentCopy.stop} (${hotkey})`,
        STOP_SVG,
        'icon-btn stop',
        () => void bridge?.invoke({ action: 'stop' }),
        `${currentCopy.stop} · ${hotkey}`
      )
    )
  }
}

function render(state: ComputerPillView): void {
  currentState = state
  currentCopy = copyFor(state.language)
  const hotkey = hotkeyLabel(state.hotkey)

  const langTag = state.language.toLowerCase().startsWith('zh') ? 'zh-Hans' : 'en'
  document.documentElement.lang = langTag
  document.documentElement.dataset.theme = state.theme
  dragHandle.setAttribute('aria-label', currentCopy.dragHandle)

  const expanded = state.mode === 'lease_prompt' || state.mode === 'confirming'
  pill.classList.toggle('expanded', expanded)
  pill.dataset.mode = state.mode
  pill.dataset.accent = state.accent

  titleEl.textContent = state.title
  subtitleEl.textContent = state.subtitle
  renderActions(state, hotkey)

  bodyEl.replaceChildren()
  if (!expanded) {
    bodyEl.hidden = true
    return
  }

  bodyEl.hidden = false
  if (state.detail) {
    const detail = document.createElement('p')
    detail.className = 'detail'
    detail.textContent = state.detail
    bodyEl.appendChild(detail)
  }

  if (state.preview) {
    const preview = document.createElement('pre')
    preview.className = 'preview'
    preview.textContent = state.preview
    bodyEl.appendChild(preview)
  }

  const promptId = state.promptId
  if (state.mode === 'lease_prompt' && promptId && state.leaseOptions) {
    const list = document.createElement('div')
    list.className = 'window-list'
    for (const option of state.leaseOptions) {
      const btn = document.createElement('button')
      btn.type = 'button'
      btn.className = option.index === 1 ? 'window-btn recommended' : 'window-btn'
      const label = document.createElement('span')
      label.className = 'window-btn-label'
      label.textContent = option.title
        ? `${option.appName} — ${option.title}`
        : option.appName
      const badge = document.createElement('span')
      badge.className = 'window-btn-badge'
      badge.textContent = currentCopy.allow
      btn.append(label, badge)
      btn.addEventListener('click', () => {
        void bridge?.invoke({ action: 'resolve_prompt', promptId, response: option.index })
      })
      list.appendChild(btn)
    }
    bodyEl.appendChild(list)

    const footer = document.createElement('div')
    footer.className = 'card-footer'
    const hint = document.createElement('span')
    hint.className = 'hotkey-hint'
    hint.textContent = `${hotkey} · ${currentCopy.stop}`
    const denyBtn = document.createElement('button')
    denyBtn.type = 'button'
    denyBtn.className = 'btn danger'
    denyBtn.textContent = currentCopy.deny
    denyBtn.addEventListener('click', () => {
      void bridge?.invoke({ action: 'resolve_prompt', promptId, response: 0 })
    })
    footer.append(hint, denyBtn)
    bodyEl.appendChild(footer)
    return
  }

  if (state.mode === 'confirming' && promptId) {
    const footer = document.createElement('div')
    footer.className = 'card-footer'
    const hint = document.createElement('span')
    hint.className = 'hotkey-hint'
    hint.textContent = hotkey
    const btns = document.createElement('div')
    btns.className = 'footer-buttons'

    const denyBtn = document.createElement('button')
    denyBtn.type = 'button'
    denyBtn.className = 'btn danger'
    denyBtn.textContent = currentCopy.denyAndStop
    denyBtn.addEventListener('click', () => {
      void bridge?.invoke({ action: 'resolve_prompt', promptId, response: 0 })
    })

    const approveBtn = document.createElement('button')
    approveBtn.type = 'button'
    approveBtn.className = 'btn primary'
    approveBtn.textContent = currentCopy.approveOnce
    approveBtn.addEventListener('click', () => {
      void bridge?.invoke({ action: 'resolve_prompt', promptId, response: 1 })
    })

    btns.append(denyBtn, approveBtn)
    footer.append(hint, btns)
    bodyEl.appendChild(footer)
  }
}

// Dragging with Pointer Capture (>= 4px threshold so clicks cycle dock position without jumping).
let dragging = false
let pointerDown = false
let startScreenX = 0
let startScreenY = 0
let lastScreenX = 0
let lastScreenY = 0

dragHandle.addEventListener('pointerdown', (event) => {
  if (event.button !== 0) return
  pointerDown = true
  dragging = false
  startScreenX = event.screenX
  startScreenY = event.screenY
  lastScreenX = event.screenX
  lastScreenY = event.screenY
  dragHandle.setPointerCapture(event.pointerId)
})

dragHandle.addEventListener('pointermove', (event) => {
  if (!pointerDown || !dragHandle.hasPointerCapture(event.pointerId)) return
  const totalDx = event.screenX - startScreenX
  const totalDy = event.screenY - startScreenY
  if (!dragging && Math.hypot(totalDx, totalDy) < 4) return
  if (!dragging) {
    dragging = true
    dragHandle.classList.add('dragging')
  }
  const dx = event.screenX - lastScreenX
  const dy = event.screenY - lastScreenY
  lastScreenX = event.screenX
  lastScreenY = event.screenY
  if (dx !== 0 || dy !== 0) {
    void bridge?.invoke({ action: 'move_by', dx, dy })
  }
})

dragHandle.addEventListener('lostpointercapture', () => {
  pointerDown = false
  dragHandle.classList.remove('dragging')
})

dragHandle.addEventListener('click', () => {
  // Releasing a drag also clicks, once the capture is gone. That click must not dock the bar.
  if (dragging) {
    dragging = false
    return
  }
  dockIndex = (dockIndex + 1) % dockOrder.length
  const next = dockOrder[dockIndex]!
  void bridge?.invoke({ action: 'dock', position: next })
  announce(currentCopy.docked[next])
})

dragHandle.addEventListener('keydown', (event) => {
  const step = 20
  let dx = 0
  let dy = 0
  let note = ''
  switch (event.key) {
    case 'ArrowLeft':
      dx = -step
      note = currentCopy.movedLeft
      break
    case 'ArrowRight':
      dx = step
      note = currentCopy.movedRight
      break
    case 'ArrowUp':
      dy = -step
      note = currentCopy.movedUp
      break
    case 'ArrowDown':
      dy = step
      note = currentCopy.movedDown
      break
    default:
      return
  }
  event.preventDefault()
  void bridge?.invoke({ action: 'move_by', dx, dy })
  announce(note)
})

if (bridge) {
  bridge.onState(render)
  void bridge.invoke({ action: 'ready' })
}
if (!currentState) {
  render({
    mode: 'executing',
    theme: 'system',
    language: navigator.language || 'en',
    title: navigator.language.toLowerCase().startsWith('zh') ? '正在执行' : 'Running',
    subtitle: 'Anda Computer Use',
    accent: 'background',
    hotkey: 'Cmd+Shift+Esc'
  })
}
