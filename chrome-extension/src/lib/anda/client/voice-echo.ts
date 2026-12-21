// WebRTC applies echoCancellation first. For residual speaker leakage, keep
// a short local reference to scheduled audio and subtract its best matching
// delayed copy. No microphone samples are retained in this reference.
const rate = 16000
const history = rate * 0.32
export class VoiceEcho {
  private rendered: { at: number; data: Float32Array }[] = []
  private reference = new Float32Array(history)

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

  clean(frame: Float32Array, nowMs: number) {
    const start = Math.round((nowMs * rate) / 1000) - history
    this.expire(start)
    if (!this.rendered.length) return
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
    if (dot * dot < 0.6 * energy * power) return
    const gain = Math.max(-2, Math.min(2, dot / power))
    for (let i = 0; i < frame.length; i++) frame[i] -= gain * ref[match + i]
  }

  clear() {
    this.rendered.length = 0
    this.reference.fill(0)
  }
}

// The local composer and its speaker run in the same renderer.
export const voiceEcho = new VoiceEcho()
