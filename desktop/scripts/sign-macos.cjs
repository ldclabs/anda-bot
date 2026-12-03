const { resolve } = require('node:path')
const { sign } = require('@electron/osx-sign')
const { releaseRequirement, verifySignature } = require('../../scripts/macos-signing.cjs')

// Squirrel.Mac uses the outer app's designated requirement to validate its successor.
function optionsForRelease(options) {
  const app = resolve(options.app)
  return {
    ...options,
    optionsForFile(file, context) {
      const original = options.optionsForFile?.(file, context)
      if (resolve(file) !== app) return original
      return { ...original, requirements: '=designated => ' + releaseRequirement('app') }
    }
  }
}

module.exports = async function signMac(options) {
  await sign(optionsForRelease(options))
  verifySignature(options.app, 'app')
}
module.exports.optionsForRelease = optionsForRelease
