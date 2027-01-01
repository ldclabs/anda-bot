/**
 * Global hotkey validation, keyboard-event recording, and platform display
 * formatting for Electron `globalShortcut` accelerators.
 */

/**
 * Default global hotkey for Dynamic Island voice input.
 * Avoids macOS Spotlight (Cmd+Space), Voice AI / Siri (Cmd+Shift+Space),
 * Finder Search (Cmd+Opt+Space), Input switching (Ctrl+Space / Ctrl+Opt+Space),
 * and VS Code parameter hints (Ctrl+Shift+Space).
 */
export const DEFAULT_ISLAND_VOICE_HOTKEY = 'Alt+Shift+Space'

const PRIMARY_MODIFIERS = new Set([
  'CommandOrControl',
  'CmdOrCtrl',
  'Command',
  'Cmd',
  'Control',
  'Ctrl',
  'Alt',
  'Option',
  'Super'
])

const MODIFIER_CANONICAL: Record<string, string> = {
  commandorcontrol: 'CommandOrControl',
  cmdorctrl: 'CommandOrControl',
  command: 'Command',
  cmd: 'Command',
  control: 'Control',
  ctrl: 'Control',
  alt: 'Alt',
  option: 'Alt',
  super: 'Super',
  meta: 'Super',
  shift: 'Shift'
}

const MODIFIER_ORDER = ['CommandOrControl', 'Command', 'Control', 'Alt', 'Shift', 'Super']

const SPECIAL_KEYS: Record<string, string> = {
  space: 'Space',
  tab: 'Tab',
  backspace: 'Backspace',
  delete: 'Delete',
  insert: 'Insert',
  return: 'Return',
  enter: 'Return',
  up: 'Up',
  down: 'Down',
  left: 'Left',
  right: 'Right',
  home: 'Home',
  end: 'End',
  pageup: 'PageUp',
  pagedown: 'PageDown',
  plus: 'Plus',
  minus: '-',
  equal: '='
}

const PUNCTUATION_KEYS = new Set(['-', '=', '[', ']', '\\', ';', "'", ',', '.', '/', '`'])

const CODE_TO_KEY: Record<string, string> = {
  Space: 'Space',
  Tab: 'Tab',
  Backspace: 'Backspace',
  Delete: 'Delete',
  Insert: 'Insert',
  Enter: 'Return',
  ArrowUp: 'Up',
  ArrowDown: 'Down',
  ArrowLeft: 'Left',
  ArrowRight: 'Right',
  Home: 'Home',
  End: 'End',
  PageUp: 'PageUp',
  PageDown: 'PageDown',
  Minus: '-',
  Equal: '=',
  BracketLeft: '[',
  BracketRight: ']',
  Backslash: '\\',
  Semicolon: ';',
  Quote: "'",
  Comma: ',',
  Period: '.',
  Slash: '/',
  Backquote: '`'
}

const MODIFIER_CODES = new Set([
  'ShiftLeft',
  'ShiftRight',
  'ControlLeft',
  'ControlRight',
  'AltLeft',
  'AltRight',
  'MetaLeft',
  'MetaRight',
  'CapsLock'
])

function isFunctionKey(key: string): boolean {
  const match = /^F(\d{1,2})$/i.exec(key)
  if (!match) return false
  const num = Number(match[1])
  return num >= 1 && num <= 24
}

function normalizeKeyToken(raw: string): string | null {
  const trimmed = raw.trim()
  if (!trimmed) return null
  if (/^[a-zA-Z0-9]$/.test(trimmed)) return trimmed.toUpperCase()
  if (isFunctionKey(trimmed)) return trimmed.toUpperCase()
  if (PUNCTUATION_KEYS.has(trimmed)) return trimmed
  const special = SPECIAL_KEYS[trimmed.toLowerCase()]
  return special ?? null
}

/**
 * Validates and canonicalizes an Electron global hotkey string.
 * Requires a primary modifier (Cmd/Ctrl/Alt/Super) or a Function key (F1-F24)
 * so global shortcuts cannot hijack normal typing, and forbids Escape (reserved
 * for cancelling and the Computer Use emergency stop).
 */
