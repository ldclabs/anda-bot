import { normalizeUiLanguage, setNativeMessages } from '$lib/i18n'

const loaders = {
  en: () => import('../../../chrome-extension/public/_locales/en/messages.json'),
  zh_CN: () => import('../../../chrome-extension/public/_locales/zh_CN/messages.json'),
  fr: () => import('../../../chrome-extension/public/_locales/fr/messages.json'),
  es: () => import('../../../chrome-extension/public/_locales/es/messages.json'),
  ru: () => import('../../../chrome-extension/public/_locales/ru/messages.json'),
  ar: () => import('../../../chrome-extension/public/_locales/ar/messages.json')
} as const

/** Loads the messages of the shared chat components, in English for a language without any. */
export async function loadMessages(tag: string): Promise<void> {
  const language = normalizeUiLanguage(tag) || 'en'
  setNativeMessages(language, (await loaders[language]()).default)
}
