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

  async function checkComputerPermissions() {
    computerChecking = true
    try {
      computerDoctor = (await window.anda.computer({ action: 'doctor' })) as ComputerDoctorReport
    } catch (error) {
      client.fail(error)
    } finally {
      computerChecking = false
    }
  }

  async function openComputerPrivacy(kind: 'accessibility' | 'screen_recording') {
    try {
      await window.anda.computer({ action: 'open_privacy_settings', kind })
    } catch (error) {
      client.fail(error)
    }
  }

  async function stopComputerTask() {
    try {
      await window.anda.computer({ action: 'stop' })
    } catch (error) {
      client.fail(error)
    }
  }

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
          ><span>{t('islandVoiceShortcut')}</span><small>{t('islandVoiceShortcutHint')}</small></span
        >
        {@render toggle(
          client.preferences.islandVoiceShortcut,
          t('islandVoiceShortcut'),
          (islandVoiceShortcut) => preference({ islandVoiceShortcut })
        )}
      </div>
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
      <div class="settings-buttons">
        <button disabled={computerChecking} onclick={() => void checkComputerPermissions()}
          >{t('computerCheckPermissions')}</button
        ><button onclick={() => void openComputerPrivacy('accessibility')}
          >{t('computerAccessibility')}</button
        ><button onclick={() => void openComputerPrivacy('screen_recording')}
          >{t('computerScreenRecording')}</button
        ><button class="danger" onclick={() => void stopComputerTask()}
          >{t('computerStopNow')}</button
        >
      </div>
      {#if computerDoctor}<dl>
          <dt>{t('computerAccessibility')}</dt>
          <dd>{computerDoctor.accessibilityGranted === true ? 'OK' : computerDoctor.accessibilityGranted === false ? 'Not granted' : 'N/A'}</dd>
          <dt>{t('computerScreenRecording')}</dt>
          <dd>{computerDoctor.screenRecordingGranted === true ? 'OK' : computerDoctor.screenRecordingGranted === false ? 'Not granted' : 'N/A'}</dd>
        </dl>{/if}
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