export function normalizeGlobalHotkey(accelerator: string): string | null {
  if (typeof accelerator !== 'string') return null
  const trimmed = accelerator.trim()
  if (!trimmed || trimmed.length > 64) return null
  const parts = trimmed.split('+').map((part) => part.trim())
  if (parts.some((part) => !part)) return null

  const rawKey = parts.pop()!
  const lowerKey = rawKey.toLowerCase()
  if (lowerKey === 'escape' || lowerKey === 'esc') return null
  if (MODIFIER_CANONICAL[lowerKey]) return null

  const key = normalizeKeyToken(rawKey)
  if (!key) return null

  const modifiers = new Set<string>()
  for (const part of parts) {
    const mod = MODIFIER_CANONICAL[part.toLowerCase()]
    if (!mod || modifiers.has(mod)) return null
    modifiers.add(mod)
  }

  const hasPrimary = [...modifiers].some((mod) => PRIMARY_MODIFIERS.has(mod))
  if (!hasPrimary && !isFunctionKey(key)) return null

  const ordered = MODIFIER_ORDER.filter((mod) => modifiers.has(mod))
  return [...ordered, key].join('+')
}

export function isValidGlobalHotkey(accelerator: string): boolean {
  return normalizeGlobalHotkey(accelerator) !== null
}

/**
 * Builds a canonical Electron accelerator from a DOM `keydown` event.
 * Uses `event.code` so macOS Option dead keys / composed glyphs still map cleanly.
 * Returns `null` for modifier-only presses, Escape, or combos without a primary modifier.
 */
export function hotkeyFromKeyboardEvent(
  event: Pick<KeyboardEvent, 'code' | 'key' | 'metaKey' | 'ctrlKey' | 'altKey' | 'shiftKey'>,
  platform: string
): string | null {
  if (!event.code || MODIFIER_CODES.has(event.code) || event.code === 'Escape') return null

  let key: string | null = null
  const letter = /^Key([A-Z])$/.exec(event.code)
  const digit = /^Digit([0-9])$/.exec(event.code)
  if (letter) key = letter[1]!
  else if (digit) key = digit[1]!
  else if (isFunctionKey(event.code)) key = event.code.toUpperCase()
  else if (CODE_TO_KEY[event.code]) key = CODE_TO_KEY[event.code]!

  if (!key) return null

  const isMac = platform === 'darwin' || platform.toLowerCase().startsWith('mac')
  const parts: string[] = []
  if (isMac) {
    if (event.metaKey) parts.push('CommandOrControl')
    if (event.ctrlKey) parts.push('Control')
    if (event.altKey) parts.push('Alt')
    if (event.shiftKey) parts.push('Shift')
  } else {
    if (event.ctrlKey) parts.push('CommandOrControl')
    if (event.altKey) parts.push('Alt')
    if (event.shiftKey) parts.push('Shift')
    if (event.metaKey) parts.push('Super')
  }

  parts.push(key)
  return normalizeGlobalHotkey(parts.join('+'))
}

const MAC_KEY_SYMBOLS: Record<string, string> = {
  CommandOrControl: '⌘',
  CmdOrCtrl: '⌘',
  Command: '⌘',
  Cmd: '⌘',
  Control: '⌃',
  Ctrl: '⌃',
  Alt: '⌥',
  Option: '⌥',
  Shift: '⇧',
  Super: '⌘',
  Escape: 'Esc',
  Return: '↩',
  Enter: '↩',
  Backspace: '⌫',
  Delete: '⌦',
  Tab: '⇥',
  Up: '↑',
  Down: '↓',
  Left: '←',
  Right: '→'
}

/** Formats an Electron accelerator for display on macOS (`⌥⇧Space`) or Windows/Linux (`Alt+Shift+Space`). */
export function formatHotkey(accelerator: string, platform: string): string {
  if (!accelerator) return ''
  const isMac = platform === 'darwin' || platform.toLowerCase().startsWith('mac')
  const parts = accelerator.split('+').map((part) => part.trim()).filter(Boolean)
  if (isMac) {
    return parts.map((part) => MAC_KEY_SYMBOLS[part] ?? part).join('')
  }
  return parts
    .map((part) => {
      if (part === 'CommandOrControl' || part === 'CmdOrCtrl') return 'Ctrl'
      if (part === 'Option') return 'Alt'
      if (part === 'Escape') return 'Esc'
      return part
    })
    .join('+')
}
