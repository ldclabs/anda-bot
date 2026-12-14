<script lang="ts">
  /**
   * The Files panel: the workspace as a tree to browse or filter, the chat's
   * attachments, and a preview of the one picked. Files the transcript links
   * to open here too. Side by side the preview leads and the list follows; in
   * a narrow pane one shows at a time, and the tree button switches them.
   */
  import { tick, untrack } from 'svelte'
  import { SvelteMap, SvelteSet } from 'svelte/reactivity'
  import { DropdownMenu } from 'bits-ui'
  import {
    ChevronRight,
    ChevronsDownUp,
    Ellipsis,
    FolderOpen,
    ListTree,
    Paperclip,
    RefreshCw,
    Search,
    X
  } from '@lucide/svelte'
  import { base64ToBytes } from '$lib/utils/base64'
  import { formatFileSize } from '$lib/utils/format'
  import type { ChatAttachment, Resource } from '$lib/anda/client/types'
  import type { FileRequest } from '../shared/panels'
  import type {
    WorkspaceEntry,
    WorkspaceFileList,
    WorkspaceFilePreview,
    WorkspaceListing
  } from '../shared/workbench'
  import type { PanelHost } from './panel-host'
  import type { Label } from './labels'
  import { tip } from './tooltip'

  let {
    client,
    t,
    resources,
    fileRequest
  }: {
    client: PanelHost
    t: (key: Label) => string
    resources: ChatAttachment[]
    fileRequest: FileRequest | null
  } = $props()

  const MATCH_LIMIT = 300
  const message = (error: unknown) => (error instanceof Error ? error.message : String(error))

  // The workspace tree, one folder listing at a time; `''` is the workspace.
  const folders = new SvelteMap<string, WorkspaceListing | { error: string }>()
  const expanded = new SvelteSet<string>()
  let listShown = $state(true)
  let query = $state('')
  let allFiles = $state<WorkspaceFileList | { error: string } | null>(null)
  let loadingFiles = false

  type Row =
    | { kind: 'entry'; entry: WorkspaceEntry; depth: number }
    | { kind: 'note'; key: string; text: string; depth: number; error?: boolean }
  const rows = $derived.by(() => {
    const out: Row[] = []
    const walk = (path: string, depth: number) => {
      const listing = folders.get(path)
      if (!listing) {
        if (depth) out.push({ kind: 'note', key: `${path}:loading`, text: '…', depth })
        return
      }
      if ('error' in listing) {
        out.push({ kind: 'note', key: `${path}:error`, text: listing.error, depth, error: true })
        return
      }
      for (const entry of listing.entries) {
        out.push({ kind: 'entry', entry, depth })
        if (entry.dir && expanded.has(entry.path)) walk(entry.path, depth + 1)
      }
      if (listing.truncated)
        out.push({ kind: 'note', key: `${path}:more`, text: t('listTruncated'), depth })
    }
    walk('', 0)
    return out
  })
  const needle = $derived(query.trim().toLowerCase())
  // Names that match come before paths that only match in a folder's name.
  const matches = $derived.by(() => {
    if (!needle || !allFiles || 'error' in allFiles) return []
    const name = (path: string) => path.slice(path.lastIndexOf('/') + 1).toLowerCase()
    return allFiles.files
      .filter((path) => path.toLowerCase().includes(needle))
      .sort(
        (a, b) =>
          Number(!name(a).includes(needle)) - Number(!name(b).includes(needle)) ||
          a.length - b.length ||
          a.localeCompare(b)
      )
      .slice(0, MATCH_LIMIT)
  })

  async function load(path: string) {
    const workspace = client.workspace
    if (!workspace) return
    try {
      const listing = await window.anda.workspaceFile<WorkspaceListing>({
        action: 'list',
        workspace,
        path
      })
      if (workspace === client.workspace) folders.set(path, listing)
    } catch (error) {
      if (workspace === client.workspace) folders.set(path, { error: message(error) })
    }
  }
  async function loadFiles() {
    const workspace = client.workspace
    if (!workspace || loadingFiles) return
    loadingFiles = true
    try {
      const list = await window.anda.workspaceFile<WorkspaceFileList>({
        action: 'files',
        workspace
      })
      if (workspace === client.workspace) allFiles = list
    } catch (error) {
      if (workspace === client.workspace) allFiles = { error: message(error) }
    } finally {
      loadingFiles = false
    }
  }
  function toggleFolder(path: string) {
    if (expanded.has(path)) expanded.delete(path)
    else {
      expanded.add(path)
      if (!folders.has(path)) void load(path)
    }
  }
  function refresh() {
    const open = ['', ...expanded]
    folders.clear()
    for (const path of open) void load(path)
    allFiles = null
    if (needle) void loadFiles()
  }
  // Another workspace: a fresh tree.
  $effect(() => {
    const workspace = client.workspace
    untrack(() => {
      folders.clear()
      expanded.clear()
      allFiles = null
      query = ''
      if (workspace) void load('')
    })
  })
  $effect(() => {
    if (needle && !allFiles) untrack(() => void loadFiles())
  })

  // What the preview shows: a workspace file, or one of the chat's attachments.
  let selectedResource = $state<Resource | null>(null)
  let selectedIndex = $state(-1)
  let previewText = $state('')
  let previewUrl = $state('')
  let previewError = $state('')
  let generation = 0
  let file = $state<{
    path: string
    line?: number
    preview?: WorkspaceFilePreview
    error?: string
  } | null>(null)
  let fileLines = $state<HTMLElement | null>(null)
  const lines = $derived(file?.preview?.text.split('\n') || [])
  const detail = $derived(Boolean(file || selectedResource))
  let width = $state(0)
  const compact = $derived(width > 0 && width < 520)
  const listVisible = $derived(!detail || listShown)
  // Side by side the preview's room stays while nothing is picked, so the tree keeps its place.
  const detailVisible = $derived(
    detail ? !compact || !listShown : !compact && Boolean(client.workspace)
  )
  /** Something was picked: a narrow pane turns to its preview. */
  function showDetail() {
    if (compact) listShown = false
  }

  function clearPreview() {
    generation++
    selectedResource = null
    selectedIndex = -1
    previewText = ''
    previewError = ''
    if (previewUrl) URL.revokeObjectURL(previewUrl)
    previewUrl = ''
  }
  function closeDetail() {
    clearPreview()
    file = null
  }
  $effect(() => {
    void client.activeSource
    untrack(closeDetail)
  })
  $effect(() => () => {
    if (previewUrl) URL.revokeObjectURL(previewUrl)
  })

  async function showResource(attachment: ChatAttachment, index: number) {
    closeDetail()
    showDetail()
    const current = generation
    selectedIndex = index
    selectedResource = attachment.resource
    try {
      const resource = await client.loadResource(attachment.resource)
      if (current !== generation) return
      if (resource) selectedResource = resource
      if (!resource?.blob) {
        previewError = t('noDownload')
        return
      }
      const bytes = base64ToBytes(resource.blob)
      const mime = resource.mime_type || 'application/octet-stream'
      if (mime.startsWith('image/') || mime === 'application/pdf' || mime.startsWith('audio/'))
        previewUrl = URL.createObjectURL(new Blob([bytes], { type: mime }))
      else previewText = new TextDecoder().decode(bytes.slice(0, 512_000))
    } catch (error) {
      if (current === generation) previewError = String(error)
    }
  }

  let lastFileRequest = 0
  $effect(() => {
    const request = fileRequest
    if (!request || request.id === lastFileRequest) return
    lastFileRequest = request.id
    untrack(() => void openFile(request.path, request.line))
  })
  // A chat without a project names no workspace: Main reads its files from
  // Anda's default workspace, where the daemon ran it.
  async function openFile(path: string, line?: number) {
    clearPreview()
    showDetail()
    const current = generation
    file = { path, line }
    try {
      const preview = await window.anda.workspaceFile<WorkspaceFilePreview>({
        action: 'read',
        workspace: client.workspace,
        path
      })
      if (current !== generation) return
      file = { path: preview.path, line, preview }
      await tick()
      fileLines?.querySelector('.file-line.target')?.scrollIntoView({ block: 'center' })
    } catch (error) {
      if (current === generation) file = { ...file, error: message(error) }
    }
  }
  async function reveal(path?: string) {
    try {
      await window.anda.workspaceFile({ action: 'reveal', workspace: client.workspace, path })
    } catch (error) {
      client.fail(error)
    }
  }
  const depthStyle = (depth: number) => `${8 + depth * 14}px`
