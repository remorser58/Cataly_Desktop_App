// MacSiriVoicePhysics uses 8 ms Hamming windows, excluding DC and 8 kHz.
// Keep the playback sample rate and evaluate up to 63 bins at 125 Hz intervals.
const size = Math.round(sampleRate * .008)
const edges = [200, 500, 1200, 2400, 4800, 8000]
const groups = [0, 0, 1, 1, 1, 2]
const dt = size / sampleRate
const binCount = Math.ceil(Math.min(sampleRate / 2, 8000) / 125) - 1
const basis = Array.from({length:binCount}, (_, index) => {
  const hz = 125 * (index + 1)
  const real = new Float32Array(size), imag = new Float32Array(size)
  for (let i=0; i<size; i++) {
    const weight = (.54 - .46 * Math.cos(2*Math.PI*i/size)) * 2 / size
    const angle = 2*Math.PI*i*hz/sampleRate
    real[i] = weight * Math.cos(angle)
    imag[i] = weight * Math.sin(angle)
  }
  return {band:edges.findIndex(edge => hz < edge), real, imag}
})

class VoiceMeter extends AudioWorkletProcessor {
  samples = new Float32Array(size)
  used = 0
  bins = new Float32Array(6)
  smooth = new Float32Array(6)
  floor = new Float32Array(6).fill(1e-6)
  target = new Float32Array(3)

  measure() {
    this.bins.fill(0)
    for (const {band, real, imag} of basis) {
      let x=0, y=0
      for (let i=0; i<size; i++) {
        x += this.samples[i] * real[i]
        y += this.samples[i] * imag[i]
      }
      this.bins[band] += Math.hypot(x,y)
    }
    this.target.fill(0)
    for (let i=0; i<6; i++) {
      const amplitude = this.smooth[i] = (this.smooth[i] + this.bins[i]) * .5
      this.floor[i] = Math.max(1e-6, Math.min(amplitude, this.floor[i]*(1+.02*dt)))
      const group = groups[i]
      this.target[group] = Math.max(this.target[group], amplitude-this.floor[i])
    }
    for (let i=0; i<3; i++) this.target[i] = Math.min(1,Math.sqrt(this.target[i]))
    this.port.postMessage(this.target)
  }

  process(inputs) {
    const mono = inputs[0][0]
    // A source can connect before its first audio block. stop() closes the context.
    if (!mono) return true
    for (let i=0; i<mono.length; i++) {
      this.samples[this.used++] = mono[i]
      if (this.used===size) {
        this.measure()
        this.used=0
      }
    }
    // Leave the output silent. Only the file source plays to the speakers.
    return true
  }
}
registerProcessor('cataly-meter',VoiceMeter)
