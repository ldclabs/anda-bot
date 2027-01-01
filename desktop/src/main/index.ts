import {
  app,
  autoUpdater,
  BrowserWindow,
  Menu,
  Tray,
  nativeImage,
  ipcMain,
  dialog,
  globalShortcut,
  Notification,
  shell,
  nativeTheme,
  powerMonitor,
  systemPreferences,
  screen,
  protocol,
  net,
  clipboard
} from 'electron'
import { join, resolve } from 'node:path'
import { homedir } from 'node:os'
import { pathToFileURL } from 'node:url'
import { createHash } from 'node:crypto'
import { mkdir, readFile, realpath, writeFile } from 'node:fs/promises'
import { GitService } from './git'
import {
  listWorkspaceDirectory,
  listWorkspaceFiles,
  readWorkspaceFile,
  resolveWorkspacePath
} from './workspace-file'
import { accelerator, type MenuAction } from '../shared/shortcuts'
import type { WorkspaceFileRequest } from '../shared/workbench'
import { TerminalService } from './terminal'
import { BrowserService } from './browser'
import { ComputerService } from './computer'
import type {
  IslandSessionItem,
  IslandSessionPhase,
  IslandVoiceState
} from '../shared/computer'
import { computerPillCopy } from '../shared/computer-pill-i18n'
import {
  DEFAULT_ISLAND_VOICE_HOTKEY,
  formatHotkey,
  isValidGlobalHotkey,
  normalizeGlobalHotkey
} from '../shared/hotkey'
import { DesktopUpdater } from './updater'
import type { Bootstrap, DaemonView, NativeEvent, Preferences } from '../shared/contract'
import {
  isPanelEdge,
  isPanelTab,
  validDetached,
  validWorkbench,
  type PanelRequest,
  type PanelTab,
  type PanelWindowState
} from '../shared/panels'
import { DesktopStore, type Bounds } from './store'
import { PanelWindows } from './panel-windows'
import { DaemonClient, type InstallReport } from './daemon-client'
import { isOlderRelease } from './update-machine'
import {
  appPermissionAllowed,
  authorizeFileRoot,
  authorizeWorkspace,
  externalUrl,
  mcpInstallLink,
  navigationSource,
  rendererAssetPath,
  type McpInstallLink
} from './policy'
import { label, type Label } from '../renderer/labels'

protocol.registerSchemesAsPrivileged([
  {
    scheme: 'anda-app',
    privileges: {
      standard: true,
      secure: true,
      supportFetchAPI: true,
      corsEnabled: true,
      stream: true
    }
  }
])
app.setName('Anda')
const homeArg = process.argv.find((arg) => arg.startsWith('--anda-home='))?.slice(12)
const profileArg = process.argv.find((arg) => arg.startsWith('--anda-profile='))?.slice(15)
const testMode = !app.isPackaged && process.env.ANDA_DESKTOP_TEST === '1'
if (testMode) {
  app.commandLine.appendSwitch('use-fake-device-for-media-stream')
  app.commandLine.appendSwitch('use-fake-ui-for-media-stream')
}
if (process.platform === 'win32') app.setAppUserModelId('org.ldclabs.anda.desktop')
if (testMode && !process.env.ANDA_DESKTOP_USER_DATA)
  throw new Error('Desktop tests require an isolated profile')
const home = resolve(
  testMode
    ? join(process.env.ANDA_DESKTOP_USER_DATA!, 'anda-home')
    : homeArg || process.env.ANDA_HOME || join(homedir(), '.anda')
)
if (testMode && process.env.ANDA_DESKTOP_USER_DATA)
  app.setPath('userData', process.env.ANDA_DESKTOP_USER_DATA)
else if (profileArg) app.setPath('userData', resolve(profileArg))
else if (homeArg || process.env.ANDA_HOME)
  app.setPath(
    'userData',
    `${app.getPath('userData')}-${createHash('sha256').update(home).digest('hex').slice(0, 12)}`
  )
const hasLock = app.requestSingleInstanceLock()
if (!hasLock) app.quit()

let window: BrowserWindow | null = null
let hideAfterFullScreen = false
let tray: Tray | null = null
let quitting = false
let stateLoaded = false
let store: DesktopStore
let daemon: DaemonClient
let git: GitService
let terminals: TerminalService
let browser: BrowserService
let computer: ComputerService
let updater: DesktopUpdater
let panels: PanelWindows | undefined
let quitPrompt = false
let upgradeNoticeShown = false
let pendingNavigation: string | null = null
let pendingInstall: McpInstallLink | null = null
let rendererReady = false
let pendingMenuAction: MenuAction | null = null
let pendingVoiceCommand: 'toggle' | 'continuous' | 'cancel' | null = null
let pendingVoiceConfig = false
let registeredVoiceHotkey: string | null = null
let voiceShortcutPaused = false
let voiceActive = false
let reconnectTimer: NodeJS.Timeout | undefined
let liveSessionsDebounce: NodeJS.Timeout | undefined
let liveSessionsPoll: NodeJS.Timeout | undefined
let liveSessionsInFlight = false
const firstReconnectDelay = 10_000
let reconnectDelay = firstReconnectDelay
const notificationTimes = new Map<string, number>()
const applicationUrl = 'anda-app://app/index.html'
const rendererUrl = process.env.ELECTRON_RENDERER_URL

function emit(event: NativeEvent): void {
  window?.webContents.send('anda:event', event)
}
/** Every app window: the main one and the panels in their own windows. */
function broadcast(event: NativeEvent, except?: BrowserWindow): void {
  if (window !== except) emit(event)
  for (const panel of panels?.all ?? [])
    if (panel !== except) panel.webContents.send('anda:event', event)
}
function t(key: Label): string {
  return label(store.state.preferences.language, key)
}
/** Explicit reconnects start the service; retries after a backoff only reconnect. */
function connectNow(start = true): Promise<DaemonView> {
  reconnectDelay = firstReconnectDelay
  return daemon.connect(start)
}
/** Shows `body` in the window when it is open, else as a system notification. */
function inform(body: string): void {
  if (window?.isVisible()) emit({ type: 'update', value: body })
  else if (Notification.isSupported()) new Notification({ title: 'Anda', body }).show()
}
async function setLaunchAtLogin(enabled: boolean): Promise<void> {
  store.state.preferences.launchAtLogin = enabled
  if (app.isPackaged) app.setLoginItemSettings({ openAtLogin: enabled, args: ['--hidden'] })
  await store.save()
  broadcast({ type: 'preferences', value: store.state.preferences })
}
/**
 * Mirrors the UI language to `launcher/ui.json` in the Anda home: the daemon
 * localizes approval cards from it and the Chrome extension follows it. The
 * path is the one the retired tray launcher wrote.
 */
