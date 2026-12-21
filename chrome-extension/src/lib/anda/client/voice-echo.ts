// WebRTC applies echoCancellation first. For residual speaker leakage, keep
// a short local reference to scheduled audio and run a lag-aligned multi-tap
// NLMS adaptive filter with double-talk protection so room reflections are
// cancelled without harming local barge-in speech. No microphone samples are
// retained in this reference.
const rate = 16000
const history = rate * 0.32
const taps = 32
const preTaps = 8
const nlmsStep = 0.35
const nlmsReg = 1e-3

export class VoiceEcho {
  private rendered: { at: number; data: Float32Array }[] = []
  private reference = new Float32Array(history)
  private weights = new Float32Array(taps)
  private lastLag: number | null = null
  private converged = false

  schedule(samples: Float32Array, sampleRate: number, timeMs: number) {
    const data = new Float32Array(Math.round((samples.length * rate) / sampleRate))
    for (let i = 0; i < data.length; i++) {
      const pos = (i * sampleRate) / rate
      const j = Math.floor(pos)
      data[i] = samples[j] + ((samples[j + 1] ?? samples[j]) - samples[j]) * (pos - j)
    }
    const at = Math.round((timeMs * rate) / 1000)
    // Bound history even during manual playback with no active microphone.
    this.expire(at - history - 2 * rate)
    this.rendered.push({ at, data })
  }

  private expire(start: number) {
    while (this.rendered.length && this.rendered[0].at + this.rendered[0].data.length <= start)
      this.rendered.shift()
  }

  private resetFilter() {
    this.weights.fill(0)
    this.lastLag = null
    this.converged = false
  }

  clean(frame: Float32Array, nowMs: number) {
    const start = Math.round((nowMs * rate) / 1000) - history
    this.expire(start)
    if (!this.rendered.length) {
      this.resetFilter()
      return
    }
    let energy = 0
    for (const x of frame) energy += x * x
    if (energy < 0.008 ** 2 * frame.length) return

    const ref = this.reference.fill(0)
    for (const { at, data } of this.rendered) {
      const offset = at - start
      if (offset >= history) break
      ref.set(data.subarray(Math.max(0, -offset), history - offset), Math.max(0, offset))
    }

    let best = 0
    let match = 0
    // Search with a subsample, then verify correlation at full resolution.
    for (let lag = 0; lag <= ref.length - frame.length; lag++) {
      let dot = 0
      let power = 1e-6
      for (let i = 0; i < frame.length; i += 8) {
        const y = ref[i + lag]
        dot += frame[i] * y
        power += y * y
      }
      if ((dot * dot) / power > best) {
        best = (dot * dot) / power
        match = lag
      }
    }
    let dot = 0
    let power = 1e-6
    for (let i = 0; i < frame.length; i++) {
      const y = ref[match + i]
      dot += y * frame[i]
      power += y * y
    }
    const corrRatio = (dot * dot) / (energy * power)
    const echoDominated = corrRatio >= 0.45

    let lag = match
    if (this.lastLag !== null) {
      const drift = Math.abs(match - this.lastLag)
      if (!echoDominated && this.converged) {
        lag = this.lastLag
      } else if (drift <= preTaps) {
        lag = this.lastLag
      } else if (echoDominated) {
        this.resetFilter()
        this.lastLag = match
      } else {
        return
      }
    } else if (echoDominated) {
      this.lastLag = match
    } else {
      return
    }

    if (!this.converged && echoDominated) {
      this.weights[preTaps] = Math.max(-2, Math.min(2, dot / power))
      this.converged = true
    }

    let refEnergy = 1e-6
    for (let i = 0; i < frame.length; i++) {
      const y = ref[lag + i]
      refEnergy += y * y
    }
    const adapt = echoDominated && energy <= refEnergy * 6

    const cleaned = new Float32Array(frame.length)
    const weights = new Float32Array(this.weights)
    let errEnergy = 0
    for (let i = 0; i < frame.length; i++) {
      const center = lag + i + preTaps
      let pred = 0
      let tapPower = nlmsReg
      for (let k = 0; k < taps; k++) {
        const idx = center - k
        const r = idx >= 0 && idx < ref.length ? ref[idx] : 0
        pred += weights[k] * r
        tapPower += r * r
      }
      const err = frame[i] - pred
      cleaned[i] = err
      errEnergy += err * err
      if (adapt) {
        const mu = nlmsStep / tapPower
        for (let k = 0; k < taps; k++) {
          const idx = center - k
          const r = idx >= 0 && idx < ref.length ? ref[idx] : 0
          const updated = weights[k] + mu * err * r
          weights[k] = updated < -2 ? -2 : updated > 2 ? 2 : updated
        }
      }
    }

    if (errEnergy < energy) {
      frame.set(cleaned)
      if (adapt) this.weights.set(weights)
    } else if (!adapt) {
      this.resetFilter()
    }
  }

  clear() {
    this.rendered.length = 0
    this.reference.fill(0)
    this.resetFilter()
  }
}

// The local composer and its speaker run in the same renderer.
export const voiceEcho = new VoiceEcho()
