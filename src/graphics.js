import { createElement, PanelLeft, House, MessageCircle, ListTodo, Monitor, Settings2,
  ArrowUp, GitPullRequest, Search, ChevronRight, ArrowUpRight, Plus, X, Check,
  ArrowLeft, Laptop, Server, ArrowRight, GitBranch, CircleCheck, Pause, Play,
  CircleHelp, SquareTerminal, RefreshCw, CornerDownLeft, RotateCcw, Clock3, Mic, FileAudio, Square } from 'lucide'

const icons = { PanelLeft, House, MessageCircle, ListTodo, Monitor, Settings2, ArrowUp,
  GitPullRequest, Search, ChevronRight, ArrowUpRight, Plus, X, Check, ArrowLeft,
  Laptop, Server, ArrowRight, GitBranch, CircleCheck, Pause, Play, CircleHelp,
  SquareTerminal, RefreshCw, CornerDownLeft, RotateCcw, Clock3, Mic, FileAudio, Square }
export function icon(name, size = 17) {
  const svg = createElement(icons[name])
  svg.setAttribute('width', size)
  svg.setAttribute('height', size)
  svg.setAttribute('stroke-width', '1.7')
  svg.setAttribute('aria-hidden', 'true')
  return svg.outerHTML
}

// A thin, twisted band. Each point of light represents one open decision.
export function orbit(canvas, count) {
  const ctx = canvas.getContext('2d')
  ctx.scale(3, 3)
  ctx.translate(205, 90)
  ctx.rotate(-0.21)
  const tau = 2 * Math.PI
  function point(t, s) {
    const twist = 1.5 * t + 0.8
    const r = 151 + 17 * s * Math.cos(twist)
    return [r * Math.cos(t), 0.29 * r * Math.sin(t) + 19 * s * Math.sin(twist)]
  }
  for (let n = -23; n <= 23; n++) {
    ctx.beginPath()
    const s = n / 23
    for (let j = 0; j <= 480; j++) ctx.lineTo(...point(tau * j / 480, s))
    ctx.lineWidth = 0.5
    ctx.strokeStyle = 'rgba(228,226,234,' + (0.12 + 0.19 * Math.pow(s, 4)) + ')'
    ctx.stroke()
  }
  for (const t of [2.34, 5.99].slice(0, count)) {
    const [x,y] = point(t, 0)
    const glow = ctx.createRadialGradient(x,y,1,x,y,34)
    glow.addColorStop(0,'#ff607a')
    glow.addColorStop(0.18,'#f0475f88')
    glow.addColorStop(1,'#f0475f00')
    ctx.fillStyle = glow
    ctx.fillRect(x-34,y-34,68,68)
    ctx.beginPath(); ctx.arc(x,y,3.6,0,tau)
    ctx.fillStyle = '#ffc5ce'; ctx.fill()
  }
}
