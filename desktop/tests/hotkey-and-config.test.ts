import { describe, expect, test } from 'vitest'
import {
  DEFAULT_ISLAND_VOICE_HOTKEY,
  formatHotkey,
  hotkeyFromKeyboardEvent,
  isValidGlobalHotkey,
  normalizeGlobalHotkey
} from '../src/shared/hotkey'
import { readComputerUseEnabled, setComputerUseEnabled } from '../src/shared/computer-config'

describe('Global voice hotkey helpers', () => {
  test('uses Alt+Shift+Space as conflict-free default', () => {
    expect(DEFAULT_ISLAND_VOICE_HOTKEY).toBe('Alt+Shift+Space')
    expect(isValidGlobalHotkey(DEFAULT_ISLAND_VOICE_HOTKEY)).toBe(true)
  })

  test('normalizes valid accelerators and rejects unsafe or invalid ones', () => {
    expect(normalizeGlobalHotkey('shift+option+space')).toBe('Alt+Shift+Space')
    expect(normalizeGlobalHotkey('CmdOrCtrl+Shift+k')).toBe('CommandOrControl+Shift+K')
    expect(normalizeGlobalHotkey('ctrl+alt+v')).toBe('Control+Alt+V')
    expect(normalizeGlobalHotkey('F8')).toBe('F8')

    // Bare keys, Shift-only text keys, and Escape are rejected.
    expect(normalizeGlobalHotkey('')).toBeNull()
    expect(normalizeGlobalHotkey('Space')).toBeNull()
    expect(normalizeGlobalHotkey('Shift+A')).toBeNull()
    expect(normalizeGlobalHotkey('Shift+Space')).toBeNull()
    expect(normalizeGlobalHotkey('CommandOrControl+Shift+Escape')).toBeNull()
    expect(normalizeGlobalHotkey('Alt+Esc')).toBeNull()
    expect(normalizeGlobalHotkey('Alt+Alt+K')).toBeNull()
    expect(normalizeGlobalHotkey('Alt+')).toBeNull()
  })

  test('records hotkeys from KeyboardEvent.code even with macOS Option glyphs', () => {
    // On macOS, Option+Shift+Space yields a non-breaking space in `key`, while `code` is 'Space'.
    expect(
      hotkeyFromKeyboardEvent(
        { code: 'Space', key: '\u00a0', metaKey: false, ctrlKey: false, altKey: true, shiftKey: true },
        'darwin'
      )
    ).toBe('Alt+Shift+Space')

    // Option+V produces '√' in `key` on macOS, but `code` is 'KeyV'.
    expect(
      hotkeyFromKeyboardEvent(
        { code: 'KeyV', key: '√', metaKey: false, ctrlKey: false, altKey: true, shiftKey: false },
        'darwin'
      )
    ).toBe('Alt+V')

    // Distinguishes Cmd vs Ctrl on macOS, and maps Ctrl to CommandOrControl on Windows/Linux.
    expect(
      hotkeyFromKeyboardEvent(
        { code: 'KeyM', key: 'm', metaKey: true, ctrlKey: false, altKey: true, shiftKey: false },
        'darwin'
      )
    ).toBe('CommandOrControl+Alt+M')
    expect(
      hotkeyFromKeyboardEvent(
        { code: 'KeyM', key: 'm', metaKey: false, ctrlKey: true, altKey: false, shiftKey: true },
        'darwin'
      )
    ).toBe('Control+Shift+M')
    expect(
      hotkeyFromKeyboardEvent(
        { code: 'KeyM', key: 'm', metaKey: false, ctrlKey: true, altKey: true, shiftKey: false },
        'win32'
      )
    ).toBe('CommandOrControl+Alt+M')

    // Modifier-only presses, Escape, and bare letters return null.
    expect(
      hotkeyFromKeyboardEvent(
        { code: 'AltLeft', key: 'Alt', metaKey: false, ctrlKey: false, altKey: true, shiftKey: false },
        'darwin'
      )
    ).toBeNull()
    expect(
      hotkeyFromKeyboardEvent(
        { code: 'Escape', key: 'Escape', metaKey: true, ctrlKey: false, altKey: false, shiftKey: true },
        'darwin'
      )
    ).toBeNull()
    expect(
      hotkeyFromKeyboardEvent(
        { code: 'KeyA', key: 'A', metaKey: false, ctrlKey: false, altKey: false, shiftKey: true },
        'darwin'
      )
    ).toBeNull()
  })

  test('formats accelerators idiomatically per platform', () => {
    expect(formatHotkey('Alt+Shift+Space', 'darwin')).toBe('⌥⇧Space')
    expect(formatHotkey('Alt+Shift+Space', 'win32')).toBe('Alt+Shift+Space')
    expect(formatHotkey('CommandOrControl+Shift+Escape', 'darwin')).toBe('⌘⇧Esc')
    expect(formatHotkey('CommandOrControl+Shift+Escape', 'linux')).toBe('Ctrl+Shift+Esc')
    expect(formatHotkey('Control+Alt+V', 'darwin')).toBe('⌃⌥V')
  })
})

describe('Computer Use YAML config helpers', () => {
  test('reads and patches computer_use.enabled while preserving comments and other sections', () => {
    const original = [
      '# Top comment',
      'addr: 127.0.0.1:8042',
      'model:',
      '  active: deepseek-flash',
      '  providers: []',
      ''
    ].join('\n')

    expect(readComputerUseEnabled(original)).toBe(false)

    const enabledYaml = setComputerUseEnabled(original, true)
    expect(readComputerUseEnabled(enabledYaml)).toBe(true)
    expect(enabledYaml).toContain('# Top comment')
    expect(enabledYaml).toContain('active: deepseek-flash')
    expect(enabledYaml).toContain('computer_use:')
    expect(enabledYaml).toContain('enabled: true')

    const disabledYaml = setComputerUseEnabled(enabledYaml, false)
    expect(readComputerUseEnabled(disabledYaml)).toBe(false)
    expect(disabledYaml).toContain('enabled: false')
  })

  test('updates existing computer_use block without dropping sibling keys', () => {
    const existing = [
      'addr: 127.0.0.1:8042',
      'computer_use:',
      '  enabled: false',
      '  default_target: host_window',
      ''
    ].join('\n')

    const updated = setComputerUseEnabled(existing, true)
    expect(readComputerUseEnabled(updated)).toBe(true)
    expect(updated).toContain('default_target: host_window')
  })

  test('rejects invalid YAML on write and returns false on read', () => {
    expect(readComputerUseEnabled(':\n  - [unclosed')).toBe(false)
    expect(() => setComputerUseEnabled(':\n  - [unclosed', true)).toThrow()
  })
})
