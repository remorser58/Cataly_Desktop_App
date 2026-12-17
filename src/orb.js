import source from './orb.frag?raw'
import vertex from './orb.vert?raw'
import { lightFlow } from './light-flow.js'
import glassUrl from './glass-layers.png'
import meterUrl from './meter.js?url&no-inline'

const glass = new Image()
glass.src = glassUrl

function programFor(gl) {
  const program = gl.createProgram()
  function add(type, body) {
    const shader = gl.createShader(type)
    gl.shaderSource(shader, body)
    gl.compileShader(shader)
    if (!gl.getShaderParameter(shader,gl.COMPILE_STATUS)) throw Error(gl.getShaderInfoLog(shader))
    gl.attachShader(program,shader)
    gl.deleteShader(shader)
  }
  add(gl.VERTEX_SHADER,vertex)
  add(gl.FRAGMENT_SHADER,source)
  gl.linkProgram(program)
  if (!gl.getProgramParameter(program,gl.LINK_STATUS)) throw Error(gl.getProgramInfoLog(program))
  gl.useProgram(program)
  return program
}

// Closed-form critically damped spring. The three envelopes follow the
// measured attending response independently of the display refresh rate.
function voiceMotion() {
  const envelope=new Float32Array(3), value=new Float32Array(3)
  const speed=new Float32Array(3), levels=new Float32Array(3)
  const flow=lightFlow()
  function advance(input,dt) {
    for (let i=0; i<3; i++) {
      const target=input?.[i] ?? 0
      const attack=i===0 ? .008 : .010, release=i===0 ? .070 : .100
      const tau=target>envelope[i] ? attack : release
      envelope[i]+=(target-envelope[i])*(1-Math.exp(-dt/tau))
      const w=2*Math.PI/(i===0 ? .03 : .05)
      const delta=value[i]-envelope[i], v=speed[i]+w*delta
      const damping=Math.exp(-w*dt)
      value[i]=envelope[i]+(delta+v*dt)*damping
      speed[i]=(speed[i]-w*v*dt)*damping
      levels[i]=Math.tanh(1.1*value[i])
    }
    return flow(levels,dt)
  }
  advance.reset=()=>{
    for(const values of [envelope,value,speed,levels]) values.fill(0)
    flow.reset()
  }
  return advance
}

export async function createOrb(canvas) {
  await glass.decode()
  if (!canvas.closest('dialog[open]')) return null
  canvas.width=glass.naturalWidth/3
  canvas.height=glass.naturalHeight/3
  const gl=canvas.getContext('webgl2',{alpha:false,antialias:false,depth:false,preserveDrawingBuffer:true})
  if (!gl) throw Error('이 기기에서 WebGL 2를 사용할 수 없어요.')
  const program=programFor(gl)
  const texture=gl.createTexture()
  gl.bindTexture(gl.TEXTURE_2D,texture)
  gl.pixelStorei(gl.UNPACK_COLORSPACE_CONVERSION_WEBGL,gl.NONE)
  gl.texParameteri(gl.TEXTURE_2D,gl.TEXTURE_MIN_FILTER,gl.LINEAR_MIPMAP_NEAREST)
  gl.texParameteri(gl.TEXTURE_2D,gl.TEXTURE_MAG_FILTER,gl.LINEAR)
  gl.texImage2D(gl.TEXTURE_2D,0,gl.RGBA,gl.RGBA,gl.UNSIGNED_BYTE,glass)
  gl.generateMipmap(gl.TEXTURE_2D)
  const uniform=key=>gl.getUniformLocation(program,key)
  const columns=100
  gl.uniform1i(uniform('columns'),columns)
  gl.blendFunc(gl.ONE,gl.ONE)
  const bands=uniform('bands'), sheets=uniform('sheets[0]'), energy=uniform('energy'), motion=uniform('motion')
  const accents=uniform('accents[0]')
  const reduce=matchMedia('(prefers-reduced-motion: reduce)')
  const advance=voiceMotion()
  let frame, meter, input, lastSample=0, previous=performance.now()

  function paint(now) {
    const dt=Math.min(.06,Math.max(0,now-previous)/1000)
    previous=Math.max(previous,now)
    const {bands:levels,sheets:poses,energy:activity,accent}=advance(now-lastSample<50 ? input : null,dt)
    gl.uniform3fv(sheets,poses)
    gl.uniform1fv(accents,accent)
    gl.uniform1f(motion,reduce.matches ? 0 : 1)
    gl.uniform1f(energy,activity)
    gl.uniform3fv(bands,levels)
    gl.disable(gl.BLEND)
    gl.drawArrays(gl.TRIANGLE_STRIP,0,4)
    gl.enable(gl.BLEND)
    gl.drawArraysInstanced(gl.TRIANGLE_STRIP,4,2*(columns+2)*columns,poses.length/3)
    if (!reduce.matches || meter || activity>0) frame=requestAnimationFrame(paint)
  }
  function refresh() {
    cancelAnimationFrame(frame)
    previous=performance.now()
    if (document.hidden) {
      input=null
      advance.reset()
    } else paint(previous)
  }
  document.addEventListener('visibilitychange',refresh)
  reduce.addEventListener('change',refresh)
  paint(performance.now())

  function stop() {
    if (meter) {
      meter.port.onmessage=null
      meter.port.close()
      meter.disconnect()
      meter=null
    }
    input=null
  }
  return {
    async prepare(context) { await context.audioWorklet.addModule(meterUrl) },
    listen(source) {
      const context=source.context
      meter=new AudioWorkletNode(context,'cataly-meter',{channelCount:1,channelCountMode:'explicit'})
      meter.port.onmessage=event=>{
        input=event.data
        lastSample=performance.now()
      }
      source.connect(meter)
      meter.connect(context.destination)
      refresh()
    },
    stop,
    destroy() {
      stop()
      document.removeEventListener('visibilitychange',refresh)
      reduce.removeEventListener('change',refresh)
      cancelAnimationFrame(frame)
      gl.deleteTexture(texture)
      gl.deleteProgram(program)
      gl.getExtension('WEBGL_lose_context')?.loseContext()
    }
  }
}
