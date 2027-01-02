<script lang="ts">
  const workspaceLoaders = {
    brain: () => import('$lib/anda/memory/MemoryWorkspace.svelte'),
    bookmarks: () => import('$lib/anda/dashboard/BookmarksWorkspace.svelte'),
    skills: () => import('$lib/anda/dashboard/SkillsWorkspace.svelte'),
    mcp: () => import('$lib/anda/dashboard/McpWorkspace.svelte')
  }
  import { andaClient } from '$lib/anda/client/side-panel.svelte'
  import { provideAndaClient } from '$lib/anda/client/context'
  provideAndaClient(andaClient)
  import ChatSettings from '$lib/anda/ChatSettings.svelte'
  import DropdownMenu from '$lib/anda/DropdownMenu.svelte'
  import { appearanceThemeItems, applyAppearanceTheme } from '$lib/anda/theme'
  import { buttonClass } from '$lib/anda/ui'
  import { getMessage } from '$lib/i18n'
  import { connectionKey } from '$lib/service-worker/settings'
  import { cn } from '$lib/utils'
  import {
    Bookmark,
    BrainCircuit,
    Database,
    PanelLeftClose,
    PanelLeftOpen,
    Plug,
    RefreshCw,
    Settings,
    WandSparkles
  } from '@lucide/svelte'
  import { onMount } from 'svelte'

  type WorkspaceId = 'brain' | 'bookmarks' | 'skills' | 'mcp' | 'config'
  const dashboardNavCollapsedStorageKey = 'andaDashboardNavCollapsed'

  interface Workspace {
    id: WorkspaceId
    label: string
    detail: string
    icon: typeof BrainCircuit
  }

  const workspaces: Workspace[] = [
    {
      id: 'brain',
      label: getMessage('memoryTitle'),
      detail: getMessage('dashboardBrainDetail'),
      icon: BrainCircuit
    },
    {
      id: 'bookmarks',
      label: getMessage('bookmarks'),
      detail: getMessage('dashboardBookmarksDetail'),
      icon: Bookmark
    },
    {
      id: 'skills',
      label: getMessage('skills'),
      detail: getMessage('dashboardSkillsDetail'),
      icon: WandSparkles
    },
    {
      id: 'mcp',
      label: getMessage('mcpTitle'),
      detail: getMessage('dashboardMcpDetail'),
      icon: Plug
    },
    {
      id: 'config',
      label: getMessage('dashboardConfigTitle'),
      detail: getMessage('dashboardConfigDetail'),
      icon: Settings
    }
  ]

  const initialRoute = routeFromHash()
  let activeWorkspace = $state<WorkspaceId>(initialRoute.workspace)
  let requestedSkill = $state<string | null>(initialRoute.skill)
  let navCollapsed = $state(loadNavCollapsed())
  let initialized = $state(false)
  let settingsOpen = $state(false)
  let setupGuideOpen = $state(false)
  let configDirty = $state(false)
  const connection = $derived(connectionKey(andaClient.settings))
  $effect(() => {
    // A different account starts with its own editor.
    void connection
    configDirty = false
  })
  const workspaceItems = workspaces.map(({ id, label }) => ({ value: id, label }))

  const active = $derived(
    workspaces.find((workspace) => workspace.id === activeWorkspace) || workspaces[0]
  )
  const connectionLabel = $derived(
    andaClient.settings.token
      ? `${andaClient.settings.baseUrl.replace(/^https?:\/\//, '')}`
      : getMessage('dashboardNoConnection')
  )
  $effect(() => applyAppearanceTheme(andaClient.settings.appearanceTheme))

  onMount(() => {
    const syncHash = () => {
      const next = routeFromHash()
      activeWorkspace = next.workspace
      requestedSkill = next.skill
    }
    window.addEventListener('hashchange', syncHash)
    andaClient
      .init({ conversations: false })
      .catch((error) => {
        andaClient.status = 'extension unavailable'
        console.error('Failed to initialize Anda dashboard client', error)
      })
      .finally(() => (initialized = true))

    return () => {
      window.removeEventListener('hashchange', syncHash)
      andaClient.destroy()
    }
  })

  function routeFromHash(): { workspace: WorkspaceId; skill: string | null } {
    const hash = window.location.hash.replace(/^#\/?/, '')
    if (hash.startsWith('skills/')) {
      const raw = hash.slice('skills/'.length).trim()
      if (raw) {
        try {
          return { workspace: 'skills', skill: decodeURIComponent(raw) }
        } catch {
          return { workspace: 'skills', skill: raw }
        }
      }
      return { workspace: 'skills', skill: null }
    }
    if (
      hash === 'bookmarks' ||
      hash === 'skills' ||
      hash === 'mcp' ||
      hash === 'config' ||
      hash === 'brain'
    ) {
      return { workspace: hash, skill: null }
    }
    return { workspace: 'brain', skill: null }
  }

  function selectWorkspace(workspace: WorkspaceId) {
    requestedSkill = null
    if (workspace !== activeWorkspace || window.location.hash !== `#${workspace}`) {
      window.location.hash = workspace
    }
  }

  function openSettings() {
    setupGuideOpen = !andaClient.settings.token
    settingsOpen = true
  }

  function loadNavCollapsed(): boolean {
    if (typeof localStorage === 'undefined') {
      return false
    }
    try {
      return localStorage.getItem(dashboardNavCollapsedStorageKey) === 'true'
    } catch {
      return false
    }
  }

  function setNavCollapsed(collapsed: boolean) {
    navCollapsed = collapsed
    try {
      localStorage.setItem(dashboardNavCollapsedStorageKey, String(collapsed))
    } catch {
      // Keep the in-memory state when storage is unavailable.
    }
  }

  function reloadPage() {
    window.location.reload()
  }
</script>

<svelte:head>
  <title>{getMessage('dashboardPageTitle')}</title>
</svelte:head>

<div
  class={cn(
    'grid h-screen w-screen overflow-hidden bg-background text-foreground transition-[grid-template-columns] duration-150 max-md:grid-cols-1',
    navCollapsed ? 'grid-cols-[4.25rem_minmax(0,1fr)]' : 'grid-cols-[13.75rem_minmax(0,1fr)]'
  )}
>
  <aside class="hidden min-h-0 flex-col border-e bg-sidebar text-sidebar-foreground md:flex">
    <div
      class={cn(
        'flex h-16 shrink-0 items-center border-b',
        navCollapsed ? 'justify-center px-2' : 'justify-between gap-2 px-3'
      )}
    >
      {#if navCollapsed}
        <button
          type="button"
          class={buttonClass('ghost', 'icon-sm')}
          title={getMessage('dashboardExpandNavigation')}
          aria-label={getMessage('dashboardExpandNavigation')}
          onclick={() => setNavCollapsed(false)}
        >
          <PanelLeftOpen class="size-4" />
        </button>
      {:else}
        <div class="flex min-w-0 items-center gap-2">
          <div class="grid size-8 shrink-0 place-items-center rounded-md border bg-background">
            <Database class="size-4" />
          </div>
          <div class="min-w-0">
            <h1 class="truncate text-sm font-bold">{getMessage('dashboardTitle')}</h1>
            <p class="truncate text-[11px] text-muted-foreground">{connectionLabel}</p>
          </div>
        </div>
        <button
          type="button"
          class={buttonClass('ghost', 'icon-sm')}
          title={getMessage('dashboardCollapseNavigation')}
          aria-label={getMessage('dashboardCollapseNavigation')}
          onclick={() => setNavCollapsed(true)}
        >
          <PanelLeftClose class="size-4" />
        </button>
      {/if}
    </div>

    <nav class={cn('grid content-start gap-1 p-2', navCollapsed && 'place-items-center')}>
      {#each workspaces as workspace}
        {@const Icon = workspace.icon}
        <a
          href={`#${workspace.id}`}
          class={cn(
            'grid min-w-0 items-center rounded-md text-start transition',
            navCollapsed
              ? 'size-10 place-items-center px-0 py-0'
              : 'grid-cols-[auto_minmax(0,1fr)] gap-2 px-2.5 py-2',
            activeWorkspace === workspace.id
              ? 'bg-background text-foreground shadow-xs'
              : 'text-muted-foreground hover:bg-background/70 hover:text-foreground'
          )}
          title={navCollapsed ? workspace.label : undefined}
          aria-label={workspace.label}
          aria-current={activeWorkspace === workspace.id ? 'page' : undefined}
        >
          <Icon class="size-4 shrink-0" />
          {#if !navCollapsed}
            <span class="grid min-w-0 gap-0.5">
              <span class="truncate text-sm font-semibold">{workspace.label}</span>
              <span class="truncate text-[10px]">{workspace.detail}</span>
            </span>
          {/if}
        </a>
      {/each}
    </nav>

    <div class={cn('mt-auto grid gap-2 border-t p-2', navCollapsed && 'place-items-center')}>
      {#if !navCollapsed}
        <label class="grid gap-1 text-[11px] font-medium text-muted-foreground">
          {getMessage('appearanceTheme')}
          <DropdownMenu
            class="h-8 text-xs"
            items={appearanceThemeItems()}
            value={andaClient.settings.appearanceTheme}
            onSelect={(theme) => void andaClient.saveAppearanceTheme(theme)}
            ariaLabel={getMessage('appearanceTheme')}
          />
        </label>
      {/if}
      <button
        type="button"
        class={buttonClass(
          'outline',
          navCollapsed ? 'icon-sm' : 'sm',
          navCollapsed ? 'bg-background' : 'w-full justify-start bg-background text-xs'
        )}
        title={getMessage('dashboardConnectionSettings')}
        aria-label={getMessage('dashboardConnectionSettings')}
        onclick={openSettings}
      >
        <Settings class="size-3.5" />
        {#if !navCollapsed}
          <span class="truncate">{getMessage('dashboardConnectionSettings')}</span>
        {/if}
      </button>
    </div>
  </aside>

  <section class="grid min-h-0 min-w-0 grid-rows-[auto_minmax(0,1fr)]">
    <header
      class="flex h-16 min-w-0 shrink-0 flex-wrap items-center justify-between gap-3 border-b bg-background px-4"
    >
      <div class="hidden min-w-0 items-center gap-3 md:flex">
        <div class="grid size-9 shrink-0 place-items-center rounded-md border bg-card">
          <active.icon class="size-4" />
        </div>
        <div class="min-w-0">
          <h2 class="truncate text-base font-semibold">{active.label}</h2>
          <p class="truncate text-xs text-muted-foreground">{active.detail}</p>
        </div>
      </div>
      <div class="min-w-0 flex-1 md:hidden">
        <DropdownMenu
          items={workspaceItems}
          value={activeWorkspace}
          onSelect={selectWorkspace}
          ariaLabel={getMessage('dashboardTitle')}
        />
      </div>
      <div class="flex shrink-0 items-center gap-2">
        <button
          type="button"
          class={buttonClass('ghost', 'icon-sm', 'md:hidden')}
          aria-label={getMessage('dashboardConnectionSettings')}
          title={getMessage('dashboardConnectionSettings')}
          onclick={openSettings}
        >
          <Settings class="size-4" />
        </button>
        <button type="button" class={buttonClass('outline', 'sm')} onclick={reloadPage}>
          <RefreshCw class="size-3.5" />
          {getMessage('refresh')}
        </button>
      </div>
    </header>

    <main class="min-h-0 min-w-0 overflow-hidden bg-background">
      {#key connection}
        {#if !initialized}
          <p role="status" class="p-4 text-sm text-muted-foreground">{getMessage('loading')}</p>
        {:else if !andaClient.settings.token}
          <div
            class="grid h-full place-content-center justify-items-center gap-3 overflow-y-auto px-6 text-center"
          >
            <Plug class="size-6 text-muted-foreground" />
            <h2 class="text-base font-semibold">{getMessage('dashboardNoConnection')}</h2>
            <p class="max-w-sm text-sm text-muted-foreground">
              {getMessage('connectDashboardHint')}
            </p>
            <button class={buttonClass('default', 'sm')} onclick={openSettings}
              >{getMessage('dashboardConnectionSettings')}</button
            >
          </div>
        {:else}
          {#if activeWorkspace === 'config' || configDirty}
            <div class="h-full" hidden={activeWorkspace !== 'config'}>
              {#await import('./ConfigApp.svelte')}
                <p role="status" class="p-4 text-sm text-muted-foreground">
                  {getMessage('loading')}
                </p>
              {:then module}
                <module.default bind:dirty={configDirty} />
              {:catch error}
                <p role="alert" class="p-4 text-sm text-destructive">{String(error)}</p>
              {/await}
            </div>
          {/if}
          {#if activeWorkspace === 'skills'}
            {#await workspaceLoaders.skills()}
              <p class="p-4 text-sm text-muted-foreground">{getMessage('loading')}</p>
            {:then module}
              <module.default initialSkill={requestedSkill} />
            {:catch error}
              <p role="alert" class="p-4 text-sm text-destructive">{String(error)}</p>
            {/await}
          {:else if activeWorkspace !== 'config'}
            {#await workspaceLoaders[activeWorkspace]()}
              <p class="p-4 text-sm text-muted-foreground">{getMessage('loading')}</p>
            {:then module}
              <module.default />
            {:catch error}
              <p role="alert" class="p-4 text-sm text-destructive">{String(error)}</p>
            {/await}
          {/if}
        {/if}
      {/key}
    </main>
  </section>
</div>

{#if settingsOpen}<ChatSettings dashboard bind:open={settingsOpen} bind:setupGuideOpen />{/if}
