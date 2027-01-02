export const skillsRevisionStorageKey = 'skillsRevision'
const promptSkillsCacheMs = 60_000

import { apiResult, apiResultList, type DaemonApi } from './daemon'
import type {
  ManagedSkill,
  ManagedSkillDetail,
  PromptSkill,
  SkillFileContent,
  SkillSourceInfo,
  SkillValidationResult
} from './types'

/**
 * The skill library, as the side panel and the dashboard use it.
 *
 * Read verbs answer with an empty list when no token is configured, so a view
 * can render before the daemon connects. Every verb that mutates the library
 * (`clone`, `setEnabled`, `deletePersonal`, `reload`) fires `skills-changed` on
 * completion, so open views refresh without polling.
 */
export class SkillsApi extends EventTarget {
  #daemon: DaemonApi
  #promptSkillsCache: PromptSkill[] = []
  #promptSkillsLoadedAt = 0
  #promptSkillsPending: Promise<PromptSkill[]> | null = null

  constructor(
    daemon: DaemonApi,
    private onChanged?: () => void
  ) {
    super()
    this.#daemon = daemon
  }

  /** Last fetched prompt skills (empty before first successful load). */
  get cachedPrompts(): PromptSkill[] {
    return this.#promptSkillsCache
  }

  /** Skills offered as `/name` and `$name` completions in the composer, sorted by name. */
  async listPrompts(): Promise<PromptSkill[]> {
    if (!this.#daemon.authorized) {
      return []
    }
    const skills = normalizePromptSkills(
      await apiResultList<PromptSkill>(this.#daemon, 'anda_bot_api', { type: 'ListSkills' })
    )
    this.#promptSkillsCache = skills
    this.#promptSkillsLoadedAt = Date.now()
    this.dispatchEvent(new Event('prompts-updated'))
    return skills
  }

  /** Returns cached prompt skills when fresh, deduplicating concurrent fetches. */
  async ensurePromptsLoaded(force = false): Promise<PromptSkill[]> {
    if (!this.#daemon.authorized) {
      return []
    }
    if (
      !force &&
      this.#promptSkillsLoadedAt > 0 &&
      Date.now() - this.#promptSkillsLoadedAt < promptSkillsCacheMs
    ) {
      return this.#promptSkillsCache
    }
    if (this.#promptSkillsPending) {
      return this.#promptSkillsPending
    }
    const pending = this.listPrompts().finally(() => {
      if (this.#promptSkillsPending === pending) {
        this.#promptSkillsPending = null
      }
    })
    this.#promptSkillsPending = pending
    return pending
  }

  /** The directories skills are loaded from, with their diagnostics. */
  async listSources(): Promise<SkillSourceInfo[]> {
    if (!this.#daemon.authorized) {
      return []
    }
    return apiResultList<SkillSourceInfo>(this.#daemon, 'skills_api', {
      type: 'ListSkillSources'
    })
  }

  async list(includeInactive = true): Promise<ManagedSkill[]> {
    if (!this.#daemon.authorized) {
      return []
    }
    return apiResultList<ManagedSkill>(this.#daemon, 'skills_api', {
      type: 'ListSkills',
      include_inactive: includeInactive
    })
  }

  async get(id: string): Promise<ManagedSkillDetail> {
    return apiResult<ManagedSkillDetail>(this.#daemon, 'skills_api', { type: 'GetSkill', id })
  }

  async getFile(id: string, path: string): Promise<SkillFileContent> {
    return apiResult<SkillFileContent>(this.#daemon, 'skills_api', {
      type: 'GetSkillFile',
      id,
      path
    })
  }

  /** Copies a bundled or shared skill into the personal library. */
  async clone(id: string, newName?: string): Promise<ManagedSkillDetail> {
    const detail = await apiResult<ManagedSkillDetail>(this.#daemon, 'skills_api', {
      type: 'CloneSkill',
      id,
      new_name: newName || null
    })
    this.#emitChanged()
    return detail
  }

  async setEnabled(id: string, enabled: boolean): Promise<ManagedSkill[]> {
    const skills = await apiResultList<ManagedSkill>(this.#daemon, 'skills_api', {
      type: 'SetSkillEnabled',
      id,
      enabled
    })
    this.#emitChanged()
    return skills
  }

  async deletePersonal(id: string): Promise<void> {
    await apiResult<{ deleted: boolean }>(this.#daemon, 'skills_api', {
      type: 'DeletePersonalSkill',
      id
    })
    this.#emitChanged()
  }

  /** Checks skill source without installing it; never throws on invalid input. */
  async validate(content: string): Promise<SkillValidationResult> {
    return apiResult<SkillValidationResult>(this.#daemon, 'skills_api', {
      type: 'ValidateSkill',
      content
    })
  }

  /** Rescans every source directory and returns the reloaded library. */
  async reload(): Promise<ManagedSkill[]> {
    const skills = await apiResultList<ManagedSkill>(this.#daemon, 'skills_api', {
      type: 'ReloadSkills'
    })
    this.#emitChanged()
    return skills
  }

  notifyChanged(): void {
    this.#promptSkillsLoadedAt = 0
    this.dispatchEvent(new Event('skills-changed'))
  }

  #emitChanged(): void {
    this.notifyChanged()
    this.onChanged?.()
  }
}

/** Drops unnamed skills, trims the rest, and sorts them for stable completion. */
export function normalizePromptSkills(skills: PromptSkill[] | undefined): PromptSkill[] {
  return (skills || [])
    .filter((skill) => typeof skill?.name === 'string' && Boolean(skill.name.trim()))
    .map((skill) => ({
      ...(typeof skill.id === 'string' && skill.id.trim() ? { id: skill.id.trim() } : {}),
      name: skill.name.trim(),
      description: skill.description?.trim() || undefined,
      ...(skill.execution === 'inline' || skill.execution === 'subagent'
        ? { execution: skill.execution }
        : {})
    }))
    .sort((left, right) => left.name.localeCompare(right.name))
}
