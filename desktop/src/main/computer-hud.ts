/**
 * Non-focusing, click-through transparent target highlight ring rendered around
 * the leased application window so the user always sees which window Anda is
 * operating without stealing keyboard focus or obstructing clicks.
 *
 * When the Dynamic Pill bar (`ComputerPillController`) is active, this overlay
 * renders only a crisp 2px border ring plus an optional pointer action pulse
 * ripple; when the pill is disabled, it retains a compact passive top badge.
 */

import { BrowserWindow } from 'electron'

export interface HudBounds {
  x: number
  y: number
  width: number
  height: number
}

export interface HudShowOptions {
  /** Omit the passive top text badge because the interactive Dynamic Pill shows status. */
  minimal?: boolean
  /** Optional normalized `[0..1000]` pointer pulse marker for foreground mouse steps. */
  pulse?: { xNorm: number; yNorm: number }
}

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
}

export class ComputerHud {
  private overlay: BrowserWindow | null = null
  private lastBounds?: HudBounds
  private lastHtml?: string

  show(
    bounds: HudBounds,
    appName: string,
    stepLabel: string,
    hotkey: string,
    options?: HudShowOptions
  ): void {
    const minimal = options?.minimal === true
    const topPad = minimal ? 4 : 34
    const x = Math.round(bounds.x) - 4
    const y = Math.round(bounds.y) - topPad
    const width = Math.max(minimal ? 80 : 240, Math.round(bounds.width) + 8)
    const height = Math.max(minimal ? 60 : 120, Math.round(bounds.height) + topPad + 4)

    if (!this.overlay || this.overlay.isDestroyed()) {
      // Keep the overlay closable so `quitAndInstall` never hangs waiting for it during a task.
      this.overlay = new BrowserWindow({
        x,
        y,
        width,
        height,
        frame: false,
        transparent: true,
        backgroundColor: '#00000000',
        ...(process.platform === 'darwin' ? { type: 'panel' as const } : {}),
        resizable: false,
        movable: false,
        minimizable: false,
        maximizable: false,
        fullscreenable: false,
        focusable: false,
        skipTaskbar: true,
        hasShadow: false,
        alwaysOnTop: true,
        show: false,
        webPreferences: {
          sandbox: true,
          contextIsolation: true,
          nodeIntegration: false
        }
      })
      this.lastHtml = undefined
      this.overlay.setIgnoreMouseEvents(true)
      this.overlay.setAlwaysOnTop(true, 'floating')
    } else if (
      this.lastBounds?.x !== x ||
      this.lastBounds.y !== y ||
      this.lastBounds.width !== width ||
      this.lastBounds.height !== height
    ) {
      this.overlay.setBounds({ x, y, width, height })
    }
    this.lastBounds = { x, y, width, height }

    const badgeHtml = minimal
      ? ''
      : `<div style="display:flex;align-items:center;gap:8px;height:28px;padding:0 12px;margin-bottom:4px;width:fit-content;border-radius:999px;background:rgba(15,23,42,0.92);color:#f8fafc;font-size:12px;border:1px solid rgba(56,189,248,0.75);box-shadow:0 4px 14px rgba(0,0,0,0.28);">
          <span style="width:8px;height:8px;border-radius:50%;background:#38bdf8;display:inline-block;"></span>
          <strong>Anda</strong>
          <span>${escapeHtml(appName)}</span>
          <span style="opacity:0.75;">· ${escapeHtml(stepLabel.slice(0, 64))}</span>
          <span style="opacity:0.6;font-size:11px;margin-left:6px;">${escapeHtml(hotkey)} Stop</span>
        </div>`

    const pulseHtml = options?.pulse
      ? (() => {
          const px = Math.round(
            4 +
              (Math.max(0, Math.min(1000, options.pulse.xNorm)) / 1000) * Math.max(1, bounds.width)
          )
          const py = Math.round(
            topPad +
              (Math.max(0, Math.min(1000, options.pulse.yNorm)) / 1000) * Math.max(1, bounds.height)
          )
          return `<div style="position:fixed;left:${px - 14}px;top:${py - 14}px;width:28px;height:28px;border-radius:9999px;border:2px solid rgba(99,102,241,0.92);background:rgba(56,189,248,0.22);box-shadow:0 0 12px rgba(99,102,241,0.45);pointer-events:none;"></div>`
        })()
      : ''

    const html = `<!doctype html><html><body style="margin:0;overflow:hidden;background:transparent;font-family:-apple-system,BlinkMacSystemFont,sans-serif;">
      ${badgeHtml}
      <div style="position:fixed;left:2px;right:2px;top:${topPad - 2}px;bottom:2px;border:2px solid rgba(56,189,248,0.82);border-radius:10px;box-sizing:border-box;pointer-events:none;box-shadow:inset 0 0 0 1px rgba(99,102,241,0.28);"></div>
      ${pulseHtml}
    </body></html>`

    // A sequence of AX actions keeps the same ring. Navigating on every observation
    // flashes the overlay and can abort the previous pending load.
    if (this.lastHtml !== html) {
      this.lastHtml = html
      const overlay = this.overlay
      void overlay.loadURL(`data:text/html;charset=utf-8,${encodeURIComponent(html)}`).catch(() => {
        if (this.overlay === overlay && this.lastHtml === html) this.lastHtml = undefined
      })
    }
    if (!this.overlay.isVisible()) {
      this.overlay.showInactive()
    }
  }

  windowId(): string | undefined {
    return this.overlay?.getMediaSourceId().split(':')[1]
  }

  hide(): void {
    if (this.overlay && !this.overlay.isDestroyed()) {
      this.overlay.hide()
      this.overlay.destroy()
    }
    this.overlay = null
    this.lastHtml = undefined
    this.lastBounds = undefined
  }
}