async function persistUiLanguage(language: string): Promise<void> {
  const tag = language.toLowerCase().startsWith('zh') ? 'zh-Hans' : language.split(/[-_]/)[0]
  const content = JSON.stringify({
    language: ['en', 'zh-Hans', 'fr', 'es', 'ru', 'ar'].includes(tag!) ? tag : 'en'
  })
  const path = join(home, 'launcher', 'ui.json')
  if ((await readFile(path, 'utf8').catch(() => '')) === content) return
  await mkdir(join(home, 'launcher'), { recursive: true })
  await writeFile(path, content)
}
/** Follows up on the bundled runtime's `anda install` report. */
async function onInstalled(report: InstallReport): Promise<void> {
  if (report.launcher_started_at_login && !store.state.preferences.launchAtLogin)
    // The retired launcher kept a tray at login; this app's tray takes over.
    await setLaunchAtLogin(true)
  // First-use model setup (including the login-start preference) lives in the
  // renderer, after we know whether the shared daemon actually needs a model.
  if (report.launcher_retired) inform(t('launcherRetired'))
  const bundled = await daemon.bundledRelease()
  if (report.action === 'homebrew' && report.version && bundled)
    if (isOlderRelease(report.version, bundled)) inform(t('brewOutdated'))
}
async function controlDaemon(action: 'stop' | 'restart'): Promise<DaemonView> {
  const options: Electron.MessageBoxOptions = {
    type: 'warning',
    message: action === 'stop' ? 'Stop the Anda daemon?' : 'Restart the Anda daemon?',
    detail:
      'Running agent tasks, IM channels, and scheduled jobs will be interrupted. Closing the desktop window alone keeps them running.',
    buttons: ['Cancel', action === 'stop' ? 'Stop daemon' : 'Restart daemon'],
    defaultId: 0,
    cancelId: 0
  }
  const result = await (window
    ? dialog.showMessageBox(window, options)
    : dialog.showMessageBox(options))
  if (result.response !== 1) return daemon.view
  clearTimeout(reconnectTimer)
  return daemon.control(action)
}
async function copyExtensionToken(): Promise<void> {
  await clipboard.writeText(await daemon.extensionToken())
  inform(t('tokenCopied'))
}
function toSessionPhase(raw: string): IslandSessionPhase {
  if (raw === 'thinking' || raw === 'waiting_approval' || raw === 'computer_use') return raw
  return 'working'
}
async function refreshLiveSessions(): Promise<void> {
  if (
    quitting ||
    liveSessionsInFlight ||
    !computer ||
    !daemon?.view.connected ||
    !daemon.view.liveEvents
  ) {
    return
  }
  if (!store.state.preferences.islandLiveSessions) {
    clearInterval(liveSessionsPoll)
    liveSessionsPoll = undefined
    computer.updateLiveSessions([])
    return
  }
  liveSessionsInFlight = true
  try {
    const raw = await daemon.listLiveSessions()
    // The bar is gone by now, and opening it again would keep an update waiting.
    if (quitting) return
    const chatTitles = new Map(
      store.state.preferences.chats
        .filter((chat) => chat.title.trim())
        .map((chat) => [chat.source, chat.title.trim()])
    )
    const items: IslandSessionItem[] = raw.map((s) => ({
      ...s,
      title: chatTitles.get(s.source) || s.title || s.source,
      phase: toSessionPhase(s.phase)
    }))
    computer.updateLiveSessions(items)
    // Poll gently only while sessions are actively running; zero polling when idle.
    if (items.length > 0 && !liveSessionsPoll) {
      liveSessionsPoll = setInterval(() => void refreshLiveSessions(), 2_500)
      liveSessionsPoll.unref?.()
    } else if (items.length === 0 && liveSessionsPoll) {
      clearInterval(liveSessionsPoll)
      liveSessionsPoll = undefined
    }
  } finally {
    liveSessionsInFlight = false
  }
}
function scheduleLiveSessionsRefresh(delayMs: number): void {
  clearTimeout(liveSessionsDebounce)
  liveSessionsDebounce = setTimeout(() => void refreshLiveSessions(), delayMs)
  liveSessionsDebounce.unref?.()
}
function refreshTray(): void {
  if (!tray) return
  const view = daemon.view
  const release = updater?.runtimeRelease
  tray.setContextMenu(
    Menu.buildFromTemplate([
      { label: t('openAnda'), click: show },
      { label: t('newChat'), click: () => menuAction('new-chat') },
      { type: 'separator' },
      {
        label: t('trayIslandVisible'),
        type: 'checkbox',
        checked: Boolean(
          store.state.preferences.islandLiveSessions && store.state.preferences.islandAlwaysVisible
        ),
        click: () => {
          const showing = Boolean(
            store.state.preferences.islandLiveSessions &&
              store.state.preferences.islandAlwaysVisible
          )
          const patch: Partial<Preferences> = showing
            ? { islandAlwaysVisible: false }
            : { islandLiveSessions: true, islandAlwaysVisible: true }
          store.state.preferences = { ...store.state.preferences, ...patch }
          void store.save().catch(() => {})
          broadcast({ type: 'preferences', value: patch })
          computer?.syncIslandVisibility()
          // Sessions are not listed while the island is off.
          scheduleLiveSessionsRefresh(0)
          if (!showing && process.platform === 'darwin') void computer?.doctor().catch(() => {})
          refreshTray()
        }
      },
      ...(store.state.preferences.islandLiveSessions
        ? [
            {
              label:
                store.state.preferences.islandMode === 'notch'
                  ? t('trayDetachToPill')
                  : t('trayDockToIsland'),
              click: () => {
                const islandMode =
                  store.state.preferences.islandMode === 'notch' ? 'floating' : 'notch'
                store.state.preferences = { ...store.state.preferences, islandMode }
                void store.save().catch(() => {})
                broadcast({ type: 'preferences', value: { islandMode } })
                computer?.setIslandMode(islandMode)
                refreshTray()
              }
            }
          ]
        : []),
      { type: 'separator' },
      {
        label: view.connected
          ? `${t('serviceRunning')}${view.version ? ` · v${view.version}` : ''}`
          : t('serviceStopped'),
        enabled: false
      },
      { label: t('restartDaemon'), click: () => void controlDaemon('restart').catch(() => {}) },
      { label: t('update'), click: () => runUpdate(() => updater.check()) },
      ...(release
        ? [
            {
              label: `${t('installUpdate')} (anda ${release})`,
              click: () => runUpdate(() => updater.installRuntime())
            }
          ]
        : []),
      ...(updater?.desktopRelease
        ? [
            {
              label: t('desktopUpdateAvailable').replace('{version}', updater.desktopRelease),
              click: () => runUpdate(() => updater.checkDesktop())
            }
          ]
        : []),
      {
        label: t('extensionToken'),
        click: () =>
          void copyExtensionToken().catch((error) =>
            inform(error instanceof Error ? error.message : String(error))
          )
      },
      { label: t('logs'), click: () => void showLogs() },
      { type: 'separator' },
      { label: t('quitDesktop'), click: () => app.quit() }
    ])
  )
}
/** The tray and the status bar follow the releases the updater knows about. */
function updatesChanged(): void {
  refreshTray()
  emit({ type: 'update-offer', value: updater?.offer ?? null })
}
function openExternal(url: unknown): void {
  try {
    void shell.openExternal(externalUrl(url)).catch(() => {})
  } catch {
    /* Non-web schemes never launch. */
  }
}
function runUpdate(action: () => Promise<string>): Promise<string> {
  menuAction('updates')
  // The updater publishes progress and retains the result for a loading renderer.
  return action().catch((error) => (error instanceof Error ? error.message : String(error)))
}
function menuAction(value: MenuAction, focused?: Electron.BaseWindow): void {
  // A panel in its own window finds in itself; everything else is the main window's.
  const panel = value === 'find' ? panels?.all.find((target) => target === focused) : undefined
  if (panel) {
    panel.webContents.send('anda:event', { type: 'menu', value })
    return
  }
  show()
  if (rendererReady) emit({ type: 'menu', value })
  else pendingMenuAction = value
}
function showLogs(): Promise<string> {
  return shell.openPath(join(home, 'logs'))
}
function titleBarOverlay(): Electron.TitleBarOverlayOptions {
  return nativeTheme.shouldUseDarkColors
    ? { color: '#1b1b1a', symbolColor: '#e8e8e2', height: 42 }
    : { color: '#f4f4f3', symbolColor: '#252525', height: 42 }
}
function show(): void {
  if (!stateLoaded) return
  hideAfterFullScreen = false
  if (!window) createWindow()
  if (window?.isMinimized()) window.restore()
  // A hidden window loses its page as first responder, and macOS hands it back
  // on show as if Tab were pressed: the page's first control (the sidebar
  // toggle) took keyboard focus, ring and tooltip. Focusing the page first
  // keeps whatever it had focused.
  window?.webContents.focus()
  window?.show()
  window?.focus()
  computer?.onMainWindowRevealed()
}
function navigate(raw: string): void {
  const install = mcpInstallLink(raw)
  if (install) {
    // The MCP page opens it in its add dialog once the renderer listens.
    if (app.isReady()) show()
    if (app.isReady() && rendererReady) emit({ type: 'mcp-install', value: install })
    else pendingInstall = install
    return
  }
  const source = navigationSource(raw)
  if (!source) return
  pendingNavigation = source
  if (app.isReady()) {
    show()
    emit({ type: 'navigate', value: source })
  }
}
app.on('second-instance', (_event, argv) => {
  if (!app.isReady()) return
  show()
  for (const arg of argv) if (arg.startsWith('anda:')) navigate(arg)
})
app.on('open-url', (event, url) => {
  event.preventDefault()
  navigate(url)
})
app.on('activate', () => {
  if (app.isReady()) show()
})
app.on('before-quit', (event) => {
  if (quitting) return
  if (terminals?.running) {
    event.preventDefault()
    if (quitPrompt) return
    quitPrompt = true
    void dialog
      .showMessageBox({
        type: 'warning',
        message: `Close ${terminals.running} running terminal(s) and quit?`,
        detail: 'Commands in these terminals will stop. Agent tasks in the daemon continue.',
        buttons: ['Cancel', 'Close terminals and quit'],
        cancelId: 0,
        defaultId: 0
      })
      .then(async ({ response }) => {
        quitPrompt = false
        if (response === 1) {
          await terminals.closeAll()
          app.quit()
        }
      })
    return
  }
  quitting = true
  unregisterVoiceShortcut()
  updater?.stop()
  computer?.dispose()
  browser?.destroy()
  clearTimeout(reconnectTimer)
  clearTimeout(liveSessionsDebounce)
  clearInterval(liveSessionsPoll)
  liveSessionsPoll = undefined
  daemon?.disconnect()
  if (stateLoaded) {
    event.preventDefault()
    if (window && !window.isDestroyed()) store.state.windowBounds = window.getNormalBounds()
    void store
      .save()
      .catch(() => {})
      .finally(() => app.quit())
  }
})
app.on('window-all-closed', () => {
  /* Tray owns the UI lifetime until explicit Quit. */
})
// quitAndInstall closes every window before `before-quit`; a hidden or overlay
// window (or running computer helper) would keep the update waiting.
autoUpdater.on('before-quit-for-update', () => {
  quitting = true
  unregisterVoiceShortcut()
  clearTimeout(liveSessionsDebounce)
  clearInterval(liveSessionsPoll)
  liveSessionsPoll = undefined
  updater?.stop()
  computer?.dispose()
})

