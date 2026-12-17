#version 300 es
precision highp float;
uniform highp sampler2D layers;
uniform float energy;
uniform vec3 bands;
in vec2 uv;
in float halo;
flat in highp int shell;
out vec4 pixel;

// The original shell is centred at (620,609) in the first 1254px tile.
vec3 aureole(vec2 p){
  float r=length(p);
  float d=max(r-391.,0.);
  float edge=smoothstep(380.,395.,r);
  vec2 n=p/max(1.,r);
  float pearl=smoothstep(.1,1.,dot(n,vec2(.56,.83)));
  vec3 tint=mix(vec3(1.,.15,.31),vec3(.93,.62,.75),pearl);
  float ruby=.5+.5*dot(n,vec2(-.78,-.62));
  float strength=.64*energy+mix(.48*bands.y+.32*bands.z,.72*bands.x,ruby);
  float falloff=.22*exp(-d/20.)+.16*exp(-d*d/8500.);
  return tint*edge*strength*falloff*(1.-smoothstep(130.,211.,d));
}

void main(){
  vec3 color=textureLod(layers,uv,0.).rgb;
  if(shell==1 && energy>0.){
    color+=(1.-color)*aureole(uv*3762.-vec2(620.,609.));
  }else if(halo>0.){
    // Diffuse the moving sheet's own pigment into the space beside its core.
    vec3 nearGlow=textureLod(layers,uv,4.).rgb;
    vec3 farGlow=textureLod(layers,uv,5.).rgb;
    vec3 spill=max(.45*nearGlow+.55*farGlow-.78*color,vec3(0.));
    color+=halo*.68*spill*(1.-color);
  }
  pixel=vec4(color,1.);
}
