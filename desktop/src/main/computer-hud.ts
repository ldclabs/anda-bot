/**
 * Non-focusing, click-through transparent HUD overlay rendered around the
 * leased target window so the user always sees which window Anda is operating
 * without stealing keyboard focus or obstructing clicks.
 */

import { BrowserWindow } from 'electron'

export interface HudBounds {
  x: number
  y: number
  width: number
  height: number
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

  show(bounds: HudBounds, appName: string, stepLabel: string, hotkey: string): void {
    const x = Math.round(bounds.x) - 4
    const y = Math.round(bounds.y) - 34
    const width = Math.max(240, Math.round(bounds.width) + 8)
    const height = Math.max(120, Math.round(bounds.height) + 38)

    if (!this.overlay || this.overlay.isDestroyed()) {
      this.overlay = new BrowserWindow({
        x,
        y,
        width,
        height,
        frame: false,
        transparent: true,
        resizable: false,
        movable: false,
        minimizable: false,
        maximizable: false,
        closable: false,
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
      this.overlay.setIgnoreMouseEvents(true, { forward: true })
      this.overlay.setAlwaysOnTop(true, 'floating')
    } else {
      this.overlay.setBounds({ x, y, width, height })
    }

    const html = `<!doctype html><html><body style="margin:0;overflow:hidden;background:transparent;font-family:-apple-system,BlinkMacSystemFont,sans-serif;">
      <div style="display:flex;align-items:center;gap:8px;height:28px;padding:0 12px;margin-bottom:4px;width:fit-content;border-radius:999px;background:rgba(15,23,42,0.92);color:#f8fafc;font-size:12px;border:1px solid rgba(56,189,248,0.75);box-shadow:0 4px 14px rgba(0,0,0,0.28);">
        <span style="width:8px;height:8px;border-radius:50%;background:#38bdf8;display:inline-block;"></span>
        <strong>Anda</strong>
        <span>${escapeHtml(appName)}</span>
        <span style="opacity:0.75;">· ${escapeHtml(stepLabel.slice(0, 64))}</span>
        <span style="opacity:0.6;font-size:11px;margin-left:6px;">${escapeHtml(hotkey)} Stop</span>
      </div>
      <div style="position:fixed;left:2px;right:2px;top:32px;bottom:2px;border:2px solid rgba(56,189,248,0.85);border-radius:10px;box-sizing:border-box;pointer-events:none;"></div>
    </body></html>`

    void this.overlay.loadURL(`data:text/html;charset=utf-8,${encodeURIComponent(html)}`)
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
  }
}