/**
 * A window's saved size, and its place when that is still on a screen; none
 * when the saved one is unreadable or below the window's minimum.
 */
function restoredBounds(
  saved: Bounds | undefined,
  minWidth: number,
  minHeight: number
): Partial<Bounds> | undefined {
  if (
    !saved ||
    !Object.values(saved).every(Number.isFinite) ||
    saved.width < minWidth ||
    saved.height < minHeight
  )
    return undefined
  const visible = screen
    .getAllDisplays()
    .some(
      ({ workArea: area }) =>
        saved.x < area.x + area.width - 80 &&
        saved.x + saved.width > area.x + 80 &&
        saved.y < area.y + area.height - 80 &&
        saved.y + saved.height > area.y + 80
    )
  return visible ? saved : { width: saved.width, height: saved.height }
}
/** The frame every app window shares: its own title bar, and the sandboxed renderer. */
function appWindowOptions(): Electron.BrowserWindowConstructorOptions {
  return {
    show: false,
    title: 'Anda',
    backgroundColor: nativeTheme.shouldUseDarkColors ? '#191919' : '#fcfcfb',
    titleBarStyle: 'hidden',
    ...(process.platform === 'darwin'
      ? { trafficLightPosition: { x: 18, y: 20 } }
      : { titleBarOverlay: titleBarOverlay() }),
    webPreferences: {
      preload: join(__dirname, '../preload/index.js'),
      contextIsolation: true,
      sandbox: true,
      nodeIntegration: false,
      webSecurity: true
    }
  }
}
/** Saves a window's bounds a moment after it stops moving. */
function trackBounds(target: BrowserWindow, save: (bounds: Bounds) => void): void {
  let timer: NodeJS.Timeout | undefined
  const remember = () => {
    clearTimeout(timer)
    timer = setTimeout(() => {
      if (target.isDestroyed()) return
      save(target.getNormalBounds())
      void store.save().catch(() => {})
    }, 400)
  }
  target.on('resize', remember)
  target.on('move', remember)
  target.on('closed', () => clearTimeout(timer))
}
/** Links open in the system browser; the app's own page never navigates away. */
function guardContents(contents: Electron.WebContents): void {
  contents.setWindowOpenHandler(({ url }) => {
    openExternal(url)
    return { action: 'deny' }
  })
  contents.on('will-navigate', (event, url) => {
    if (url === contents.getURL()) return
    // Local/arbitrary navigation is blocked; only web links leave the app.
    event.preventDefault()
    openExternal(url)
  })
}
function rendererPage(panel?: PanelTab): string {
  const base = rendererUrl && !app.isPackaged ? rendererUrl : applicationUrl
  return panel ? `${base}?panel=${panel}` : base
}
function computerPillPage(): string {
  if (rendererUrl && !app.isPackaged) {
    return `${rendererUrl.replace(/\/$/, '')}/computer-pill.html`
  }
  return 'anda-app://app/computer-pill.html'
}
/**
 * A panel's own window, at the place it had last time; one torn off the main
 * window opens where it was dropped, with its title bar under the pointer.
 */
function createPanelWindow(tab: PanelTab, at?: { x: number; y: number }): BrowserWindow {
  const saved = restoredBounds(store.state.panelBounds?.[tab], 360, 300)
  const width = saved?.width ?? 760
  const place = at
    ? { x: Math.round(at.x - Math.min(160, width / 2)), y: Math.round(at.y - 26) }
    : saved?.x !== undefined
      ? { x: saved.x, y: saved.y! }
      : {}
  const panelWindow = new BrowserWindow({
    width,
    height: saved?.height ?? 640,
    ...place,
    minWidth: 360,
    minHeight: 300,
    ...appWindowOptions()
  })
  trackBounds(panelWindow, (bounds) => {
    store.state.panelBounds = { ...store.state.panelBounds, [tab]: bounds }
  })
  const contents = panelWindow.webContents
  guardContents(contents)
  const fullScreen = (value: boolean) => () =>
    contents.send('anda:event', { type: 'fullscreen', value })
  panelWindow.on('enter-full-screen', fullScreen(true))
  panelWindow.on('leave-full-screen', fullScreen(false))
  void panelWindow.loadURL(rendererPage(tab))
  return panelWindow
}
function createWindow(): void {
  rendererReady = false
  const saved = restoredBounds(store?.state.windowBounds, 760, 560)
  window = new BrowserWindow({
    width: saved?.width ?? 1280,
    height: saved?.height ?? 860,
    ...(saved?.x !== undefined ? { x: saved.x, y: saved.y } : {}),
    minWidth: 760,
    minHeight: 560,
    ...appWindowOptions()
  })
  trackBounds(window, (bounds) => (store.state.windowBounds = bounds))
  const contents = window.webContents
  guardContents(contents)
  contents.session.setPermissionRequestHandler((webContents, permission, callback, details) => {
    if (!appPermissionAllowed(contents.id, webContents.id, permission, details))
      return callback(false)
    if (permission === 'media' && !testMode && process.platform === 'darwin')
      void systemPreferences
        .askForMediaAccess('microphone')
        .then(callback)
        .catch(() => callback(false))
    else callback(true)
  })
  contents.session.setPermissionCheckHandler((webContents, permission, _origin, details) =>
    appPermissionAllowed(contents.id, webContents?.id, permission, details)
  )
  contents.session.on('will-download', (_event, item) => {
    if (!/^blob:|^data:/.test(item.getURL())) item.cancel()
  })
  const mainWindow = window
  let leavingFullScreenForClose = false
  // Full screen hides the window buttons, so the renderer gives back their room.
  mainWindow.on('enter-full-screen', () => emit({ type: 'fullscreen', value: true }))
  mainWindow.on('leave-full-screen', () => {
    emit({ type: 'fullscreen', value: false })
    leavingFullScreenForClose = false
    if (!hideAfterFullScreen) return
    hideAfterFullScreen = false
    if (!quitting && !mainWindow.isDestroyed()) mainWindow.hide()
  })
  mainWindow.on('close', (event) => {
    if (quitting) return
    event.preventDefault()
    if (leavingFullScreenForClose) {
      hideAfterFullScreen = true
      return
    }
    if (process.platform === 'darwin' && mainWindow.isFullScreen()) {
      // Hiding a native fullscreen window leaves an empty macOS Space behind.
      // Wait for the asynchronous exit before hiding; show() cancels the hide.
      hideAfterFullScreen = true
      leavingFullScreenForClose = true
      mainWindow.setFullScreen(false)
    } else mainWindow.hide()
  })
  window.on('closed', () => {
    window = null
    hideAfterFullScreen = false
    rendererReady = false
  })
  window.once('ready-to-show', () => {
    if (!process.argv.includes('--hidden')) window?.show()
  })
  contents.on('did-finish-load', () => {
    if (pendingNavigation) {
      emit({ type: 'navigate', value: pendingNavigation })
      pendingNavigation = null
    }
  })
  contents.on('did-start-loading', () => {
    rendererReady = false
    if (voiceShortcutPaused) {
      voiceShortcutPaused = false
      syncVoiceShortcut()
    }
  })
  contents.on('render-process-gone', () => {
    rendererReady = false
    if (voiceShortcutPaused) {
      voiceShortcutPaused = false
      syncVoiceShortcut()
    }
    resetIslandVoice()
    void dialog
      .showMessageBox({
        type: 'error',
        message: 'Anda’s window needs to reload',
        detail: 'Your background tasks continue in the daemon.',
        buttons: ['Reload', 'Close']
      })
      .then(({ response }) => {
        if (response === 0) contents.reload()
      })
  })
  void window.loadURL(rendererPage())
}

