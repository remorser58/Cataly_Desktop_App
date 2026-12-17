// Bass, mid, treble, signed current (rad/s), glide time, depth drift (rad/s).
const strands=[
  [.84,.12,.04,  .74,.32, .39],
  [.12,.83,.05, 1.08,.48,-.51],
  [.05,.10,.85,-1.24,.24, .64],
  [.62,.04,.34,  .52,.72,-.33],
  [.06,.67,.27, -.89,.35, .57],
  [.78,.19,.03,  .66,.61, .29],
  [.04,.12,.84,-1.13,.28,-.44],
  [.36,.55,.09, -.58,.77, .36]
]

export function lightFlow() {
  const bands=new Float32Array(3)
  const glide=new Float64Array(strands.length)
  const baseline=new Float32Array(3)
  const accent=new Float32Array(strands.length)
  // Keep the continuous current separate from the short onset deflection.
  const phase=new Float64Array(strands.length)
  const depth=new Float64Array(strands.length)
  const sheets=new Float32Array(3*strands.length)
  const state={sheets,bands,accent,energy:0}
  function advance(levels,dt) {
    // Sample the decaying onset at mid-frame to avoid losing short attacks at 30 Hz.
    const halfDecay=Math.exp(-dt/(2*.085))
    for (let i=0;i<3;i++) {
      const tau=levels[i]>bands[i] ? .075 : .22
      bands[i]+=(levels[i]-bands[i])*(-Math.expm1(-dt/tau))
    }
    let total=0
    for (let i=0;i<strands.length;i++) {
      const [l,m,h,current,inertia,drift]=strands[i]
      const k=3*i
      const power=l*bands[0]+m*bands[1]+h*1.65*bands[2]
      const target=Math.tanh(2.1*Math.max(0,power-.018))
      // Only new energy in this strand's frequency range triggers a flick.
      const rise=l*(levels[0]-baseline[0])+m*(levels[1]-baseline[1])+h*1.65*(levels[2]-baseline[2])
      const onset=Math.tanh(7*Math.max(0,rise*halfDecay-.025))
      const response=onset>accent[i] ? .028+.035*inertia : .076+.06*inertia
      accent[i]+=(onset-accent[i])*(-Math.expm1(-dt/response))
      const fade=target>sheets[k+2] ? .045+.13*inertia : .16+.21*inertia
      // Let the halo follow sustained sound only. Attacks move the glass.
      sheets[k+2]+=(target-sheets[k+2])*(-Math.expm1(-dt/fade))
      if (!target && sheets[k+2]<.002) sheets[k+2]=0
      total+=sheets[k+2]

      // Integrate the response so a word can carry the current forward but
      // never reset a strand or pull the whole bundle towards the centre.
      glide[i]+=(target-glide[i])*(-Math.expm1(-dt/inertia))
      // Keep the old speaking pace at rest, with a smaller sustained lift.
      const speed=current*(1.25+.19*Math.sin(depth[i]+i*2.4)+.12*glide[i])
      phase[i]=(phase[i]+speed*dt)%(2*Math.PI)
      depth[i]=(depth[i]+drift*dt*(1.125+.06*glide[i]))%(2*Math.PI)
      sheets[k]=phase[i]+Math.sign(current)*.18*accent[i]
      sheets[k+1]=depth[i]+Math.sign(drift)*.10*accent[i]
    }
    for (let i=0;i<3;i++) baseline[i]+=(levels[i]-baseline[i])*(1-halfDecay*halfDecay)
    state.energy=total/strands.length
    return state
  }
  advance.reset=()=>{
    for(const values of [bands,baseline,glide,accent,sheets]) values.fill(0)
    state.energy=0
  }
  return advance
}
