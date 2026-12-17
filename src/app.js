import '@fontsource-variable/geist'
import '@fontsource-variable/geist-mono'
import 'pretendard/dist/web/variable/pretendardvariable.css'
import './style.css'
import { icon, orbit } from './graphics.js'
import { newWorkspace } from './halo.js'
import { showVoice } from './voice.js'

const $ = selector => document.querySelector(selector)
const dialog = $('dialog')
const esc = text => String(text ?? '').replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;').replaceAll('"','&quot;')
const pages = [['홈','House'],['대화','MessageCircle'],['작업','ListTodo'],['컴퓨터','Monitor']]
const mod = window.cataly.mac ? '⌘' : 'Ctrl+'
document.body.classList.toggle('mac', window.cataly.mac)
const sampleKey = 'halo-preview-v1'
let preview = JSON.parse(localStorage.getItem(sampleKey)) ?? newWorkspace()
let data = preview, live = false, page = 0, selected = null, draft = '', sending = false
let sidebarOpen = localStorage.getItem('collapsed') !== 'true'
let toastTimer, stopHold, loading = false
function toast(message) {
  $('#toast').textContent = message
  clearTimeout(toastTimer)
  toastTimer = setTimeout(() => $('#toast').textContent = '', 3200)
}
function save() { localStorage.setItem(sampleKey, JSON.stringify(preview)) }
function button(action, glyph, label) {
  return `<button class="icon" data-act="${action}" title="${label}" aria-label="${label}">${icon(glyph)}</button>`
}
function sidebar() {
  return `
    <div class="window">${button('toggle','PanelLeft',`사이드바 닫기 ${mod}B`)}</div>
    <div class="brand"><span class="ring"></span>Cataly${button('search','Search',`검색 ${mod}K`)}</div>
    <nav>${pages.map(([name,glyph],i)=>`<button data-act="page:${i}" ${i===page?'aria-current="page"':''} title="${mod}${i+1}">${icon(glyph,18)}${name}${!i && data.requests.length?`<b class="badge">${data.requests.length}</b>`:''}</button>`).join('')}

    </nav>
    <section class="recents"><h4>최근 작업</h4>${data.tasks.slice(0,10).map((t,i)=>`<button data-act="task:${i}" class="${selected===i?'chosen':''}"><span class="dot"></span><span>${esc(t.name)}</span></button>`).join('')}</section>
    <button class="workspace" data-act="settings"><span class="source">${icon(live?'Server':'SquareTerminal',18)}</span><span>${live?'Cataly Hub':'Halo 미리보기'}<small>${live?'로컬 연결':'예시 워크스페이스'}</small></span>${icon('Settings2')}</button>
  `
}
function requests() {
  return data.requests.map(r=>`<button class="request" data-act="${r.id}">
    <span class="symbol">${icon(r.id==='merge'?'GitPullRequest':'MessageCircle',22)}</span>
    <span class="request-body"><small><i></i>${r.type}<em>·</em>${r.repo}</small><strong>${r.title}</strong></span>
    <span class="context">${r.detail}</span><span class="pill">${r.id==='merge'?'검토':'답하기'}</span>
  </button>`).join('')
}
function meter(value,total) {return `<meter value="${value}" min="0" max="${total}"></meter>`}
function activeTask(t) { return live || t.status!=='보류' }
function tasks(limit, machine) {
  return data.tasks.map((t,i)=>({t,i})).filter(({t})=>(!machine || t.machine===machine) && (page!==0 || activeTask(t))).slice(0,limit).map(({t,i})=>`<button class="task" data-act="task:${i}">
    <span class="taskname"><i class="${t.status==='보류'?'held':''}"></i>${esc(t.name)}</span>
    <span class="machine">${esc(t.machine)}</span>
    ${t.steps?`<span class="progress">${meter(t.step,t.steps.length)}<small>${t.step}/${t.steps.length}</small></span>`:`<small>${esc(t.status)}</small>`}
    ${icon('ChevronRight',15)}</button>`).join('')
}
function home() {
  const n = data.requests.length
  return `<section class="hero">
    ${live?`<div><small>Cataly Hub</small><h1>작업 ${data.tasks.length}건</h1></div>`:`<b>${n}</b><h1>${n?'건이 답변을<br><span>기다려요</span>':'건<br>모두 확인했어요'}</h1>`}
    <canvas width="1230" height="540" aria-hidden="true"></canvas></section>
    ${requests()}
    <div class="section-title"><h3>${live?'작업':'진행 중'} <small>${data.tasks.filter(activeTask).length}</small></h3><button data-act="page:2">전체 보기 ${icon('ArrowUpRight',14)}</button></div>
    ${tasks(3) || '<p>열린 작업이 없어요.</p>'}`
}
function chat() {
  return `<section class="chat">${data.messages.map(m=>`<article class="${m.role==='me'?'me':'agent'}">${m.role==='me'?'':`<strong><span class="ring"></span>Cataly</strong>`}<div>${esc(m.text)}</div></article>`).join('') || '<p>아직 대화가 없어요.</p>'}${requests()}</section>`
}
function taskView() {
  if (selected===null) return `<h1>작업 <small>${data.tasks.length}</small></h1>${tasks() || '<p>열린 작업이 없어요.</p>'}`
  const t=data.tasks[selected]
  return `<div class="section-title"><h1>${esc(t.name)}</h1>${t.steps && t.id!=='payments'?`<button class="bordered" data-act="pause">${t.status==='보류'?icon('Play')+' 재개':icon('Pause')+' 일시정지'}</button>`:''}</div>
    <small>${esc([t.machine,t.repo,t.status].filter(Boolean).join('  ·  '))}</small><p>${esc(t.detail)}</p>
    ${t.steps?`<div class="split"><section class="terminal"><small>${icon('SquareTerminal')} ${esc(t.machine)}</small><pre>${esc(t.log)}</pre></section>
    <section class="timeline">${t.steps.map((s,i)=>`<div class="${i+1<t.step?'done':i+1===t.step?'now':''}"><i></i>${s}</div>`).join('')}</section></div>`:''}
    ${t.id==='payments' && data.requests.some(r=>r.id==='question')?'<button class="pill" data-act="question">질문에 답하기</button>':''}`
}
function machines() {
  return `<h1>컴퓨터 <small>${data.machines.length}</small></h1><section class="computers">${data.machines.map(m=>`<section class="computer">
    <strong>${icon(m.name==='laptop'?'Laptop':'Monitor',20)}${esc(m.name)}<small>${esc(m.status)}</small></strong>
    <p>${esc(m.detail)}</p>
    ${m.total?`<div class="stats"><small>CPU ${m.cpu}%${meter(m.cpu,100)}</small><small>RAM ${m.ram}/${m.total} GB${meter(m.ram,m.total)}</small></div>`:''}
    ${tasks(undefined,m.name)}</section>`).join('')||'<p>등록된 컴퓨터가 없어요.</p>'}</section>`
}
function composer() {
  return `<footer><form><textarea rows="1" aria-label="메시지" placeholder="${live?'Cataly에게 맡길 일…':'미리보기에서 메시지 작성…'}">${esc(draft)}</textarea>
    <button class="voice-trigger" type="button" data-act="voice" title="Cataly Orb 열기" aria-label="Cataly Orb 열기"><span class="ring"></span></button>
    <button class="submit" aria-label="${live?'허브로 보내기':'미리보기 대화에 추가'}" ${!draft.trim()||sending?'disabled':''}>${icon('ArrowUp',20)}</button></form></footer>`
}
function setSidebar(open, focus = true) {
  if (open) $('aside').innerHTML = sidebar()
  sidebarOpen = open
  $('#app').classList.toggle('menu-open', open)
  $('aside').inert = !open
  $('main').inert = open
  const trigger = $('header [data-act="toggle"]')
  trigger.setAttribute('aria-controls','sidebar')
  trigger.setAttribute('aria-expanded',String(open))
  if (focus) (open ? $('aside [data-act="toggle"]') : trigger).focus({preventScroll:true})
}
function render() {
  const showInput = page < 2
  const content = [home,chat,taskView,machines][page]()

  $('main').innerHTML = `<header>${button('toggle','PanelLeft','사이드바 열기')}${selected===null?'':button('page:2','ArrowLeft','작업 목록')}
    <strong>${pages[page][0]}</strong>${selected===null?'':icon('ChevronRight',14)+' '+esc(data.tasks[selected].name)}
    <div class="connection">${live?button('refresh','RefreshCw','새로고침'):''}<button data-act="${live?'settings':'page:3'}"><i></i>${live?'Cataly Hub':'<span class="compact-label">미리보기</span><span class="full-label">studio <em>·</em> 4/5 online</span>'}</button></div></header>
    <div class="scroll"><div class="content ${page===0?'home':''} ${showInput?'with-input':''}">${data.warning?`<p class="notice">${esc(data.warning)}</p>`:''}${content}</div></div>
    ${showInput?composer():''}`
  setSidebar(sidebarOpen, false)
  if ($('.hero canvas')) orbit($('.hero canvas'),data.requests.length)
  if ($('textarea')) fitInput($('textarea'))
  if (page===1) $('.scroll').scrollTop=$('.scroll').scrollHeight
}

