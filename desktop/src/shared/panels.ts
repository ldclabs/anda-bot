/**
 * The workbench canvas: the chat and the open panels tile the space beside
 * the sidebar as a tree of splits, and any panel can open in a window of its
 * own instead. A pane on the canvas holds one panel or several as tabs, one
 * shown at a time. Edges are in reading order: `start` is the left in a
 * left-to-right interface and the right in a right-to-left one.
 */
export type PanelTab = 'resources' | 'changes' | 'terminal' | 'browser'
/** `launcher` is drawn only while the side panel is open with nothing in it; no tree saves it. */
export type PaneId = 'chat' | 'launcher' | PanelTab
export type PanelEdge = 'start' | 'end' | 'top' | 'bottom'
export const PANEL_TABS: readonly PanelTab[] = ['resources', 'changes', 'terminal', 'browser']
export const PANEL_EDGES: readonly PanelEdge[] = ['start', 'end', 'top', 'bottom']

/**
 * One pane on the canvas. `pane` is what it shows; `tabs`, when it holds more
 * than one panel, lists them all in tab order, `pane` among them.
 */
export interface PaneLeaf {
  pane: PaneId
  tabs?: PanelTab[]
}
/** Children side by side (`row`) or stacked (`column`), with sizes that sum to 1. */
export interface PaneSplit {
  axis: 'row' | 'column'
  children: LayoutNode[]
  sizes: number[]
}
export type LayoutNode = PaneLeaf | PaneSplit

export const defaultWorkbench: LayoutNode = { pane: 'chat' }

export function isPanelTab(value: unknown): value is PanelTab {
  return PANEL_TABS.includes(value as PanelTab)
}
export function isPanelEdge(value: unknown): value is PanelEdge {
  return PANEL_EDGES.includes(value as PanelEdge)
}
export function isSplit(node: LayoutNode): node is PaneSplit {
  return 'axis' in node
}

function record(value: unknown): Record<string, unknown> | null {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null
}
/**
 * Exactly a canvas: the chat once, each panel at most once, tabs only in a
 * pane of two panels or more, splits of two to eight children with positive
 * sizes summing to 1, at most eight deep.
 */
export function validWorkbench(value: unknown): value is LayoutNode {
  const seen = new Set<string>()
  const valid = (node: unknown, depth: number): boolean => {
    const item = record(node)
    if (!item || depth > 8) return false
    const keys = Object.keys(item)
    if ('pane' in item) {
      const { pane, tabs } = item
      if (!(pane === 'chat' || isPanelTab(pane))) return false
      let ids: string[]
      if (keys.length === 1) ids = [pane]
      else if (
        keys.length === 2 &&
        Array.isArray(tabs) &&
        tabs.length >= 2 &&
        tabs.every(isPanelTab) &&
        tabs.includes(pane as PanelTab)
      )
        ids = tabs
      else return false
      for (const id of ids) {
        if (seen.has(id)) return false
        seen.add(id)
      }
      return true
    }
    const { axis, children, sizes } = item
    return (
      keys.length === 3 &&
      (axis === 'row' || axis === 'column') &&
      Array.isArray(children) &&
      Array.isArray(sizes) &&
      children.length >= 2 &&
      children.length <= 8 &&
      sizes.length === children.length &&
      sizes.every((size) => typeof size === 'number' && size > 0 && Number.isFinite(size)) &&
      Math.abs(sizes.reduce((sum: number, size: number) => sum + size, 0) - 1) < 0.01 &&
      children.every((child) => valid(child, depth + 1))
    )
  }
  return valid(value, 0) && seen.has('chat')
}
export function validDetached(value: unknown): value is PanelTab[] {
  return Array.isArray(value) && value.every(isPanelTab) && new Set(value).size === value.length
}

