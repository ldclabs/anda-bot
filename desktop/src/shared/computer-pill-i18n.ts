import type { LeaseScope, ModalityGrant } from './app-protocol'
import type { ComputerPillDock } from './computer'
import enLocale from './locales/en.json'
import zhLocale from './locales/zh_CN.json'
import frLocale from './locales/fr.json'
import esLocale from './locales/es.json'
import ruLocale from './locales/ru.json'
import arLocale from './locales/ar.json'

export type ComputerPillLocale = 'en' | 'zh' | 'fr' | 'es' | 'ru' | 'ar'

export interface ComputerPillCopy {
  locale: ComputerPillLocale
  langTag: string
  dir: 'ltr' | 'rtl'
  running: string
  thinking: string
  working: string
  waitingApproval: string
  idleReady: string
  selectWindowTitle: string
  selectMultiple: string
  addWindow: string
  moreWindows: string
  scope: Record<LeaseScope, string>
  modality: Record<ModalityGrant, string>
  models: string
  connectingTo: (app: string) => string
  operatingApp: (app: string) => string
  observingLabel: string
  observingApp: (app: string) => string
  executingStep: string
  confirmTitle: string
  confirmExpired: string
  handoffTitle: string
  handoffSubtitle: (app: string) => string
  taskEndedTitle: string
  openAnda: string
  stop: string
  expand: string
  deny: string
  denyAndStop: string
  approveOnce: string
  approve: string
  alwaysAllow: string
  allow: string
  sessionsCount: (count: number) => string
  pendingCount: (count: number) => string
  answerInChat: string
  noActiveSessions: string
  expandDrawer: string
  collapseDrawer: string
  pinDrawer: string
  unpinDrawer: string
  snapToNotch: string
  detachToPill: string
  snappedToNotch: string
  detachedToPill: string
  refresh: string
  settings: string
  stopSession: string
  openSession: string
  voiceStart: string
  voiceStop: string
  voiceCancel: string
  voiceListening: string
  voiceProcessing: string
  voiceSpeaking: string
  voiceHandsFree: string
  voiceConfigure: string
  voiceUnavailable: string
  voiceFailed: string
  voiceOffline: string
  voiceShortcutTaken: (key: string) => string
  dragHandle: string
  movedLeft: string
  movedRight: string
  movedUp: string
  movedDown: string
  docked: Record<ComputerPillDock, string>
}

type RawPill = typeof enLocale.pill

function buildCopy(locale: ComputerPillLocale, langTag: string, raw: RawPill): ComputerPillCopy {
  const {
    connectingTo,
    operatingApp,
    observingApp,
    handoffSubtitle,
    sessionOne,
    sessionMany,
    pendingOne,
    pendingMany,
    voiceShortcutTaken,
    ...rest
  } = raw
  return {
    ...rest,
    locale,
    langTag,
    dir: locale === 'ar' ? 'rtl' : 'ltr',
    connectingTo: (app) => connectingTo.replace('{app}', app),
    operatingApp: (app) => operatingApp.replace('{app}', app),
    observingApp: (app) => observingApp.replace('{app}', app),
    handoffSubtitle: (app) => handoffSubtitle.replace('{app}', app),
    sessionsCount: (n) => (n === 1 ? sessionOne : sessionMany.replace('{n}', String(n))),
    pendingCount: (n) => (n === 1 ? pendingOne : pendingMany.replace('{n}', String(n))),
    voiceShortcutTaken: (key) => voiceShortcutTaken.replace('{key}', key)
  }
}

const COPY: Record<ComputerPillLocale, ComputerPillCopy> = {
  en: buildCopy('en', 'en', enLocale.pill),
  zh: buildCopy('zh', 'zh-Hans', zhLocale.pill),
  fr: buildCopy('fr', 'fr', frLocale.pill),
  es: buildCopy('es', 'es', esLocale.pill),
  ru: buildCopy('ru', 'ru', ruLocale.pill),
  ar: buildCopy('ar', 'ar', arLocale.pill)
}

export function computerPillLocale(language: string | undefined): ComputerPillLocale {
  const base = (language || 'en').toLowerCase().split(/[-_]/)[0]
  if (base === 'zh' || base === 'fr' || base === 'es' || base === 'ru' || base === 'ar') {
    return base
  }
  return 'en'
}

export function computerPillCopy(language: string | undefined): ComputerPillCopy {
  return COPY[computerPillLocale(language)]
}
