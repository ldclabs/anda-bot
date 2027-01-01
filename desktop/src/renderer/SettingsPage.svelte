<script lang="ts" module>
  export type SettingsCategory = 'general' | 'appearance' | 'config' | 'audio' | 'runtime'
  export type ConfigSectionId =
    | 'runtime'
    | 'models'
    | 'tts'
    | 'transcription'
    | 'channels'
    | 'users'
</script>

<script lang="ts">
  /**
   * Settings, one category at a time from a side list: General (model
   * connection, notifications, login start), Appearance, the agent's
   * configuration, Audio and the Runtime the app talks to.
   */
  import { AudioLines, Palette, Server, Settings2, SlidersHorizontal } from '@lucide/svelte'
  import DropdownMenu from '$lib/anda/DropdownMenu.svelte'
  import type { DesktopClient } from './client.svelte'
  import type { Preferences } from '../shared/contract'
  import type { ComputerDoctorReport } from '../shared/computer'
  import { readComputerUseEnabled, setComputerUseEnabled } from '../shared/computer-config'
  import {
    DEFAULT_ISLAND_VOICE_HOTKEY,
    formatHotkey,
    hotkeyFromKeyboardEvent
  } from '../shared/hotkey'
  import type { Label } from './labels'
  import AudioPanel from './AudioPanel.svelte'
  import LocaleSwitcher from './LocaleSwitcher.svelte'
  import type { RuntimeActions } from './Sidebar.svelte'

  let {
    client,
    t,
    category = $bindable('general'),
    configDirty = $bindable(false),
    configSectionRequest = $bindable(null),
    visible,
    runtime
  }: {
    client: DesktopClient
    t: (key: Label) => string
    visible: boolean
    configDirty?: boolean
    configSectionRequest?: ConfigSectionId | null
    category?: SettingsCategory
    runtime: RuntimeActions
  } = $props()

  const categories: { id: SettingsCategory; label: Label; icon: typeof Settings2 }[] = [
    { id: 'general', label: 'general', icon: Settings2 },
    { id: 'appearance', label: 'theme', icon: Palette },
    { id: 'config', label: 'config', icon: SlidersHorizontal },
    { id: 'audio', label: 'audio', icon: AudioLines },
    { id: 'runtime', label: 'runtime', icon: Server }
  ]
  const themeItems = $derived<{ value: Preferences['theme']; label: string }[]>([
    { value: 'system', label: t('system') },
    { value: 'light', label: t('light') },
    { value: 'dark', label: t('dark') }
  ])
  const islandModeItems = $derived<{ value: Preferences['islandMode']; label: string }[]>([
    { value: 'notch', label: t('islandPresentationNotch') },
    { value: 'floating', label: t('islandPresentationFloating') }
  ])

  async function preference(patch: Partial<Preferences>) {
    try {
      await client.savePreferences(patch)
    } catch (error) {
      client.fail(error)
    }
  }
  async function chooseBinary() {
    try {
      client.connection = await window.anda.chooseBinary()
      if (client.authorized) await client.refresh()
    } catch (error) {
      client.fail(error)
    }
  }
  async function setBetaUpdates(input: HTMLInputElement) {
    const betaUpdates = input.checked
    input.checked = client.preferences.betaUpdates
    try {
      await window.anda.preferences({ betaUpdates })
      client.preferences.betaUpdates = betaUpdates
    } catch (error) {
      client.fail(error)
    }
  }
  let computerDoctor = $state<ComputerDoctorReport | null>(null)
  let computerChecking = $state(false)
  let openingPrivacy = $state(false)
  let returningFromPrivacy = false
  let checkSequence = 0
  const capturePending = $derived(
    computerDoctor?.desktopScreenRecordingGranted === true &&
      computerDoctor.screenRecordingGranted === false
  )
  let computerConfigEnabled = $state<boolean | null>(null)
  let computerToggling = $state(false)
  let recordingHotkey = $state(false)
  let hotkeyError = $state('')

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

  const activeVoiceHotkey = $derived(
    client.preferences.islandVoiceHotkey || DEFAULT_ISLAND_VOICE_HOTKEY
  )
  const formattedVoiceHotkey = $derived(formatHotkey(activeVoiceHotkey, client.platform))
  const isCustomVoiceHotkey = $derived(activeVoiceHotkey !== DEFAULT_ISLAND_VOICE_HOTKEY)
  const computerEffectiveEnabled = $derived(
    computerConfigEnabled ?? Boolean(client.connection.computerUse)
  )
  const computerRestartPending = $derived(
    computerConfigEnabled !== null &&
      client.authorized &&
      computerConfigEnabled !== Boolean(client.connection.computerUse)
  )

  function stopHotkeyRecording() {
    if (!recordingHotkey) return
    recordingHotkey = false
    void window.anda.pauseVoiceShortcut?.(false).catch(() => {})
  }

  function startHotkeyRecording() {
    hotkeyError = ''
    recordingHotkey = true
    void window.anda.pauseVoiceShortcut?.(true).catch(() => {})
  }

  function handleHotkeyKeyDown(event: KeyboardEvent) {
    if (!recordingHotkey) return
    event.preventDefault()
    event.stopPropagation()
    if (event.code === 'Escape') {
      hotkeyError = ''
      stopHotkeyRecording()
      return
    }
    if (MODIFIER_CODES.has(event.code)) return
    const captured = hotkeyFromKeyboardEvent(event, client.platform)
    if (!captured) {
      hotkeyError = t('islandVoiceHotkeyInvalid')
      return
    }
    hotkeyError = ''
    recordingHotkey = false
    void window.anda.pauseVoiceShortcut?.(false).catch(() => {})
    void preference({ islandVoiceHotkey: captured })
  }

  function resetVoiceHotkey() {
    hotkeyError = ''
    stopHotkeyRecording()
    void preference({ islandVoiceHotkey: DEFAULT_ISLAND_VOICE_HOTKEY })
  }

  async function loadComputerConfigState() {
    try {
      const response = (await window.anda.config('GET')) as { content?: string }
      if (typeof response?.content === 'string') {
        computerConfigEnabled = readComputerUseEnabled(response.content)
      }
    } catch {
      // Keep daemon capability fallback if config cannot be read right now.
    }
  }

  async function checkComputerPermissions(refresh = false) {
    const sequence = ++checkSequence
    computerChecking = true
    try {
      const report = await window.anda.computer<ComputerDoctorReport>({ action: 'doctor', refresh })
      if (sequence === checkSequence) computerDoctor = report
    } catch (error) {
      if (sequence === checkSequence) client.fail(error)
    } finally {
      if (sequence === checkSequence) computerChecking = false
    }
  }

  async function toggleComputerUse(enabled: boolean) {
    if (computerToggling) return
    computerToggling = true
    try {
      const response = (await window.anda.config('GET')) as {
        content?: string
        revision?: string
      }
      const next = setComputerUseEnabled(response?.content ?? '', enabled)
      await window.anda.config('PUT', next, response?.revision)
      computerConfigEnabled = enabled
      if (client.authorized) {
        const restarted = await restartConfiguredDaemon()
        if (restarted) {
          await checkComputerPermissions(false)
        }
      }
    } catch (error) {
      client.fail(error)
    } finally {
      computerToggling = false
    }
  }

  async function openComputerPrivacy(kind: 'accessibility' | 'screen_recording') {
    if (openingPrivacy) return
    openingPrivacy = true
    returningFromPrivacy = true
    try {
      await window.anda.computer({ action: 'open_privacy_settings', kind })
    } catch (error) {
      returningFromPrivacy = false
      client.fail(error)
    } finally {
      openingPrivacy = false
    }
  }

  async function stopComputerTask() {
    try {
      await window.anda.computer({ action: 'stop' })
    } catch (error) {
      client.fail(error)
    }
  }

  function permissionLabel(value: boolean | null | undefined): string {
    if (value === true) return t('computerPermissionGranted')
    if (value === false) return t('computerPermissionDenied')
    return t('computerPermissionUnknown')
  }

  $effect(() => {
    if (!visible || category !== 'appearance' || !client.preferences.islandVoiceShortcut) {
      stopHotkeyRecording()
    }
  })

  $effect(() => {
    if (!recordingHotkey) return
    const onBlur = () => stopHotkeyRecording()
    window.addEventListener('blur', onBlur)
    return () => {
      window.removeEventListener('blur', onBlur)
    }
  })

  $effect(() => {
    return () => {
      stopHotkeyRecording()
    }
  })

  $effect(() => {
    if (!visible || category !== 'runtime') return
    void client.connection.instanceId
    void loadComputerConfigState()
    void checkComputerPermissions(false)
    const onFocus = () => {
      void checkComputerPermissions(returningFromPrivacy)
      returningFromPrivacy = false
    }
    window.addEventListener('focus', onFocus)
    return () => window.removeEventListener('focus', onFocus)
  })

  async function restartConfiguredDaemon(): Promise<boolean> {
    const previousInstance = client.connection.instanceId
    await runtime.restart()
    if (!client.authorized) throw new Error(client.connection.error || t('disconnected'))
    // The native confirmation can be cancelled. Verify a new daemon instance.
    return Boolean(client.connection.instanceId && client.connection.instanceId !== previousInstance)
  }