/** What a pane holds: its tabs, or the one thing it shows. */
export function leafTabs(leaf: PaneLeaf): PaneId[] {
  return leaf.tabs ?? [leaf.pane]
}
/** Everything open on the canvas, tabs not shown included. */
export function panes(node: LayoutNode): PaneId[] {
  return isSplit(node) ? node.children.flatMap(panes) : leafTabs(node)
}
export function hasPane(node: LayoutNode, id: PaneId): boolean {
  return panes(node).includes(id)
}
/** The pane holding `id`. */
export function leafOf(node: LayoutNode, id: PaneId): PaneLeaf | undefined {
  if (!isSplit(node)) return leafTabs(node).includes(id) ? node : undefined
  for (const child of node.children) {
    const leaf = leafOf(child, id)
    if (leaf) return leaf
  }
  return undefined
}
/** The panels in the pane holding `id`, in tab order. */
export function tabsOf(node: LayoutNode, id: PaneId): PanelTab[] {
  const leaf = leafOf(node, id)
  return leaf ? leafTabs(leaf).filter(isPanelTab) : []
}
/** `id` is the tab its pane shows. */
export function isShown(node: LayoutNode, id: PaneId): boolean {
  return leafOf(node, id)?.pane === id
}
/** Merges a split into its parent when they share an axis, and a split of one into its child. */
function normalize(split: PaneSplit): LayoutNode {
  const children: LayoutNode[] = []
  const sizes: number[] = []
  split.children.forEach((child, i) => {
    if (isSplit(child) && child.axis === split.axis)
      child.children.forEach((grandchild, j) => {
        children.push(grandchild)
        sizes.push(split.sizes[i]! * child.sizes[j]!)
      })
    else {
      children.push(child)
      sizes.push(split.sizes[i]!)
    }
  })
  if (children.length === 1) return children[0]!
  const total = sizes.reduce((sum, size) => sum + size, 0)
  // Rounded, so a saved layout reads 0.58 rather than 0.5800000000000001.
  return {
    axis: split.axis,
    children,
    sizes: sizes.map((size) => Math.round((size / total) * 1e6) / 1e6)
  }
}
/** A pane without the tab `id`: the next tab shows in its place, and an emptied pane goes. */
function withoutTab(leaf: PaneLeaf, id: PaneId): PaneLeaf | null {
  const tabs = leafTabs(leaf)
  const index = tabs.indexOf(id)
  if (index < 0) return leaf
  const rest = tabs.filter((tab) => tab !== id)
  if (!rest.length) return null
  const pane = leaf.pane === id ? rest[Math.min(index, rest.length - 1)]! : leaf.pane
  return rest.length > 1 ? { pane, tabs: rest as PanelTab[] } : { pane }
}
export function removePane(node: LayoutNode, id: PaneId): LayoutNode {
  if (!isSplit(node)) return withoutTab(node, id) ?? node
  const children: LayoutNode[] = []
  const sizes: number[] = []
  node.children.forEach((child, i) => {
    const next = isSplit(child) ? removePane(child, id) : withoutTab(child, id)
    if (!next) return
    children.push(next)
    sizes.push(node.sizes[i]!)
  })
  return normalize({ axis: node.axis, children, sizes })
}
const axisOf = (edge: PanelEdge) => (edge === 'start' || edge === 'end' ? 'row' : 'column')
const leadsWith = (edge: PanelEdge) => edge === 'start' || edge === 'top'
/**
 * Puts `id` in a pane of its own on `side` of the pane holding `target`, in
 * half of its room. A tab can leave its pane this way and land beside it.
 */
export function splitPane(
  node: LayoutNode,
  target: PaneId,
  id: PaneId,
  side: PanelEdge
): LayoutNode {
  const base = removePane(node, id)
  // Out of its own pane: beside the tabs it leaves there.
  const anchor = target === id ? leafOf(node, id)?.tabs?.find((tab) => tab !== id) : target
  if (!anchor || !hasPane(base, anchor)) return node
  const holds = (child: LayoutNode) => !isSplit(child) && leafTabs(child).includes(anchor)
  const axis = axisOf(side)
  const before = leadsWith(side)
  const place = (current: LayoutNode): LayoutNode => {
    if (!isSplit(current)) {
      if (!holds(current)) return current
      const pair = before ? [{ pane: id }, current] : [current, { pane: id }]
      return { axis, children: pair, sizes: [0.5, 0.5] }
    }
    const index = current.children.findIndex(holds)
    if (index >= 0 && current.axis === axis) {
      const children = [...current.children]
      const sizes = [...current.sizes]
      const half = sizes[index]! / 2
      sizes[index] = half
      const at = before ? index : index + 1
      children.splice(at, 0, { pane: id })
      sizes.splice(at, 0, half)
      return { axis, children, sizes }
    }
    return normalize({ ...current, children: current.children.map(place) })
  }
  return place(base)
}
/** Puts the pane holding `id`, tabs and all, along a whole edge of the canvas. */
export function edgePane(node: LayoutNode, id: PaneId, edge: PanelEdge, share = 0.35): LayoutNode {
  const pane = leafOf(node, id) ?? { pane: id }
  const base = leafTabs(pane).reduce(removePane, node)
  return normalize(
    leadsWith(edge)
      ? { axis: axisOf(edge), children: [pane, base], sizes: [share, 1 - share] }
      : { axis: axisOf(edge), children: [base, pane], sizes: [1 - share, share] }
  )
}
/** Adds `id` to the pane holding `target` as the tab after it, and shows it. */
export function addTab(node: LayoutNode, id: PanelTab, target: PaneId): LayoutNode {
  if (target === id || !hasPane(node, target) || leafOf(node, target)?.pane === 'chat') return node
  const join = (current: LayoutNode): LayoutNode => {
    if (isSplit(current)) return { ...current, children: current.children.map(join) }
    const tabs = leafTabs(current)
    if (!tabs.includes(target)) return current
    const next = tabs.filter((tab) => tab !== id) as PanelTab[]
    next.splice(next.indexOf(target as PanelTab) + 1, 0, id)
    return { pane: id, tabs: next }
  }
  return join(removePane(node, id))
}
/** Shows the tab `id` in its pane. */
export function selectTab(node: LayoutNode, id: PanelTab): LayoutNode {
  if (isShown(node, id) || !hasPane(node, id)) return node
  const select = (current: LayoutNode): LayoutNode =>
    isSplit(current)
      ? { ...current, children: current.children.map(select) }
      : current.tabs?.includes(id)
        ? { ...current, pane: id }
        : current
  return select(node)
}
/**
 * Where an opened panel goes: beside the chat at the end, then as a tab of
 * the pane holding the last panel.
 */