/** The app window an IPC call came from: the main window, or a panel's own window. */
interface Sender {
  window: BrowserWindow
  panel?: PanelTab
}
function checkSender(event: Electron.IpcMainInvokeEvent): Sender {
  const panel = panels?.tabOf(event.sender)
  const owner = panel ? BrowserWindow.fromWebContents(event.sender) : window
  if (
    !owner ||
    (!panel && event.sender.id !== owner.webContents.id) ||
    event.senderFrame !== event.sender.mainFrame
  )
    throw new Error('Untrusted IPC sender')
  const current = new URL(event.senderFrame.url)
  const expected = new URL(rendererPage())
  if (
    current.protocol !== expected.protocol ||
    (current.protocol === 'file:'
      ? current.pathname !== expected.pathname
      : current.origin !== expected.origin)
  )
    throw new Error('Untrusted application origin')
  return { window: owner, panel }
}
/**
 * What a panel's own window may call: its panel's workbench (terminal, Git,
 * browser, files), the daemon calls the panels make, preferences, and its
 * place among the panel windows.
 */
const panelChannels = new Set([
  'anda:terminal',
  'anda:git',
  'anda:browser',
  'anda:workspace-file',
  'anda:rpc',
  'anda:preferences',
  'anda:panel'
])
function handle(channel: string, fn: (...args: any[]) => unknown): void {
  handleFrom(channel, (_sender, ...args) => fn(...args))
}
/** Like `handle`, for handlers that answer the asking window itself. */
function handleFrom(channel: string, fn: (sender: Sender, ...args: any[]) => unknown): void {
  ipcMain.handle(channel, (event, ...args) => {
    const sender = checkSender(event)
    if (sender.panel && !panelChannels.has(channel)) throw new Error('Untrusted IPC sender')
    return fn(sender, ...args)
  })
}
function validatePreferences(patch: Partial<Preferences>): void {
  if (
    !patch ||
    typeof patch !== 'object' ||
    Array.isArray(patch) ||
    Buffer.byteLength(JSON.stringify(patch)) > 4 * 1024 * 1024
  )
    throw new Error('Invalid preferences')
  const allowed = new Set([
    'theme',
    'language',
    'submitKeyMode',
    'approvalMode',
    'notifications',
    'betaUpdates',
    'launchAtLogin',
    'computerCollapseToPill',
    'islandMode',
    'islandLiveSessions',
    'islandAlwaysVisible',
    'islandHoverExpand',
    'islandPinned',
    'islandVoiceShortcut',
    'islandVoiceHotkey',
    'sidebarWidth',
    'workbench',
    'detachedPanels',
    'panelsHidden',
    'sidebarGroup',
    'chats',
    'projects',
    'activeSource',
    'drafts'
  ])
  if (Object.keys(patch).some((key) => !allowed.has(key))) throw new Error('Unknown preference')
  if ('betaUpdates' in patch && typeof patch.betaUpdates !== 'boolean')
    throw new Error('Invalid beta update preference')
  if ('computerCollapseToPill' in patch && typeof patch.computerCollapseToPill !== 'boolean')
    throw new Error('Invalid computer pill preference')
  if (patch.islandMode !== undefined && !['notch', 'floating'].includes(patch.islandMode))
    throw new Error('Invalid island mode preference')
  if ('islandLiveSessions' in patch && typeof patch.islandLiveSessions !== 'boolean')
    throw new Error('Invalid live sessions island preference')
  if ('islandAlwaysVisible' in patch && typeof patch.islandAlwaysVisible !== 'boolean')
    throw new Error('Invalid island always-visible preference')
  if ('islandHoverExpand' in patch && typeof patch.islandHoverExpand !== 'boolean')
    throw new Error('Invalid island hover expand preference')
  if ('islandPinned' in patch && typeof patch.islandPinned !== 'boolean')
    throw new Error('Invalid island pinned preference')
  if ('islandVoiceShortcut' in patch && typeof patch.islandVoiceShortcut !== 'boolean')
    throw new Error('Invalid island voice shortcut preference')
  if (
    patch.islandVoiceHotkey !== undefined &&
    (typeof patch.islandVoiceHotkey !== 'string' || !isValidGlobalHotkey(patch.islandVoiceHotkey))
  )
    throw new Error('Invalid island voice hotkey preference')
  if (patch.workbench !== undefined && !validWorkbench(patch.workbench))
    throw new Error('Invalid workbench layout')
  if (patch.detachedPanels !== undefined && !validDetached(patch.detachedPanels))
    throw new Error('Invalid detached panels')
  if ('panelsHidden' in patch && typeof patch.panelsHidden !== 'boolean')
    throw new Error('Invalid side panel preference')
  if (patch.theme && !['system', 'light', 'dark'].includes(patch.theme))
    throw new Error('Invalid theme')
  if (
    patch.approvalMode &&
    !['on_risk', 'request_approval', 'full_access', 'custom'].includes(patch.approvalMode)
  )
    throw new Error('Invalid approval mode')
  if (
    patch.sidebarWidth !== undefined &&
    (typeof patch.sidebarWidth !== 'number' ||
      !(patch.sidebarWidth >= 120 && patch.sidebarWidth <= 800))
  )
    throw new Error('Invalid sidebar width')
  if (patch.sidebarGroup && !['none', 'date', 'project'].includes(patch.sidebarGroup))
    throw new Error('Invalid sidebar grouping')
  if (
    patch.chats &&
    (!Array.isArray(patch.chats) ||
      patch.chats.some((c) => typeof c.source !== 'string' || typeof c.title !== 'string'))
  )
    throw new Error('Invalid chats')
  if (
    patch.projects &&
    (!Array.isArray(patch.projects) ||
      patch.projects.some((p) => typeof p.path !== 'string' || typeof p.id !== 'string'))
  )
    throw new Error('Invalid projects')
  if (
    patch.drafts &&
    (typeof patch.drafts !== 'object' ||
      Object.values(patch.drafts).some((v) => typeof v !== 'string'))
  )
    throw new Error('Invalid drafts')
}