</script>

{#snippet toggle(checked: boolean, name: string, onchange: (value: boolean) => void)}
  <button
    type="button"
    role="switch"
    class="switch"
    aria-checked={checked}
    aria-label={name}
    onclick={() => onchange(!checked)}><span></span></button
  >
{/snippet}

{#snippet permissionRow(kind: 'accessibility' | 'screen_recording', granted: boolean | null)}
  {@const label = t(kind === 'accessibility' ? 'computerAccessibility' : 'computerScreenRecording')}
  {@const pending = kind === 'screen_recording' && capturePending}
  {@const action = t(granted || pending ? 'settings' : 'computerGrantPermission')}
  <dt>{label}</dt>
  <dd class="computer-status-value">
    <span class="connection-dot" class:online={granted === true}></span>
    <span>{pending ? t('computerCapturePending') : permissionLabel(granted)}</span>
    {#if client.platform === 'darwin' && computerDoctor?.available}
      <button
        type="button"
        class="inline-action"
        aria-label={`${label} · ${action}`}
        disabled={openingPrivacy || computerChecking}
        onclick={() => void openComputerPrivacy(kind)}>{action}</button
      >
    {/if}
  </dd>
{/snippet}

<div class="settings-layout" hidden={!visible}>
  <nav class="settings-nav" aria-label={t('settings')}>
    {#each categories as item (item.id)}<button
        class:active={category === item.id}
        aria-current={category === item.id ? 'page' : undefined}
        onclick={() => (category = item.id)}><item.icon size={15} />{t(item.label)}</button
      >{/each}
  </nav>
  {#if category === 'config' || configDirty}<div
      class="management-page"
      hidden={category !== 'config'}
    >
      {#await import('$extension/ConfigApp.svelte')}
        <p role="status" class="p-4 text-sm">{t('loading')}</p>
      {:then module}
        <module.default
          bind:dirty={configDirty}
          bind:sectionRequest={configSectionRequest}
          onConfigChanged={() => client.refreshAfterConfigChange()}
          onRestartDaemon={client.authorized ? restartConfiguredDaemon : undefined}
        />
      {:catch error}<p role="alert" class="workbench-error">{String(error)}</p>{/await}
    </div>{/if}
  {#if visible && category === 'audio'}<AudioPanel {client} />
  {:else if category === 'appearance'}<div class="settings-page">
      <h1>{t('theme')}</h1>
      <div class="setting-row">
        <span>{t('colorTheme')}</span><DropdownMenu
          items={themeItems}
          value={client.preferences.theme}
          onSelect={(theme) => void preference({ theme })}
          ariaLabel={t('theme')}
          align="end"
        />
      </div>
      <div class="setting-row">
        <span>{t('language')}</span><LocaleSwitcher {client} />
      </div>
      <div class="setting-row">
        <span class="setting-label"
          ><span>{t('islandLiveSessions')}</span><small>{t('islandLiveSessionsHint')}</small></span
        >
        {@render toggle(
          client.preferences.islandLiveSessions,
          t('islandLiveSessions'),
          (islandLiveSessions) => preference({ islandLiveSessions })
        )}
      </div>
      {#if client.preferences.islandLiveSessions}
        <div class="setting-row">
          <span>{t('islandPresentation')}</span><DropdownMenu
            items={islandModeItems}
            value={client.preferences.islandMode}
            onSelect={(islandMode) => void preference({ islandMode })}
            ariaLabel={t('islandPresentation')}
            align="end"
          />
        </div>
        <div class="setting-row">
          <span class="setting-label"
            ><span>{t('islandAlwaysVisible')}</span><small>{t('islandAlwaysVisibleHint')}</small></span
          >
          {@render toggle(
            client.preferences.islandAlwaysVisible,
            t('islandAlwaysVisible'),
            (islandAlwaysVisible) => preference({ islandAlwaysVisible })
          )}
        </div>
        <div class="setting-row">
          <span class="setting-label"
            ><span>{t('islandHoverExpand')}</span><small>{t('islandHoverExpandHint')}</small></span
          >
          {@render toggle(
            client.preferences.islandHoverExpand,
            t('islandHoverExpand'),
            (islandHoverExpand) => preference({ islandHoverExpand })
          )}
        </div>
      {/if}
      <div class="setting-row">
        <span class="setting-label"
          ><span>{t('islandVoiceShortcut')}</span><small
            >{t('islandVoiceShortcutHint').replace('{hotkey}', formattedVoiceHotkey)}</small
          ></span
        >
        {@render toggle(
          client.preferences.islandVoiceShortcut,
          t('islandVoiceShortcut'),
          (islandVoiceShortcut) => preference({ islandVoiceShortcut })
        )}
      </div>
      {#if client.preferences.islandVoiceShortcut}
        <div class="setting-row">
          <span class="setting-label"
            ><span>{t('islandVoiceHotkey')}</span><small>{t('islandVoiceHotkeyHint')}</small>{#if hotkeyError}<small
                class="hotkey-error"
                role="alert">{hotkeyError}</small
              >{/if}</span
          >
          <div class="hotkey-controls">
            <button
              type="button"
              class="hotkey-recorder"
              class:recording={recordingHotkey}
              aria-label={t('islandVoiceHotkey')}
              onclick={() => (recordingHotkey ? stopHotkeyRecording() : startHotkeyRecording())}
              onkeydown={handleHotkeyKeyDown}
              onblur={stopHotkeyRecording}
              >{recordingHotkey ? t('islandVoiceHotkeyPress') : formattedVoiceHotkey}</button
            >
            {#if isCustomVoiceHotkey}<button
                type="button"
                class="hotkey-reset"
                onclick={resetVoiceHotkey}>{t('islandVoiceHotkeyReset')}</button
              >{/if}
          </div>
        </div>
      {/if}
    </div>
  {:else if category === 'runtime'}<div class="settings-page">
      <h1>{t('runtime')}</h1>
      <section class="runtime-card" aria-label={t('runtime')}>
        <div class="runtime-status">
          <span class:online={client.authorized} class="connection-dot"></span>
          <strong>{client.authorized ? t('connected') : t('disconnected')}</strong>
          {#if client.connection.version}<span class="muted">v{client.connection.version}</span
            >{/if}
        </div>
        {#if client.connection.error}<p class="workbench-error">{client.connection.error}</p>{/if}
        <dl>
          <dt>{t('executable')}</dt>
          <dd class="runtime-path">{client.connection.binary || t('noBinary')}</dd>
          <dt>{t('andaHome')}</dt>
          <dd class="runtime-path">{client.connection.home}</dd>
        </dl>
      </section>
      <label class="setting-row">
        <span class="setting-label">
          {t('betaUpdates')}
          {#if !client.connection.bundleOwnsRuntime}<small>{t('betaRuntimeRequired')}</small>{/if}
        </span>
        <input
          type="checkbox"
          checked={client.preferences.betaUpdates}
          disabled={(!client.connection.bundleOwnsRuntime && !client.preferences.betaUpdates) ||
            client.updateStatus?.phase === 'running'}
          onchange={(event) => void setBetaUpdates(event.currentTarget)}
        />
      </label>
      <div class="settings-buttons">
        <button onclick={() => void chooseBinary()}>{t('chooseBinary')}</button><button
          onclick={() => runtime.showLogs()}>{t('logs')}</button
        ><button onclick={() => void runtime.copyToken()}>{t('extensionToken')}</button><button
          onclick={() => void runtime.checkUpdate()}>{t('update')}</button
        >
      </div>
      <h2>{t('daemonControl')}</h2>
      <div class="settings-buttons">
        {#if client.authorized}<button onclick={() => void runtime.restart()}
            >{t('restartDaemon')}</button
          ><button class="danger" onclick={() => runtime.stop()}>{t('stopDaemon')}</button
          >{:else}<button class="primary" onclick={() => void runtime.reconnect()}
            >{t('reconnect')}</button
          >{/if}
      </div>
      <h2>{t('computerUse')}</h2>
      <p class="muted">{t('computerUseHint')}</p>
      <div class="setting-row">
        <span class="setting-label"
          ><span>{t('computerEnable')}</span><small>{t('computerEnableHint')}</small></span
        >
        <button
          type="button"
          role="switch"
          class="switch"
          disabled={computerToggling}
          aria-checked={computerEffectiveEnabled}
          aria-label={t('computerEnable')}
          onclick={() => void toggleComputerUse(!computerEffectiveEnabled)}><span></span></button
        >
      </div>
      <div class="setting-row">
        <span class="setting-label"
          ><span>{t('computerCollapseToPill')}</span><small
            >{t('computerCollapseToPillHint')}</small
          ></span
        >
        {@render toggle(
          client.preferences.computerCollapseToPill,
          t('computerCollapseToPill'),
          (computerCollapseToPill) => preference({ computerCollapseToPill })
        )}
      </div>
      <section class="runtime-card computer-status-card" aria-label={t('computerUse')}>
        <dl aria-live="polite" aria-busy={computerChecking}>
          <dt>{t('computerStatus')}</dt>
          <dd class="computer-status-value">
            <span
              class:online={Boolean(client.connection.computerUse)}
              class="connection-dot"
            ></span>
            <span
              >{client.connection.computerUse
                ? t('computerEnabledActive')
                : t('computerDisabled')}</span
            >
            {#if computerRestartPending}<button
                type="button"
                class="inline-action"
                onclick={() => void restartConfiguredDaemon()}>{t('restartDaemon')}</button
              >{/if}
          </dd>
          {#if computerDoctor}
            <dt>{t('computerHelper')}</dt>
            <dd class="computer-status-value">
              <span class="connection-dot" class:online={computerDoctor.available}></span>
              <span>
                {computerDoctor.available ? t('computerHelperReady') : t('computerHelperUnavailable')}
              </span>
            </dd>
            {@render permissionRow('accessibility', computerDoctor.accessibilityGranted)}
            {@render permissionRow('screen_recording', computerDoctor.screenRecordingGranted)}
          {/if}
        </dl>
        {#if computerDoctor?.error}<p class="workbench-error">{computerDoctor.error}</p>{/if}
        {#if computerRestartPending}<p class="muted">{t('computerRestartRequired')}</p>{/if}
        {#if client.platform === 'darwin' && computerDoctor?.screenRecordingGranted === false}<p
            class="muted"
          >
            {t('computerScreenRecordingRestartHint')}
          </p>{/if}
      </section>
      <div class="settings-buttons">
        <button
          disabled={computerChecking || openingPrivacy}
          onclick={() => void checkComputerPermissions(true)}>{t('computerCheckPermissions')}</button
        >
        <button class="danger" onclick={() => void stopComputerTask()}
          >{t('computerStopNow')}</button
        >
      </div>
    </div>
  {:else if category === 'general'}<div class="settings-page">
      <h1>{t('general')}</h1>
      <div class="setting-row">
        <span class="setting-label"
          ><span>{t('modelConnection')}</span><small>{t('modelConnectionHint')}</small></span
        >
        <button class="primary" onclick={() => (client.modelSetupOpen = true)}
          >{t('connectModel')}</button
        >
      </div>
      <div class="setting-row">
        <span class="setting-label"
          ><span>{t('notifications')}</span><small>{t('notificationsHint')}</small></span
        >
        {@render toggle(client.preferences.notifications, t('notifications'), (notifications) =>
          preference({ notifications })
        )}
      </div>
      <div class="setting-row">
        <span class="setting-label"><span>{t('login')}</span><small>{t('loginHint')}</small></span>
        {@render toggle(client.preferences.launchAtLogin, t('login'), (launchAtLogin) =>
          preference({ launchAtLogin })
        )}
      </div>
    </div>{/if}
</div>
