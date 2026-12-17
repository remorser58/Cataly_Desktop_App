import { createOrb } from './orb.js'
import { icon } from './graphics.js'
import './voice.css'

export async function showVoice(dialog) {
  dialog.classList.add('voice')
  dialog.setAttribute('aria-labelledby','voice-title')
  dialog.innerHTML=`
    <div class="voice-title"><h2 id="voice-title">Cataly Orb</h2>
    <button class="icon" data-act="close" aria-label="닫기" title="닫기">${icon('X',19)}</button></div>
    <canvas aria-hidden="true"></canvas>
    <strong role="status">목소리에 따라 빛이 움직여요</strong>
    <p>소리는 이 기기에서만 분석하며 저장하지 않아요.</p>
    <section><button class="mic">${icon('Mic')} 마이크 켜기</button>
    <button class="file" title="오디오 파일 열기" aria-label="오디오 파일 열기">${icon('FileAudio',20)}</button></section>
    <input type="file" accept="audio/*" hidden>`
  dialog.showModal()
  const status=dialog.querySelector('strong')
  const mic=dialog.querySelector('.mic'), file=dialog.querySelector('.file')
  const input=dialog.querySelector('input')
  let orb, context, stream, source
  function stop(message='다시 들을 준비가 됐어요') {
    orb?.stop()
    stream?.getTracks().forEach(track=>track.stop())
    stream=null
    if(source) {
      source.onended=null
      source.disconnect()
      source=null
    }
    context?.close()
    context=null
    status.textContent=message
    file.disabled=false
    mic.innerHTML=icon('Mic')+' 마이크 켜기'
    mic.classList.remove('listening')
  }
  function suspend() {if(document.hidden && context) stop('창이 숨겨져서 멈췄어요')}
  function close() {
    stop()
    orb?.destroy()
    dialog.classList.remove('voice')
    document.removeEventListener('visibilitychange',suspend)
    window.removeEventListener('pagehide',suspend)
  }
  dialog.addEventListener('close',close,{once:true})
  document.addEventListener('visibilitychange',suspend)
  window.addEventListener('pagehide',suspend)
  const canvas=dialog.querySelector('canvas')
  mic.disabled=file.disabled=true
  try {
    orb=await createOrb(canvas)
    if(!orb || !dialog.open || !canvas.isConnected) {
      orb?.destroy()
      return
    }
    mic.disabled=file.disabled=false
  } catch(error) {
    console.error(error)
    status.textContent='그래픽 가속을 확인해 주세요.'
    return
  }
  async function start(audio) {
    const current=new AudioContext()
    context=current
    if (document.activeElement===file) mic.focus()
    file.disabled=true
    mic.classList.add('listening')
    mic.innerHTML=icon('Square')+' 중지'
    status.textContent=audio?'파일을 여는 중…':'마이크를 연결하는 중…'
    try {
      await current.resume()
      if(context!==current || !dialog.open) return
      await orb.prepare(current)
      if(context!==current || !dialog.open) return
      if(audio) {
        const buffer=await current.decodeAudioData(await audio.arrayBuffer())
        if(context!==current || !dialog.open) return
        source=current.createBufferSource()
        source.buffer=buffer
        source.connect(current.destination)
        orb.listen(source)
        source.onended=()=>{if(context===current)stop('재생을 마쳤어요')}
        source.start()
        status.textContent=audio.name
      } else {
        const media=await navigator.mediaDevices.getUserMedia({audio:true,video:false})
        if(context!==current || !dialog.open) {
          media.getTracks().forEach(track=>track.stop())
          return
        }
        stream=media
        const track=media.getAudioTracks()[0]
        track.onended=()=>{if(context===current)stop('마이크 연결이 끊겼어요')}
        source=current.createMediaStreamSource(media)
        orb.listen(source)
        status.textContent='듣고 있어요'
      }
    } catch(error) {
      if(context!==current) return
      if(audio) stop('재생할 수 없어요. 다른 오디오 파일을 선택해 주세요.')
      else if(error.name==='NotAllowedError') stop('시스템 설정에서 마이크 접근을 허용해 주세요')
      else stop('마이크 연결을 확인해 주세요')
      if(!['NotAllowedError','EncodingError','NotFoundError'].includes(error.name)) console.error(error)
    }
  }
  mic.onclick=()=>context ? stop() : start()
  file.onclick=()=>input.click()
  input.onchange=()=>{
    const audio=input.files[0]
    input.value=''
    if(audio && !context && dialog.open) start(audio)
  }
}
