// A render quantum need not divide the 20 ms analysis window.
declare class AudioWorkletProcessor {
  readonly port: MessagePort
}
declare function registerProcessor(name: string, processor: typeof AudioWorkletProcessor): void

class VoiceCapture extends AudioWorkletProcessor {
  private frame = new Float32Array(320)
  private used = 0
  process(inputs: Float32Array[][]): boolean {
    const channel = inputs[0]?.[0]
    if (channel) {
      for (const sample of channel) {
        this.frame[this.used++] = sample
        if (this.used === this.frame.length) {
          this.port.postMessage(this.frame, [this.frame.buffer])
          this.frame = new Float32Array(320)
          this.used = 0
        }
      }
    }
    return true
  }
}

registerProcessor('anda-voice-capture', VoiceCapture)
export {}
