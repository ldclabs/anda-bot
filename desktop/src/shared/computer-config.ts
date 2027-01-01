import { isMap, parseDocument } from 'yaml'

/** Reads `computer_use.enabled` from a `config.yaml` string. */
export function readComputerUseEnabled(source: string): boolean {
  const doc = parseDocument(source)
  if (doc.errors.length || !isMap(doc.contents)) return false
  return doc.getIn(['computer_use', 'enabled']) === true
}

/**
 * Patches only `computer_use.enabled` in `config.yaml`, preserving all comments,
 * model providers, channels, and other settings.
 */
export function setComputerUseEnabled(source: string, enabled: boolean): string {
  const doc = parseDocument(source)
  if (doc.errors.length || !isMap(doc.contents)) {
    throw new Error('Configuration contains invalid YAML.')
  }
  const existing = doc.get('computer_use', true)
  if (existing === undefined || existing === null) {
    doc.set('computer_use', doc.createNode({ enabled }))
  } else if (isMap(existing)) {
    doc.setIn(['computer_use', 'enabled'], enabled)
  } else {
    throw new Error('Configuration has an invalid computer_use section.')
  }
  return doc.toString()
}