async function bootstrap(): Promise<Bootstrap> {
  const updateRequested = pendingMenuAction === 'updates'
  // The update dialog must not wait for a slow or unavailable daemon connection.
  // Opening the window still starts the service; connection events update the renderer.
  if (updateRequested && !daemon.manuallyStopped) void daemon.connect().catch(() => {})
  const state = updateRequested || daemon.manuallyStopped ? daemon.view : await daemon.connect()
  return {
    daemon: state,
    preferences: store.state.preferences,
    platform: process.platform,
    version: app.getVersion(),
    pending: store.state.pending,
    update: updater.status,
    updateOffer: updater.offer,
    updateRequested,
    fullScreen: window?.isFullScreen() ?? false,
    panelWindows: panels?.tabs ?? []
  }
}

function unregisterVoiceShortcut(): void {
  if (!registeredVoiceHotkey) return
  try {
    globalShortcut.unregister(registeredVoiceHotkey)
  } catch {
    // ignore
  }
  registeredVoiceHotkey = null
}

/** A hidden window is throttled, which would hold up speech input and playback. */
function setVoiceActive(active: boolean): void {
  if (active === voiceActive || !window || window.isDestroyed()) return
  voiceActive = active
  window.webContents.setBackgroundThrottling(!active)
}

/** The page that ran the voice session is gone: a stale one would stay on the bar. */
function resetIslandVoice(): void {
  setVoiceActive(false)
  if (!quitting)
    computer?.updateVoiceState({ available: false, phase: 'idle', continuous: false, level: 0 })
}

function dispatchIslandVoice(command: 'toggle' | 'continuous' | 'cancel'): void {
  if (quitting || !stateLoaded) return
  if (!window) createWindow()
  if (command !== 'cancel') setVoiceActive(true)
  if (rendererReady) {
    emit({ type: 'island-voice', value: { command } })
  } else {
    pendingVoiceCommand = command
  }
}

function configuredVoiceHotkey(): string {
  return normalizeGlobalHotkey(store.state.preferences.islandVoiceHotkey) ?? DEFAULT_ISLAND_VOICE_HOTKEY
}

function syncVoiceShortcut(): void {
  if (testMode || !stateLoaded || quitting) return
  const enabled = Boolean(store.state.preferences.islandVoiceShortcut) && !voiceShortcutPaused
  if (!enabled) {
    unregisterVoiceShortcut()
    return
  }
  const desired = configuredVoiceHotkey()
  if (registeredVoiceHotkey === desired) return
  unregisterVoiceShortcut()
  try {
    if (
      globalShortcut.register(desired, () => {
        dispatchIslandVoice('toggle')
      })
    ) {
      registeredVoiceHotkey = desired
    }
  } catch {
    registeredVoiceHotkey = null
  }
}