function navigate(next, task=null) {
  $('#toast').textContent=''
  dialog.close()
  sidebarOpen=false
  page=next
  selected=task
  render()
}
function modal(title,contents) {
  if (sidebarOpen) setSidebar(false)
  dialog.innerHTML = `${button('close','X','닫기')}<small>${live?'Cataly Hub':'Halo 미리보기'}</small><h2 id="dialog-title">${title}</h2>${contents}`
  dialog.setAttribute('aria-labelledby','dialog-title')
  dialog.showModal()
  dialog.querySelector('[autofocus]')?.focus()
}
function resolve(id,text) {
  preview.requests=preview.requests.filter(r=>r.id!==id)
  preview.messages.push({role:'me',text})
  if (id==='question') {
    const task=preview.tasks.find(t=>t.id==='payments')
    task.status='진행 중'
    task.step=3
    task.detail=text
  }
  save()
  navigate(page,selected)
  toast('미리보기에 반영했어요')
}
function approval() {
  modal('PR #482를 머지할까요?',`<pre>gh pr merge 482 --squash --delete-branch\n\nacme/web · main ← fix/login-flaky</pre>
    <div class="summary"><b>14/14<small>체크 통과</small></b><b>+38 −12<small>파일 3개</small></b><b>23×<small>연속 통과</small></b></div>
    <p>Safari E2E는 실행하지 않았어요. 미리보기에서는 실제 명령을 실행하지 않아요.</p>
    <button id="hold"><span>길게 눌러 승인</span></button><div class="options"><button data-act="reject">거절</button><button data-act="revise">수정 요청</button></div>`)
  const hold=$('#hold')
  let timer, animation
  stopHold=()=>{clearTimeout(timer);timer=null;animation?.cancel()}
  function start() {
    if(timer) return
    animation=hold.animate([{backgroundSize:'0% 100%'},{backgroundSize:'100% 100%'}],{duration:1100,fill:'forwards'})
    timer=setTimeout(()=>{stopHold();if(dialog.open && hold.isConnected) resolve('merge','PR #482 머지 승인')},1100)
  }
  hold.onpointerdown=e=>{if(e.button===0 && e.isPrimary) start()}
  for(const event of ['pointerleave','pointerup','pointercancel','blur']) hold.addEventListener(event,stopHold)
  hold.onkeydown=e=>{if([' ','Enter'].includes(e.key)){e.preventDefault();if(!e.repeat) start()}}
  hold.onkeyup=stopHold
}
window.addEventListener('blur',()=>stopHold?.())
dialog.addEventListener('cancel',()=>stopHold?.())
function settings() {
  modal('워크스페이스', `<p>${live?'로컬 Cataly CLI를 통해 연결했어요. 대화에서 입력한 메시지는 실행 중인 허브로 전송돼요.':'Halo 시안의 예시 데이터예요. 변경은 이 기기에만 저장돼요.'}</p>
    <button class="choice" data-act="connect">${icon('Server')} ${live?'허브 새로고침':'로컬 Cataly 허브 연결'}${icon('ArrowRight')}</button>
    <p class="error" role="alert"></p>
    <button class="choice" data-act="${live?'preview':'reset'}">${icon('RotateCcw')} ${live?'Halo 미리보기로 전환':'예시 데이터 초기화'}</button>
    <p>검색 ${mod}K　 사이드바 ${mod}B　 화면 전환 ${mod}1–4</p>`)
}
async function connect() {
  if (loading || sending) return
  loading=true
  const control=dialog.open && dialog.querySelector('[data-act="connect"]')
  if(control) control.disabled=true
  try {
    const snapshot=await window.cataly.snapshot()
    if (control && (!dialog.open || !control.isConnected)) return
    if (!live) draft=''
    live=true
    data={...snapshot,requests:[]}
    navigate(page)
  } catch(error) {
    const text=/ENOENT/.test(error.message)?'Cataly CLI를 찾지 못했어요. PATH 또는 CATALY_BIN을 확인하세요.':
      error.message.replace(/^Error invoking remote method 'snapshot': Error: /,'')
    if(dialog.open && $('.error')) $('.error').textContent=text
    else toast(text)
  } finally {loading=false;if(control) control.disabled=false}
}
function search() {
  modal('검색','<input autofocus type="search" placeholder="화면, 작업, 컴퓨터 검색" aria-label="검색어"><section id="results"></section>')
  const input=$('dialog input')
  const rows=[...pages.map(([label,g],i)=>[label,g,'page:'+i]), ...data.tasks.map((t,i)=>[t.name,'GitBranch','task:'+i]),...data.machines.map(m=>[m.name,'Monitor','machine:'+m.name])]
  input.oninput=()=>{
    $('#results').innerHTML=rows.filter(([title])=>title.toLowerCase().includes(input.value.toLowerCase())).map(([label,g,act])=>`<button class="choice" data-act="${esc(act)}">${icon(g)}${esc(label)}</button>`).join('')||'<p>검색 결과가 없어요.</p>'
  }
  input.onkeydown=e=>{if(e.key==='Enter') $('#results button')?.click()}
  input.oninput()
}
document.addEventListener('click',event=>{
  const action=event.target.closest('[data-act]')?.dataset.act
  if(!action) return
  stopHold?.()
  const [verb,arg]=action.split(':')
  switch(verb) {
    case 'page': navigate(Number(arg));break
    case 'task': navigate(2,Number(arg));break
    case 'machine': {
      const index=data.machines.findIndex(m=>m.name===action.slice(8))
      navigate(3)
      const card=document.querySelectorAll('.computer')[index]
      card.scrollIntoView({block:'center'});card.animate([{outline:'1px solid white'},{outline:'1px solid transparent'}],900);break
    }
    case 'dismiss': setSidebar(false);break
    case 'toggle': setSidebar(!sidebarOpen);localStorage.setItem('collapsed',!sidebarOpen);break
    case 'close': stopHold?.();dialog.close();break
    case 'search': search();break
    case 'settings': settings();break
    case 'voice': showVoice(dialog);break
    case 'refresh': case 'connect': connect();break
    case 'preview': if(!loading&&!sending){live=false;data=preview;draft='';navigate(0)}break
    case 'reset': modal('예시 데이터를 초기화할까요?','<p>미리보기 대화와 응답 기록이 초기화돼요.</p><button class="pill" data-act="confirm-reset">초기화</button>');break
    case 'confirm-reset': data=preview=newWorkspace();save();draft='';navigate(0);break
    case 'pause': {
      const t=data.tasks[selected]
      t.status=t.status==='보류'?'진행 중':'보류';save();render();break
    }
    case 'merge': approval();break
    case 'reject': resolve('merge','PR #482 머지 거절');break
    case 'revise': modal('수정 요청','<input id="revision" autofocus aria-label="수정 사항" placeholder="수정할 내용을 입력하세요"><button class="pill" data-act="revision">수정 요청 저장</button>');break
    case 'revision': if($('#revision').value.trim()) resolve('merge','PR #482 수정 요청 — '+$('#revision').value.trim());else $('#revision').focus();break
    case 'question': modal('마이그레이션을 나눌까요?',`<p>payments-refactor · 결제 테이블 변경</p><button class="choice" data-act="split">스키마와 데이터 이전을 분리해요 <small>추천</small></button><button class="choice" data-act="together">한 번에 이전해요</button><button class="choice" data-act="custom">직접 답하기</button>`);break
    case 'split': resolve('question','스키마와 데이터 이전을 분리해요.');break
    case 'together': resolve('question','한 번에 이전해요.');break
    case 'custom': modal('직접 답하기','<input id="answer" autofocus aria-label="답변" placeholder="이전 방식을 입력하세요"><button class="pill" data-act="answer">답변 저장</button>');break
    case 'answer': if($('#answer').value.trim()) resolve('question',$('#answer').value.trim());else $('#answer').focus();break
  }
})
document.addEventListener('keydown',e=>{
  if(e.isComposing || dialog.open) return
  if(e.key==='Escape' && sidebarOpen) {setSidebar(false);return}
  if(e.key==='Escape' && selected!==null) navigate(2)
  if(e.target.matches('textarea') && e.key==='Enter' && !e.shiftKey){e.preventDefault();$('form').requestSubmit();return}
  if(!e.metaKey && !e.ctrlKey) return
  const key=e.key.toLowerCase()
  if(!['1','2','3','4','k','b'].includes(key)) return
  e.preventDefault()
  if(key==='k') search()
  else if(key==='b' && !e.repeat) $(sidebarOpen?'aside [data-act="toggle"]':'header [data-act="toggle"]').click()
  else if(key!=='b') navigate(Number(key)-1)
})
function fitInput(input) {
  input.style.height='auto'
  input.style.height=input.scrollHeight+'px'
  $('.content').style.paddingBottom=($('footer').offsetHeight+12)+'px'
}
document.addEventListener('input',e=>{
  if(!e.target.matches('textarea')) return
  draft=e.target.value
  fitInput(e.target)
  $('.submit').disabled=!draft.trim() || sending
})
document.addEventListener('submit',async e=>{
  e.preventDefault()
  const text=draft.trim()
  if(!text || sending || loading) return
  sending=true
  $('.submit').disabled=true
  try {
    if(live) await window.cataly.send(text)
    data.messages.push({role:'me',text})
    if(!live) save()
    if(draft.trim()===text) draft=''
    if(page<2 && !dialog.open){navigate(1);$('textarea').focus()}
    toast(live?'허브에 보냈어요':'미리보기 대화에 저장했어요')
  } catch(error){toast(error.message)} finally {
    sending=false
    if($('.submit')) $('.submit').disabled=!draft.trim()
  }
})
render()