export function addPane(node: LayoutNode, id: PanelTab): LayoutNode {
  if (hasPane(node, id)) return node
  const last = panes(node).filter(isPanelTab).at(-1)
  return last ? addTab(node, id, last) : edgePane(node, id, 'end', 0.42)
}
/** Swaps the panes holding `a` and `b`, tabs and all. */
export function swapPanes(node: LayoutNode, a: PaneId, b: PaneId): LayoutNode {
  const first = leafOf(node, a)
  const second = leafOf(node, b)
  if (!first || !second || first === second) return node
  const swap = (current: LayoutNode): LayoutNode =>
    isSplit(current)
      ? { ...current, children: current.children.map(swap) }
      : current === first
        ? second
        : current === second
          ? first
          : current
  return swap(node)
}
/** The split at `path` (child indices from the root). */
export function splitAt(node: LayoutNode, path: readonly number[]): PaneSplit | undefined {
  let current: LayoutNode | undefined = node
  for (const index of path)
    current = current && isSplit(current) ? current.children[index] : undefined
  return current && isSplit(current) ? current : undefined
}
export function resizeSplit(
  node: LayoutNode,
  path: readonly number[],
  sizes: number[]
): LayoutNode {
  if (!isSplit(node)) return node
  if (!path.length) return { ...node, sizes }
  const [index, ...rest] = path
  return {
    ...node,
    children: node.children.map((child, i) =>
      i === index ? resizeSplit(child, rest, sizes) : child
    )
  }
}
/** A stored canvas, without the panels that open in their own windows. */
export function readWorkbench(value: unknown, detached: readonly PanelTab[]): LayoutNode {
  const tree = validWorkbench(value) ? value : defaultWorkbench
  return detached.reduce(removePane, tree)
}

/** A transcript link to a workspace file, shown in Resources. */
export interface FileRequest {
  id: number
  path: string
  line?: number
}
/**
 * What a detached panel shows of the chat open in the main window. Main only
 * relays it, so the attachments' type is the renderer's.
 */
export interface PanelContext<Attachment = unknown> {
  source: string
  workspace?: string
  branch: string
  resources: Attachment[]
  sessionFiles: string[]
  fileRequest: FileRequest | null
  changeFocus: { id: number; path: string } | null
}
export type PanelRequest =
  /** Main window: open the panel's window, or bring it forward; `at` is a screen point to open at. */
  | { action: 'open'; tab: PanelTab; focus: boolean; at?: { x: number; y: number } }
  /** A panel window: close and go back into the canvas, along `edge` if given. */
  | { action: 'dock'; tab: PanelTab; edge?: PanelEdge }
  /** Main window: the chat the panel windows follow. */
  | { action: 'context'; context: PanelContext }
  /** A panel window: what it shows at startup. */
  | { action: 'state' }
export interface PanelWindowState {
  tab: PanelTab
  context: PanelContext | null
  preferences: import('./contract').Preferences
  platform: string
  fullScreen: boolean
}
/** Main window: a panel window opened or closed, or asked to go back into the canvas. */
export interface PanelWindowEvent {
  tab: PanelTab
  open: boolean
  dock?: PanelEdge | 'canvas'
}
