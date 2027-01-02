import type { UpdateOperation } from '../shared/contract'
import sharedKeys from '../shared/locales/shared-keys.json'
import enDesktop from '../shared/locales/en.json'
import zhDesktop from '../shared/locales/zh_CN.json'
import frDesktop from '../shared/locales/fr.json'
import esDesktop from '../shared/locales/es.json'
import ruDesktop from '../shared/locales/ru.json'
import arDesktop from '../shared/locales/ar.json'
import enExt from '../../../chrome-extension/public/_locales/en/messages.json'
import zhExt from '../../../chrome-extension/public/_locales/zh_CN/messages.json'
import frExt from '../../../chrome-extension/public/_locales/fr/messages.json'
import esExt from '../../../chrome-extension/public/_locales/es/messages.json'
import ruExt from '../../../chrome-extension/public/_locales/ru/messages.json'
import arExt from '../../../chrome-extension/public/_locales/ar/messages.json'

type SharedKey = keyof typeof sharedKeys
export type Label = keyof typeof enDesktop.desktop | SharedKey

export const updateOperationLabels: Record<UpdateOperation, { title: Label; progress: Label }> = {
  check: { title: 'update', progress: 'checkingUpdates' },
  download: { title: 'downloadUpdate', progress: 'downloadingUpdate' },
  install: { title: 'restartToUpdate', progress: 'installingUpdate' }
}

function mergeLocale(
  desktop: Record<string, string>,
  ext: Record<string, { message: string }>
): Record<Label, string> {
  const merged: Record<string, string> = { ...desktop }
  for (const [desktopKey, extKey] of Object.entries(sharedKeys)) {
    merged[desktopKey] = ext[extKey]?.message ?? ''
  }
  return merged as Record<Label, string>
}

export const desktopMessages: Record<string, Record<Label, string>> = {
  en: mergeLocale(enDesktop.desktop, enExt),
  zh_CN: mergeLocale(zhDesktop.desktop, zhExt),
  fr: mergeLocale(frDesktop.desktop, frExt),
  es: mergeLocale(esDesktop.desktop, esExt),
  ru: mergeLocale(ruDesktop.desktop, ruExt),
  ar: mergeLocale(arDesktop.desktop, arExt)
}

export function label(language: string, key: Label): string {
  const tag = language.toLowerCase().startsWith('zh') ? 'zh_CN' : language.replace('-', '_')
  const messages =
    desktopMessages[tag] || desktopMessages[tag.split('_')[0]!] || desktopMessages.en!
  return messages[key]
}