async function setup(): Promise<void> {
  protocol.handle('anda-app', async (request) => {
    if (!['GET', 'HEAD'].includes(request.method)) return new Response(null, { status: 405 })
    try {
      return await net.fetch(
        pathToFileURL(rendererAssetPath(resolve(__dirname, '../renderer'), request.url)).href
      )
    } catch {
      return new Response('Not found', { status: 404 })
    }
  })
  store = new DesktopStore(join(app.getPath('userData'), 'desktop.json'))
  await store.load()
  stateLoaded = true
  store.state.preferences.language ||= testMode ? 'en' : app.getLocale()
  daemon = new DaemonClient(
    home,
    app.isPackaged ? process.resourcesPath : resolve(__dirname, '../../resources'),
    store,
    testMode ? process.env.ANDA_DESKTOP_TEST_URL : undefined,
    app.isPackaged && !testMode
  )
  daemon.on('installed', (report: InstallReport) => void onInstalled(report).catch(() => {}))
  daemon.on('change', (state) => {
    emit({ type: 'connection', value: state })
    refreshTray()
    const installed = daemon.installReport
    if (
      state.connected &&
      state.version &&
      installed?.action === 'upgraded' &&
      installed.version !== `v${state.version}` &&
      !upgradeNoticeShown
    ) {
      // The shared anda was upgraded under a daemon that still runs the old one.
      upgradeNoticeShown = true
      inform(t('restartToUpgrade').replace('{version}', installed.version || ''))
    }
    if (state.connected && state.liveEvents) {
      void browser?.reconnect().catch(() => {})
      computer?.setDaemonEnabled(Boolean(state.computerUse))
      if (state.computerUse) {
        void computer
          ?.registerPayload()
          .then((payload) => (payload ? daemon.registerComputerHelper(payload) : undefined))
          .catch(() => {})
      } else if (process.platform === 'darwin' && store.state.preferences.islandLiveSessions) {
        // Read display notch geometry once even when Computer Use is disabled.
        void computer?.doctor().catch(() => {})
      }
      scheduleLiveSessionsRefresh(0)
    } else if (!state.connected) {
      clearTimeout(liveSessionsDebounce)
      clearInterval(liveSessionsPoll)
      liveSessionsPoll = undefined
      computer?.setDaemonEnabled(false)
      void computer?.onDaemonDisconnected().catch(() => {})
    }
    clearTimeout(reconnectTimer)
    if (state.connected) reconnectDelay = firstReconnectDelay
    else if (!quitting && !daemon.manuallyStopped) {
      // Retries only reconnect: a daemon stopped from the CLI stays stopped
      // until the user asks for it again. Back off up to 5 minutes.
      reconnectTimer = setTimeout(() => void daemon.connect(false), reconnectDelay)
      reconnectDelay = Math.min(reconnectDelay * 2, 5 * 60_000)
    }
  })
  void persistUiLanguage(store.state.preferences.language).catch(() => {})
  nativeTheme.themeSource = store.state.preferences.theme
  daemon.on('state', (value) => {
    emit({ type: 'state', value })
    scheduleLiveSessionsRefresh(120)
  })
  daemon.on('voice-asr-delta', (value) => emit({ type: 'voice-asr-delta', value }))
  daemon.on('submissions', (value) => emit({ type: 'submissions', value }))
  const workbenchWorkspace = (path: string) => authorizeWorkspace(path, store.state.preferences)
  git = new GitService(join(app.getPath('userData'), 'workbench'), workbenchWorkspace)
  terminals = new TerminalService(
    workbenchWorkspace,
    (value) => broadcast({ type: 'terminal', value }),
    () => !updater?.installing
  )
  browser = new BrowserService(
    () => window,
    (value) => broadcast({ type: 'browser', value }),
    (source) => emit({ type: 'browser-reveal', value: source }),
    (name) => daemon.registerBrowserSession(name),
    home
  )
  computer = new ComputerService(
    home,
    () => window,
    (value) => broadcast({ type: 'computer', value }),
    (leaseId, reason) => daemon.computerNotifyStopped(leaseId, reason),
    {
      panelWindows: () => panels?.all ?? [],
      showMainWindow: show,
      shouldCollapseToPill: () => store.state.preferences.computerCollapseToPill,
      showLiveIsland: () => store.state.preferences.islandLiveSessions,
      // Quitting disposes the bar; an idle bar must not reopen it (e.g. on daemon disconnect).
      keepVisibleWhenIdle: () =>
        !testMode && !quitting && store.state.preferences.islandAlwaysVisible,
      islandMode: () => store.state.preferences.islandMode,
      hoverExpand: () => store.state.preferences.islandHoverExpand,
      islandPinned: () => store.state.preferences.islandPinned,
      voiceShortcut: () => registeredVoiceHotkey ?? undefined,
      onPresentationChange: (islandMode) => {
        if (store.state.preferences.islandMode === islandMode) return
        store.state.preferences = { ...store.state.preferences, islandMode }
        void store.save().catch(() => {})
        broadcast({ type: 'preferences', value: { islandMode } })
        refreshTray()
      },
      onPinnedChange: (islandPinned) => {
        if (store.state.preferences.islandPinned === islandPinned) return
        store.state.preferences = { ...store.state.preferences, islandPinned }
        void store.save().catch(() => {})
        broadcast({ type: 'preferences', value: { islandPinned } })
      },
      onFocusSession: (source) => {
        if (rendererReady) emit({ type: 'navigate', value: source })
        else pendingNavigation = source
      },
      onStopSession: (sessionId) => {
        void daemon
          .stopLiveSession(sessionId)
          .then(() => scheduleLiveSessionsRefresh(80))
          .catch(() => {})
      },
      onRespondAction: async (payload) => {
        const answered = await daemon.respondSessionAction(payload)
        scheduleLiveSessionsRefresh(60)
        return answered
      },
      onRefreshSessions: () => {
        scheduleLiveSessionsRefresh(0)
      },
      onOpenSettings: () => {
        if (rendererReady) emit({ type: 'menu', value: 'settings' })
        else pendingMenuAction = 'settings'
      },
      onVoiceToggle: (continuous) => {
        dispatchIslandVoice(continuous ? 'continuous' : 'toggle')
      },
      onVoiceCancel: () => {
        dispatchIslandVoice('cancel')
      },
      onVoiceConfigure: () => {
        if (rendererReady) emit({ type: 'island-voice', value: { command: 'configure' } })
        else pendingVoiceConfig = true
      },
      theme: () => store.state.preferences.theme,
      language: () => store.state.preferences.language,
      pillUrl: computerPillPage
    }
  )
  ipcMain.handle('anda:computer-pill', (event, action) => {
    const pillId = computer?.pillWebContentsId()
    if (!pillId || event.sender.id !== pillId || event.senderFrame !== event.sender.mainFrame) {
      throw new Error('Untrusted IPC sender')
    }
    const current = new URL(event.senderFrame.url)
    const expected = new URL(computerPillPage())
    if (current.protocol !== expected.protocol || current.origin !== expected.origin) {
      throw new Error('Untrusted application origin')
    }
    return computer.handlePillAction(action)
  })
  computer.setCapabilitiesListener((payload) => {
    if (daemon?.view.connected && daemon.view.computerUse) {
      void daemon.registerComputerHelper(payload).catch(() => {})
    }
  })
  daemon.setComputerGrantProvider(() => computer.consumeStagedGrant())
  daemon.on('computer-disconnected', () => {
    void computer.onDaemonDisconnected().catch(() => {})
  })
  handleFrom('anda:computer', (sender, request) => {
    if (sender.panel && request?.action === 'prepare_grant')
      throw new Error('Untrusted IPC sender')
    return computer.handleUiRequest(request)
  })
  daemon.on('computer-request', async (message) => {
    try {
      const result = await computer.handleDaemonRequest(message.method, message.params || {})
      daemon.computerReply(message.id, result, null, message.connectionId)
    } catch (error) {
      daemon.computerReply(
        message.id,
        null,
        error instanceof Error ? error.message : 'Computer action failed',
        message.connectionId
      )
    }
  })
  updater = new DesktopUpdater(
    daemon,
    store,
    () => terminals.running,
    inform,
    updatesChanged,
    (value) => emit({ type: 'update-status', value })
  )
  void updater.recover().catch((error) => emit({ type: 'update', value: String(error) }))
  if (!testMode) updater.startAutomaticChecks()
  panels = new PanelWindows(
    createPanelWindow,
    (value) => emit({ type: 'panel-window', value }),
    (closing) => browser.release(closing)
  )
  handleFrom('anda:browser', (sender, request) => browser.request(request, sender.window))
  daemon.on('browser-action', async (message) => {
    const command = message.params
    const result = await browser.execute(command).then(
      (value) => ({ ok: true, value }),
      (error) => ({
        ok: false,
        value: null,
        error: error instanceof Error ? error.message : 'Browser action failed'
      })
    )
    daemon.browserReply(message.id, command.session, result, message.connectionId)
  })
  handle('anda:terminal', (request) => terminals.request(request))
  handle('anda:git', async (request) => {
    if (request?.action === 'worktree-archive') {
      if (terminals.uses(request.path))
        throw new Error('Close this worktree’s terminals before archiving it.')
      if (daemon.view.connected) {
        const response = (await daemon.rpc('tool_call', [
          { name: 'anda_bot_api', args: { type: 'ListSessions' } }
        ])) as {
          output: {
            result: Array<{
              workspace: string
              conversation_id: number
              has_goal: boolean
              background_task_count: number
            }>
          }
        }
        if (!Array.isArray(response.output?.result))
          throw new Error('Cannot verify active work. Try again after stopping the daemon.')
        const target = await realpath(request.path)
        for (const session of response.output.result) {
          if ((await realpath(session.workspace).catch(() => '')) !== target) continue
          if (session.has_goal || session.background_task_count)
            throw new Error('Stop the active agent task in this worktree before archiving it.')
          const conversation = (await daemon.rpc('tool_call', [
            {
              name: 'conversations_api',
              args: { type: 'GetConversation', _id: session.conversation_id }
            }
          ])) as { output: { result?: { status?: string } } }
          if (
            !['idle', 'completed', 'cancelled', 'failed'].includes(
              conversation.output?.result?.status || ''
            )
          )
            throw new Error(
              'An agent is still using this worktree. Finish or stop it before archiving.'
            )
        }
      }
      const result = await dialog.showMessageBox(BrowserWindow.getFocusedWindow() ?? window!, {
        type: 'warning',
        message: 'Archive this worktree?',
        detail: `${request.path}\nAnda will save a Git snapshot before removing the checkout. Stop any agents or other applications using this folder first.`,
        buttons: ['Cancel', 'Archive'],
        defaultId: 0,
        cancelId: 0
      })
      if (result.response !== 1) throw new Error('Archive cancelled')
    }
    return git.request(request)
  })
  handle('anda:workspace-file', async (request: WorkspaceFileRequest) => {
    if (!request || typeof request !== 'object') throw new Error('Invalid file request')
    const root = await authorizeFileRoot(request.workspace, store.state.preferences, home)
    if (request.action === 'read') return readWorkspaceFile(root, request.path)
    if (request.action === 'list') return listWorkspaceDirectory(root, request.path)
    if (request.action === 'files') return listWorkspaceFiles(root)
    if (request.action === 'reveal') {
      shell.showItemInFolder(request.path ? await resolveWorkspacePath(root, request.path) : root)
      return null
    }
    throw new Error('Unsupported file request')
  })
  handle('anda:bootstrap', bootstrap)
  handle('anda:ready', () => {
    rendererReady = true
    // Replay the latest status: a check may finish between bootstrap and ready.
    if (updater.status) emit({ type: 'update-status', value: updater.status })
    emit({ type: 'update-offer', value: updater.offer })
    if (pendingMenuAction) {
      emit({ type: 'menu', value: pendingMenuAction })
      pendingMenuAction = null
    }
    if (pendingInstall) {
      emit({ type: 'mcp-install', value: pendingInstall })
      pendingInstall = null
    }
    if (pendingVoiceConfig) {
      emit({ type: 'island-voice', value: { command: 'configure' } })
      pendingVoiceConfig = false
    }
    if (pendingVoiceCommand) {
      emit({ type: 'island-voice', value: { command: pendingVoiceCommand } })
      pendingVoiceCommand = null
    }
  })
  handleFrom('anda:island-voice', (sender, raw: IslandVoiceState) => {
    if (sender.panel) throw new Error('Untrusted IPC sender')
    if (quitting || !raw || typeof raw !== 'object') return
    const phase = ['idle', 'listening', 'processing', 'speaking', 'error'].includes(raw.phase)
      ? raw.phase
      : 'idle'
    setVoiceActive(phase !== 'idle')
    computer?.updateVoiceState({
      available: Boolean(raw.available),
      phase,
      continuous: Boolean(raw.continuous),
      level: typeof raw.level === 'number' && Number.isFinite(raw.level) ? raw.level : 0,
      transcript: typeof raw.transcript === 'string' ? raw.transcript.slice(-400) : undefined,
      error: typeof raw.error === 'string' ? raw.error.slice(0, 240) : undefined,
      shortcut: registeredVoiceHotkey ?? undefined
    })
  })
  handleFrom('anda:voice-shortcut:pause', (sender, paused: boolean) => {
    if (sender.panel) throw new Error('Untrusted IPC sender')
    voiceShortcutPaused = Boolean(paused)
    syncVoiceShortcut()
  })
  handle('anda:connect', () => connectNow())
  handle('anda:control', async (action) => {
    if (!['stop', 'restart'].includes(action)) throw new Error('Invalid daemon action')
    return controlDaemon(action)
  })
  handleFrom('anda:rpc', async (sender, method, params, submissionId) => {
    // A panel reads resources and registers worktrees; chats are sent from the main window.
    if (sender.panel && method === 'agent_run') throw new Error('Untrusted IPC sender')
    try {
      if (
        method === 'agent_run' &&
        daemon.view.liveEvents &&
        params?.[0]?.meta?.source?.startsWith('desktop:')
      ) {
        params[0].meta.browser_session = await browser.registerSource(params[0].meta.source)
      }
      const result = await daemon.rpc(method, params, submissionId)
      if (
        method === 'tool_call' &&
        params?.[0]?.name === 'conversations_api' &&
        params?.[0]?.args?.type === 'DeleteSourceState'
      ) {
        const output = (
          result as {
            output?: { error?: unknown; result?: { deleted?: boolean; source?: string } }
          }
        )?.output
        if (
          output?.error == null &&
          output?.result?.deleted &&
          typeof output.result.source === 'string'
        )
          browser.destroySource(output.result.source)
      }
      return result
    } finally {
      if (method === 'agent_run') emit({ type: 'submissions', value: store.state.pending })
    }
  })
  handle('anda:chatgpt', (request: unknown) => daemon.chatgpt(request))
  handle('anda:config', (method, content, revision) => {
    if (
      !['GET', 'PUT'].includes(method) ||
      (method === 'PUT' && (typeof content !== 'string' || content.length > 2_000_000))
    )
      throw new Error('Invalid configuration request')
    if (revision !== undefined && (typeof revision !== 'string' || revision.length > 200))
      throw new Error('Invalid revision')
    return daemon.config(method, content, revision)
  })
  handleFrom('anda:preferences', async (sender, patch: Partial<Preferences>) => {
    validatePreferences(patch)
    const normalizedPatch: Partial<Preferences> =
      patch.islandVoiceHotkey !== undefined
        ? {
            ...patch,
            islandVoiceHotkey:
              normalizeGlobalHotkey(patch.islandVoiceHotkey) ?? DEFAULT_ISLAND_VOICE_HOTKEY
          }
        : patch
    const previousChats = store.state.preferences.chats
    if (
      normalizedPatch.betaUpdates !== undefined &&
      normalizedPatch.betaUpdates !== store.state.preferences.betaUpdates
    )
      updater.changeBetaUpdates(normalizedPatch.betaUpdates)
    store.state.preferences = { ...store.state.preferences, ...normalizedPatch }
    await store.save()
    if (normalizedPatch.chats) {
      const remaining = new Set(store.state.preferences.chats.map((chat) => chat.source))
      for (const { source } of previousChats)
        if (!remaining.has(source)) browser.destroySource(source)
    }
    // The other windows merge the change into the preferences they show.
    broadcast({ type: 'preferences', value: normalizedPatch }, sender.window)
    if (normalizedPatch.theme) nativeTheme.themeSource = normalizedPatch.theme
    if (typeof normalizedPatch.launchAtLogin === 'boolean' && app.isPackaged)
      app.setLoginItemSettings({
        openAtLogin: normalizedPatch.launchAtLogin,
        args: ['--hidden']
      })
    if (normalizedPatch.language) {
      await persistUiLanguage(normalizedPatch.language).catch(() => {})
      refreshTray()
    }
    if (normalizedPatch.islandMode) {
      computer?.setIslandMode(normalizedPatch.islandMode)
      refreshTray()
    }
    // Connecting read the camera's size only for an island that was on.
    if (
      (normalizedPatch.islandLiveSessions || normalizedPatch.islandAlwaysVisible) &&
      process.platform === 'darwin'
    )
      void computer?.doctor().catch(() => {})
    if (normalizedPatch.islandPinned !== undefined) {
      computer?.pillController().setPreferredPinned(normalizedPatch.islandPinned, false)
    }
    if (
      normalizedPatch.islandVoiceShortcut !== undefined ||
      normalizedPatch.islandVoiceHotkey !== undefined
    ) {
      if (normalizedPatch.islandVoiceHotkey !== undefined) voiceShortcutPaused = false
      syncVoiceShortcut()
      if (
        store.state.preferences.islandVoiceShortcut &&
        !voiceShortcutPaused &&
        !registeredVoiceHotkey &&
        !testMode
      ) {
        const key = formatHotkey(configuredVoiceHotkey(), process.platform)
        const copy = computerPillCopy(store.state.preferences.language)
        emit({ type: 'update', value: copy.voiceShortcutTaken(key) })
      }
    }
    if (
      normalizedPatch.islandLiveSessions !== undefined ||
      normalizedPatch.islandAlwaysVisible !== undefined
    )
      refreshTray()
    if (
      normalizedPatch.islandLiveSessions !== undefined ||
      normalizedPatch.islandAlwaysVisible !== undefined ||
      normalizedPatch.islandHoverExpand !== undefined ||
      normalizedPatch.islandVoiceShortcut !== undefined ||
      normalizedPatch.islandVoiceHotkey !== undefined ||
      normalizedPatch.language ||
      normalizedPatch.theme
    ) {
      computer?.syncIslandVisibility()
      scheduleLiveSessionsRefresh(0)
    }
  })
  handleFrom('anda:panel', (sender, request: PanelRequest) => {
    if (!request || typeof request !== 'object') throw new Error('Invalid panel request')
    const { action } = request
    if (action === 'state') {
      if (!sender.panel) throw new Error('Only a panel window has panel state')
      return {
        tab: sender.panel,
        context: panels!.context,
        preferences: store.state.preferences,
        platform: process.platform,
        fullScreen: sender.window.isFullScreen()
      } satisfies PanelWindowState
    }
    if (action === 'context') {
      if (sender.panel) throw new Error('Only the main window sets the panel context')
      if (Buffer.byteLength(JSON.stringify(request.context ?? null)) > 4 * 1024 * 1024)
        throw new Error('Panel context is too large')
      panels!.setContext(request.context)
      return
    }
    if (!isPanelTab(request.tab)) throw new Error('Invalid panel')
    if (action === 'open') {
      if (sender.panel) throw new Error('Only the main window opens panel windows')
      const at = request.at
      if (at !== undefined && !(Number.isFinite(at?.x) && Number.isFinite(at?.y)))
        throw new Error('Invalid panel window position')
      panels!.open(request.tab, request.focus === true, at)
    } else if (action === 'dock') {
      if (
        sender.panel !== request.tab ||
        (request.edge !== undefined && !isPanelEdge(request.edge))
      )
        throw new Error('Invalid panel dock')
      panels!.dock(request.tab, request.edge ?? 'canvas')
      show()
    } else throw new Error('Unsupported panel request')
  })
  handle('anda:storage:get', (keys: string[]) => {
    if (
      !Array.isArray(keys) ||
      keys.length > 30 ||
      keys.some((k) => typeof k !== 'string' || k.length > 200)
    )
      throw new Error('Invalid storage keys')
    return Object.fromEntries(
      keys
        .filter((k) => Object.hasOwn(store.state.storage, k))
        .map((k) => [k, store.state.storage[k]])
    )
  })
  handle('anda:storage:set', async (items: Record<string, unknown>) => {
    if (
      !items ||
      typeof items !== 'object' ||
      Array.isArray(items) ||
      Buffer.byteLength(JSON.stringify(items)) > 2 * 1024 * 1024 ||
      Object.keys(items).some((k) => /token|secret|password|__proto__|constructor/i.test(k))
    )
      throw new Error('Invalid desktop storage')
    store.state.storage = { ...store.state.storage, ...items }
    await store.save()
  })
  handle('anda:workspace', async () => {
    const result = await dialog.showOpenDialog(window!, {
      properties: ['openDirectory', 'createDirectory'],
      title: 'Choose a workspace'
    })
    const path = result.canceled ? null : result.filePaths[0]
    // Sending or opening a chat registers its workspace again, so a stopped
    // daemon must not prevent adding the project.
    if (path && daemon.view.connected)
      await daemon.rpc('register_workspace', [path]).catch(() => {})
    return path || null
  })
  handle('anda:binary', async () => {
    const result = await dialog.showOpenDialog(window!, {
      properties: ['openFile'],
      title: 'Choose the anda executable'
    })
    if (!result.canceled && result.filePaths[0]) {
      if (store.state.preferences.betaUpdates) {
        updater.changeBetaUpdates(false)
        store.state.preferences.betaUpdates = false
        broadcast({ type: 'preferences', value: { betaUpdates: false } })
      }
      store.state.binary = result.filePaths[0]
      await store.save()
      daemon.disconnect()
    }
    return connectNow()
  })
  handle('anda:notify', (source: string, title: string, body: string) => {
    if (
      typeof source !== 'string' ||
      typeof title !== 'string' ||
      typeof body !== 'string' ||
      !store.state.preferences.notifications ||
      !Notification.isSupported()
    )
      return
    if (window?.isFocused() && store.state.preferences.activeSource === source) return
    const key = `${source}:${title}:${body}`
    if ((notificationTimes.get(key) || 0) + 60_000 > Date.now()) return
    if (notificationTimes.size > 500) notificationTimes.clear()
    notificationTimes.set(key, Date.now())
    const notification = new Notification({
      title: title.slice(0, 120),
      body: body.slice(0, 240)
    })
    notification.on('click', () => {
      show()
      emit({ type: 'navigate', value: source })
    })
    notification.show()
  })
  handle('anda:submission:read', (id: string) => daemon.readSubmission(id))
  handle('anda:submission:acknowledge', (id: string) => daemon.acknowledgeSubmission(id))
  handle('anda:external', (url: unknown) => shell.openExternal(externalUrl(url)))
  handle('anda:print', async (html: string) => {
    if (typeof html !== 'string' || Buffer.byteLength(html) > 4 * 1024 * 1024)
      throw new Error('Print content is too large')
    const preview = new BrowserWindow({
      show: false,
      parent: window || undefined,
      webPreferences: {
        sandbox: true,
        contextIsolation: true,
        nodeIntegration: false,
        javascript: false,
        partition: 'anda-print'
      }
    })
    preview.webContents.setWindowOpenHandler(() => ({ action: 'deny' }))
    preview.webContents.on('will-navigate', (event) => event.preventDefault())
    const csp = `<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; img-src data: blob:">`
    try {
      await preview.loadURL(
        'data:text/html;charset=utf-8,' + encodeURIComponent(html.replace('<head>', '<head>' + csp))
      )
      await new Promise<void>((resolve) =>
        preview.webContents.print({ silent: false, printBackground: false }, () => resolve())
      )
    } finally {
      preview.destroy()
    }
  })
  handle('anda:logs', showLogs)
  handle('anda:update', () => runUpdate(() => updater.check()))
  // The status bar shows a download inline; the renderer opens the dialog itself.
  handle('anda:update-continue', async () => {
    await updater.continueUpdate().catch(() => {})
    return updater.status
  })
  handle('anda:extension-token', copyExtensionToken)
  const command = (
    action: MenuAction,
    label: string,
    options: Electron.MenuItemConstructorOptions = {}
  ): Electron.MenuItemConstructorOptions => ({
    label,
    accelerator: accelerator(action, process.platform),
    click: (_item, focused) => menuAction(action, focused),
    ...options
  })
  const menu: Electron.MenuItemConstructorOptions[] = [
    ...(process.platform === 'darwin' ? [{ role: 'appMenu' as const }] : []),
    {
      label: 'File',
      submenu: [
        command('new-chat', 'New Chat', { id: 'anda-new-chat' }),
        // The renderer owns ⌘K, which also reaches it from inside a terminal.
        command('search', 'Search Chats', { registerAccelerator: false }),
        command('settings', 'Settings', { id: 'anda-settings' }),
        { type: 'separator' },
        { role: 'close' },
        ...(process.platform !== 'darwin' ? [{ role: 'quit' as const }] : [])
      ]
    },
    { role: 'editMenu' },
    {
      label: 'View',
      submenu: [
        command('toggle-sidebar', 'Toggle Sidebar'),
        command('toggle-panels', 'Toggle Side Panel'),
        { type: 'separator' },
        command('panel:resources', 'Files'),
        command('panel:changes', 'Changes'),
        command('panel:terminal', 'Terminal'),
        command('panel:browser', 'Browser'),
        command('find', 'Find in Panel'),
        { type: 'separator' },
        command('back', 'Back'),
        command('forward', 'Forward'),
        command('previous-chat', 'Previous Chat'),
        command('next-chat', 'Next Chat'),
        { type: 'separator' },
        { role: 'reload' },
        { role: 'forceReload' },
        { role: 'toggleDevTools' },
        { type: 'separator' },
        { role: 'resetZoom' },
        { role: 'zoomIn' },
        { role: 'zoomOut' },
        { type: 'separator' },
        { role: 'togglefullscreen' }
      ]
    },
    { role: 'windowMenu' },
    {
      label: 'Help',
      submenu: [
        {
          label: 'Anda Documentation',
          click: () => {
            void shell.openExternal('https://anda.bot')
          }
        },
        { label: 'Open Logs', click: () => void showLogs() }
      ]
    }
  ]
  Menu.setApplicationMenu(Menu.buildFromTemplate(menu))
  // A login start stays in the tray; the window is created when first shown.
  // macOS login items get no arguments, so ask the system how it started us.
  const loginStart =
    process.argv.includes('--hidden') ||
    (process.platform === 'darwin' && app.isPackaged && app.getLoginItemSettings().wasOpenedAtLogin)
  if (!loginStart) createWindow()
  const iconPath = app.isPackaged
    ? join(process.resourcesPath, 'logo-tray.png')
    : resolve(__dirname, '../../../anda_bot/assets/logo-tray.png')
  const image = nativeImage.createFromPath(iconPath).resize({ width: 18, height: 18 })
  image.setTemplateImage(process.platform === 'darwin')
  tray = new Tray(image)
  tray.setToolTip('Anda')
  refreshTray()
  tray.on('click', show)
  powerMonitor.on('resume', () => {
    if (!daemon.manuallyStopped) void connectNow(false)
  })
  syncVoiceShortcut()
  if (
    !testMode &&
    store.state.preferences.islandLiveSessions &&
    store.state.preferences.islandAlwaysVisible
  ) {
    computer.syncIslandVisibility()
    if (process.platform === 'darwin') {
      void computer.doctor().catch(() => {})
    }
  }
  // The tray owns the service at login, before any window asks for it.
  if (!daemon.manuallyStopped) void connectNow()
  if (process.platform !== 'darwin')
    nativeTheme.on('updated', () => {
      for (const target of [window, ...(panels?.all ?? [])])
        if (target && !target.isDestroyed()) target.setTitleBarOverlay(titleBarOverlay())
    })
}

if (hasLock)
  app
    .whenReady()
    .then(setup)
    .catch((error) => {
      dialog.showErrorBox(
        'Anda could not start',
        error instanceof Error ? error.message : String(error)
      )
      app.quit()
    })
