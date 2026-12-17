#version 300 es
precision highp float;
uniform vec3 bands;
uniform vec3 sheets[8];
uniform float accents[8];
uniform float motion;
uniform int columns;
out vec2 uv;
out float halo;
flat out int shell;

void main(){
  halo=0.;
  shell=gl_VertexID<4 ? 1 : 0;
  if(gl_VertexID<4){
    vec2 corner=vec2(gl_VertexID%2,gl_VertexID/2);
    uv=corner/3.;
    gl_Position=vec4(corner*vec2(2.,-2.)+vec2(-1.,1.),0.,1.);
    return;
  }
  // A pair of duplicate vertices joins adjacent rows of the strip.
  int index=gl_VertexID-4;
  int stride=2*(columns+2);
  int row=index/stride;
  int vertex=clamp(index%stride-1,0,2*columns+1);
  vec2 local=vec2(vertex/2,row+vertex%2)*(800./float(columns));
  vec2 origin=vec2(220.,209.);
  int id=gl_InstanceID+1;
  vec2 tile=vec2(id%3,id/3)*1254.;
  // Each vertex keeps its original texel as the sheet flexes in space.
  uv=(tile+origin+local)/3762.;
  // Longitudinal axis of each extracted ribbon, signed depth, starting angle.
  // Tilt locally along the original stroke rather than orbiting the whole orb.
  const vec4 path[8]=vec4[8](
    vec4(.88,-.48,-.65, .22), vec4(.78,-.63,.75, 3.08),
    vec4(.98, .22, .64,1.66), vec4(.95,-.31,-.55,-.31),
    vec4(.92, .39, .59,-.10), vec4(.98,-.16,.55, 3.13),
    vec4(.96,-.28,-.62,3.06), vec4(.99, .13,.49,-2.98));
  const vec2 pivots[8]=vec2[8](
    vec2(-165.,-135.),vec2(-45.,-145.),vec2(65.,-220.),vec2(-170.,-10.),
    vec2(-130.,80.),vec2(65.,132.),vec2(152.,91.),vec2(-75.,155.));
  vec4 track=path[gl_InstanceID];
  vec2 along=normalize(track.xy), across=vec2(-along.y,along.x);
  vec3 sheet=sheets[gl_InstanceID];
  vec2 p=local-400.;
  float radius=length(p);
  float reach=motion*(1.-smoothstep(205.,376.,radius));
  float angle=sheet.x+track.w;
  vec2 offset=p-pivots[gl_InstanceID];
  float u=dot(offset,along), v=dot(offset,across);
  float z=track.z*sqrt(max(0.,390.*390.-dot(p,p)));
  // The trailing edge follows the leading edge through one smooth twist.
  // The rotation is bounded across the whole ribbon, even on long utterances.
  float trailing=sign(track.z)*tanh(u/300.);
  float turn=angle-.82*trailing;
  float depthAngle=sheet.y+track.w+.45*trailing;
  float slide=.168*sin(turn)+.037*sin(depthAngle);
  float tilt=.044*cos(depthAngle)+.016*cos(turn+.35*track.z);
  float roll=.061*sin(angle-.78*track.z)+.024*sin(depthAngle);
  float x=u*cos(slide)+z*sin(slide);
  float depth=z*cos(slide)-u*sin(slide);
  float y=v*cos(tilt)-depth*sin(tilt);
  vec2 rotated=mat2(cos(roll),sin(roll),-sin(roll),cos(roll))*vec2(x,y);
  vec2 drift=along*(rotated.x-u)+across*(rotated.y-v);
  // Keep the silver highlights on separate planes across the lower arc.
  const float lift[8]=float[8](0.,0.,0.,0.,-2.,-10.,-14.,12.);
  drift.y=drift.y*.68+lift[gl_InstanceID];
  // Flick the bright part of each ribbon across its own tangent. Keep the
  // endpoints anchored and let the steady current run underneath the attack.
  const float kick[8]=float[8](-19.,26.,-16.,14.,-15.,-22.,17.,10.);
  float focus=1.-smoothstep(50.,325.,abs(u));
  float attack=accents[gl_InstanceID]*focus;
  drift+=across*(kick[gl_InstanceID]*attack);
  local+=reach*drift;
  gl_Position=vec4((local+origin)/627.*vec2(1.,-1.)+vec2(-1.,1.),0.,1.);
  float colorLevel=bands[gl_InstanceID%3];
  halo=sheet.z*(.85+.38*colorLevel)*(1.-smoothstep(290.,375.,length(local-400.)));
}