</script>

<div class="files-panel" bind:clientWidth={width}>
  {#if client.workspace}<div class="panel-toolbar">
      <button
        class="icon-button"
        aria-label={t('collapseFolders')}
        use:tip={t('collapseFolders')}
        disabled={!expanded.size}
        onclick={() => expanded.clear()}
      >
        <ChevronsDownUp size={15} />
      </button><button
        class="icon-button"
        class:pressed={listVisible}
        aria-label={t('fileTree')}
        aria-pressed={listVisible}
        use:tip={t('fileTree')}
        disabled={!detail}
        onclick={() => (listShown = !listShown)}
      >
        <ListTree size={15} />
      </button>
      <DropdownMenu.Root>
        <DropdownMenu.Trigger>
          {#snippet child({ props })}
            <button
              {...props}
              class="icon-button"
              aria-label={t('moreActions')}
              use:tip={t('moreActions')}
            >
              <Ellipsis size={15} />
            </button>
          {/snippet}
        </DropdownMenu.Trigger>
        <DropdownMenu.Portal>
          <DropdownMenu.Content
            class="panel-layout-menu"
            data-slot="dropdown-menu-content"
            align="end"
            sideOffset={6}
          >
            <DropdownMenu.Item class="panel-layout-command" onSelect={refresh}>
              <RefreshCw size={15} />{t('refresh')}
            </DropdownMenu.Item>
            <DropdownMenu.Item class="panel-layout-command" onSelect={() => void reveal()}>
              <FolderOpen size={15} />{t('revealWorkspace')}
            </DropdownMenu.Item>
          </DropdownMenu.Content>
        </DropdownMenu.Portal>
      </DropdownMenu.Root>
    </div>{/if}
  <div class="files-body" class:split={detailVisible && listVisible}>
    <section
      class="files-detail"
      hidden={!detailVisible}
      aria-label={file?.path ?? selectedResource?.name ?? t('files')}
    >
      {#if file}<div class="file-preview-header">
          <code title={file.path}>{file.path}</code>
          {#if file.preview}<small>
              {formatFileSize(file.preview.size)}{file.preview.truncated
                ? ` · ${t('previewTruncated')}`
                : ''}
            </small>{/if}
          <button
            class="icon-button"
            aria-label={t('revealFile')}
            use:tip={t('revealFile')}
            onclick={() => void reveal(file?.path)}
          >
            <FolderOpen size={15} />
          </button><button
            class="icon-button"
            aria-label={t('close')}
            use:tip={t('close')}
            onclick={closeDetail}
          >
            <X size={15} />
          </button>
        </div>
        <div class="files-detail-body">
          {#if file.error}<p class="workbench-error" role="alert">{file.error}</p>
          {:else if file.preview?.binary}<p class="workbench-empty">{t('binaryFile')}</p>
          {:else if file.preview}<pre
              class="file-lines"
              bind:this={fileLines}>{#each lines as text, index (index)}<span
                  class="file-line"
                  class:target={index + 1 === file.line}
                  data-line={index + 1}>{text}{'\n'}</span
                >{/each}</pre>
          {:else}<p class="workbench-empty">{t('loading')}</p>{/if}
        </div>
      {:else if selectedResource}<div class="file-preview-header">
          <code title={selectedResource.name}>{selectedResource.name}</code>
          <button
            class="icon-button"
            aria-label={t('close')}
            use:tip={t('close')}
            onclick={closeDetail}
          >
            <X size={15} />
          </button>
        </div>
        <div class="files-detail-body resource-preview">
          {#if previewError}<p>
              {previewError}
            </p>{:else if previewUrl && selectedResource.mime_type?.startsWith('image/')}<img
              src={previewUrl}
              alt={selectedResource.name}
            />{:else if previewUrl && selectedResource.mime_type === 'application/pdf'}<iframe
              title={selectedResource.name}
              src={previewUrl}
            ></iframe>{:else if previewUrl}<audio controls src={previewUrl}
            ></audio>{:else}<pre>{previewText}</pre>{/if}
        </div>
      {/if}
    </section>
    <section class="files-list" hidden={!listVisible} aria-label={t('fileTree')}>
      {#if client.workspace}<label class="files-filter">
          <Search size={14} /><input
            type="search"
            aria-label={t('filterFiles')}
            placeholder={t('filterFiles')}
            bind:value={query}
            onkeydown={(event) => {
              if (event.key === 'Escape' && query) {
                event.stopPropagation()
                query = ''
              }
            }}
          />
        </label>{/if}
      <div class="files-scroll">
        {#if resources.length && !needle}<p class="workbench-section">{t('chatFiles')}</p>
          <div class="resource-list">
            {#each resources as resource, index}<button
                class:selected={selectedIndex === index}
                onclick={() => void showResource(resource, index)}
              >
                <Paperclip size={14} /><span>{resource.name}</span>
              </button>{/each}
          </div>
          {#if client.workspace}<p class="workbench-section">{t('fileTree')}</p>{/if}
        {/if}
        {#if !client.workspace}{#if !resources.length}<div class="resource-empty">
              <Paperclip size={25} />
              <p>{t('noResources')}</p>
            </div>{/if}
        {:else if needle}<div class="file-tree">
            {#if !allFiles}<p class="workbench-empty">{t('loading')}</p>
            {:else if 'error' in allFiles}<p class="workbench-error" role="alert">
                {allFiles.error}
              </p>
            {:else if !matches.length}<p class="workbench-empty">{t('noMatchingFiles')}</p>
            {:else}{#each matches as path (path)}<button
                  class="tree-row match"
                  class:selected={file?.path === path}
                  title={path}
                  onclick={() => void openFile(path)}
                >
                  <span class="tree-name">
                    {path.slice(path.lastIndexOf('/') + 1)}
                  </span>{#if path.includes('/')}<small>
                      {path.slice(0, path.lastIndexOf('/'))}
                    </small>{/if}
                </button>{/each}{/if}
          </div>
        {:else}<div class="file-tree" role="tree" aria-label={t('fileTree')}>
            {#each rows as row (row.kind === 'entry' ? row.entry.path : row.key)}
              {#if row.kind === 'entry'}{@const entry = row.entry}<button
                  class="tree-row"
                  class:ignored={entry.ignored}
                  class:selected={!entry.dir && file?.path === entry.path}
                  role="treeitem"
                  aria-selected={!entry.dir && file?.path === entry.path}
                  aria-expanded={entry.dir ? expanded.has(entry.path) : undefined}
                  title={entry.path}
                  style:padding-inline-start={depthStyle(row.depth)}
                  onclick={() => (entry.dir ? toggleFolder(entry.path) : void openFile(entry.path))}
                >
                  <span class="tree-chevron" class:open={expanded.has(entry.path)}>
                    {#if entry.dir}<ChevronRight size={13} />{/if}
                  </span><span class="tree-name">{entry.name}</span>
                </button>{:else}<p
                  class="tree-note"
                  class:workbench-error={row.error}
                  style:padding-inline-start={depthStyle(row.depth + 1)}
                >
                  {row.text}
                </p>{/if}
            {/each}
          </div>{/if}
      </div>
    </section>
  </div>
</div>
