// Everything the table is drawn with. Lengths on a bowl are in bowl radii, lengths on the table in CSS pixels.
// Colours are linear until `enc`.
import { MAX_PIECES } from './fracture.js';

const HEAD = `#version 300 es
precision highp float;
precision highp int;
#define PIECES ${MAX_PIECES}
`;

// Profile of the inside: height above the table and its slope. LIP is where the wall turns over.
// TILT moves lower points down the screen, as if the viewer sat in front of the table.
const PROFILE = `
const float D=.60, LIP=.945, TILT=.27, SQUASH=.965;
float hgt(float r){ float s=min(r/LIP,1.), h=D*pow(s,2.5); if(r>LIP){ float t=(r-LIP)/(1.-LIP); h+=.07*t*(1.-t)-.05*t*t; } return h; }
float slope(float r){
  float s=min(r/LIP,1.), a=D*2.5/LIP*pow(s,1.5);
  a+=.34*exp(-pow((r-.345)/.012,2.))-.30*exp(-pow((r-.372)/.014,2.));
  return mix(a,-1.15,smoothstep(LIP-.012,1.,r));
}
vec2 project(vec3 p){ return vec2(p.x,p.y*SQUASH+(D-p.z)*TILT); }`;

// How strongly each glaze colour swallows red, green, blue: cobalt, copper green, manganese violet, amber, iron black.
const PIGMENT = `
vec3 pigment(float i){
  if(i<.5) return vec3(3.9,2.75,.98); if(i<1.5) return vec3(3.3,1.25,2.05); if(i<2.5) return vec3(1.35,3.3,2.0);
  if(i<3.5) return vec3(.75,1.75,3.6); return vec3(2.75,2.85,2.8);
}`;

// The room: one window with four panes, or a paper lamp at night.
const ROOM = `
uniform float uNight;
const vec3 KEY=vec3(-.50,-.60,.6245);
float box(vec2 p,vec2 h,float e){ vec2 d=abs(p)-h+e; return smoothstep(e,-e,length(max(d,0.))+min(max(d.x,d.y),0.)-e); }
float panes(vec2 p,vec2 h,float e){
  float bar=min(e,.09); vec2 b=smoothstep(.035+bar,.035-bar*.5,abs(p));
  return box(p,h,e)*(1.-max(b.x,b.y)*smoothstep(.55,.1,e));
}
float window(vec3 R,float e){
  vec2 s=R.xy/max(R.z,.04), p=mat2(.88,.47,-.47,.88)*(s-vec2(-.98,-1.16));
  float day=panes(p,vec2(.52,.66),e)+box(mat2(.88,.47,-.47,.88)*(s-vec2(1.5,.7)),vec2(.10,.9),e)*.22;
  float lamp=smoothstep(.42+e,.42-e,length((s-vec2(-.9,-1.05))*vec2(1.,.8)));
  return mix(day,lamp,uNight)*smoothstep(.02,.22,R.z);
}
vec3 keyLight(){ return mix(vec3(1.06,1.02,.95),vec3(1.62,1.16,.70),uNight); }
vec3 skyLight(){ return mix(vec3(1.),vec3(.25,.232,.235),uNight); }
vec3 enc(vec3 c){ c=max(c,0.); c=c*(1.+c*.12)/(1.+c*.18); return pow(c,vec3(1./2.2)); }`;

const SCREEN = `vec4 screen(vec2 px,vec2 view){ return vec4(px/view*vec2(2,-2)+vec2(-1,1),0,1); }`;

// Where a point of a piece is right now, and whether it is raw clay.
const PIECE = `
layout(location=0) in vec4 a;
uniform vec2 uView,uAt; uniform float uR; uniform mat3 uTurn[PIECES]; uniform vec4 uCentre[PIECES],uMove[PIECES];
struct Spot { vec3 p; float air; };
Spot spot(){
  int id=int(a.w); float r=length(a.xy), s=slope(min(r,.93)); vec2 out_=r>1e-4?a.xy/r:vec2(0);
  vec3 n=normalize(vec3(-s*out_,1.)), p=vec3(a.xy,hgt(r));
  float thick=uCentre[id].w>.5?.045:.15; if(a.z>1.5) p-=r>.985?vec3(out_*.03,thick):n*thick*vec3(.55,.55,1.);
  vec3 c=uCentre[id].xyz; p=uTurn[id]*(p-c)+c+uMove[id].xyz;
  return Spot(p,uMove[id].w);
}`;

export const SHADERS = {
  quad: `${HEAD} layout(location=0) in vec2 a; out vec2 uv; void main(){ uv=a*.5+.5; gl_Position=vec4(a,0,1); }`,

  copy: `${HEAD} in vec2 uv; uniform sampler2D uTex; out vec4 o; void main(){ o=texture(uTex,uv); }`,

  // Tiling noise for everything: crackle lines, coarse, fine and middle noise.
  // Why the distance to a border needs two rounds: https://iquilezles.org/articles/voronoilines/
  noise: `${HEAD} in vec2 uv; out vec4 o;
  uint hash(uvec2 p){ p=p*uvec2(1664525u,22695477u)+uvec2(1013904223u,1u); uint h=p.x^(p.y*2654435769u); h^=h>>15; h*=2246822519u; h^=h>>13; h*=3266489917u; h^=h>>16; return h; }
  float rnd(ivec2 p,int n){ p=((p%n)+n)%n; return float(hash(uvec2(p)+uvec2(n)*7u))/4294967295.; }
  float value(vec2 p,int n){ ivec2 i=ivec2(floor(p)); vec2 f=fract(p); f=f*f*f*(f*(f*6.-15.)+10.); return mix(mix(rnd(i,n),rnd(i+ivec2(1,0),n),f.x),mix(rnd(i+ivec2(0,1),n),rnd(i+1,n),f.x),f.y); }
  float cloud(vec2 u,int n){ float a=.5,s=0.; for(int k=0;k<5;k++){ s+=a*value(u*float(n),n); a*=.5; n*=2; } return s/.97; }
  vec2 seed(ivec2 cell,int n){ return vec2(cell)+vec2(rnd(cell,n),rnd(cell.yx+37,n))*.92+.04; }
  // How far it is to the border of the cell: first whose cell this is, then the nearest line halfway to a neighbour.
  float cells(vec2 u,int n){
    vec2 p=u*float(n), mine=vec2(9); ivec2 at=ivec2(floor(p)), own=at; float border=9.;
    for(int k=0;k<9;k++){ ivec2 c=at+ivec2(k%3,k/3)-1; vec2 s=seed(c,n)-p; if(length(s)<length(mine)){ mine=s; own=c; } }
    for(int k=0;k<25;k++) if(k!=12){ vec2 s=seed(own+ivec2(k%5,k/5)-2,n)-p; border=min(border,(dot(s,s)-dot(mine,mine))/(2.*distance(s,mine))); }
    return border;
  }
  void main(){
    vec2 w=uv+(vec2(cloud(uv,9),cloud(uv+.37,9))-.5)*.045;
    float a=cells(w,13), b=cells(w+.21,31), keep=smoothstep(.42,.62,cloud(uv+.6,6));
    float crackle=max((1.-smoothstep(.0,.030,a))*(.55+.45*cloud(uv+.1,20)),(1.-smoothstep(.0,.055,b))*.55*keep);
    o=vec4(crackle,cloud(uv,5),cloud(uv+.5,96),cloud(uv+.23,24));
  }`,

  // Distance to the nearest crack, less half the width of its gold: old ones in red, the newest in green.
  // Blue: plain distance to the newest.
  seamV: `${HEAD} layout(location=0) in vec2 q; layout(location=1) in vec4 s; layout(location=2) in vec2 e; out vec2 p; flat out vec4 S; flat out vec2 E;
  void main(){ p=q; S=s; E=e; gl_Position=vec4(q/1.06,0,1); }`,
  seamF: `${HEAD} in vec2 p; flat in vec4 S; flat in vec2 E; out vec4 o;
  void main(){ vec2 d=S.zw-S.xy; float t=clamp(dot(p-S.xy,d)/max(dot(d,d),1e-7),0.,1.); float r=length(p-S.xy-d*t), v=r-mix(E.x,E.y,t); o=clamp((vec4(v,v,r,1)+.03)/.18,0.,1.); }`,

  // Shadows: red is what stands on the table, green also what is in the air.
  shadowV: `${HEAD} ${PROFILE} ${SCREEN} ${PIECE} uniform float uWhole; flat out float vAir;
  void main(){
    Spot s=spot(); vAir=s.air; vec2 px;
    if(uWhole>.5) px=a.xy*vec2(.95,.90)+vec2(.10,.30)+vec2(.10,.10)*step(.3,length(a.xy));
    else px=s.p.xy*.99+vec2(.05,.14)+vec2(.42,.50)*(max(0.,s.p.z-.1)*.30+.03);
    gl_Position=screen(uAt+px*uR,uView);
  }`,
  shadowF: `${HEAD} flat in float vAir; out vec4 o; void main(){ o=vec4(1.-smoothstep(.05,.35,vAir),1.-.35*smoothstep(.2,1.2,vAir),0,1); }`,
  blur: `${HEAD} in vec2 uv; uniform sampler2D uTex; uniform vec2 uStep; out vec4 o;
  void main(){ vec4 s=vec4(0); float w=0.; for(int i=-3;i<=3;i++){ float x=float(i)*2.-.5*sign(float(i)), g=exp(-x*x/18.); s+=g*texture(uTex,uv+uStep*x); w+=g; } o=s/w; }`,

  // The bare table with the light on it, and the tear. Drawn only when one of them changes.
  ground: `${HEAD} in vec2 uv; out vec4 o; uniform sampler2D uNoise; uniform vec2 uView,uTearAt,uTearN; uniform float uGap,uScale,uSpan,uCurve[33]; ${ROOM}
  float curve(float al){
    float t=clamp(al/uSpan+.5,0.,.9999)*31.+.5; int i=int(t); float f=fract(t);
    return uCurve[i]*.5*(1.-f)*(1.-f)+uCurve[i+1]*(.5+f*(1.-f))+uCurve[min(i+2,32)]*.5*f*f;
  }
  void main(){
    vec2 x=vec2(uv.x,1.-uv.y)*uView, at=x; float gap=0.,fringe=0.,deepness=0.;
    if(uGap>.05){
      vec2 q=x-uTearAt, along=vec2(-uTearN.y,uTearN.x); float al=dot(q,along), lean=(curve(al+3.)-curve(al-3.))/6., even=1./sqrt(1.+lean*lean);
      float raw=(dot(q,uTearN)-curve(al))*even;
      float rag=(texture(uNoise,vec2(al*.0011,.31)).a-.5)*uScale*16.+(texture(uNoise,vec2(al*.0052,.77)).a-.5)*9.;
      float s=raw+rag, h=uGap*.5; at=x-uTearN*sign(s)*h;
      float d=abs(s)-h, fuzz=(texture(uNoise,vec2(al*.021,s*.012)).b-.5)*3.; gap=smoothstep(.6,-.6,d+fuzz*.35);
      float wide=(2.2+7.*smoothstep(.35,.75,texture(uNoise,vec2(al*.004,sign(s)*.2+.1)).a))*min(1.,uGap/9.);
      fringe=smoothstep(wide+1.2,wide-1.2,d+fuzz*1.1)*(1.-gap);
      deepness=smoothstep(uGap*1.05,0.,h-s*(dot(uTearN,KEY.xy)>0.?1.:-1.));
    }
    vec4 n=texture(uNoise,at*.0021), f=texture(uNoise,at.yx*vec2(.0063,.0049)+.3), g=texture(uNoise,at*.013);
    vec3 paper=mix(vec3(.470,.492,.424),vec3(.092,.080,.058),uNight);
    // Window light: four panes, leaning, soft with distance. At night the pool under the lamp.
    float unit=min(uView.x,uView.y*.95); vec2 p=(x-uView*vec2(.40,.36))/unit; p=vec2(p.x+p.y*.42,p.y*1.02-p.x*.16);
    float day=panes(p*1.25,vec2(.50,.52),.15)*.24+.06*(1.-length(p));
    float lamp=2.5*exp(-dot(p,p)*3.4)-.28;
    float light=1.+mix(day,lamp,uNight);
    vec3 c=paper*light*mix(vec3(1),mix(vec3(1.02,1.,.96),vec3(1.12,.94,.74),uNight),clamp((light-1.)*4.,0.,1.));
    c*=1.+(n.g-.5)*.08+(f.b-.5)*.10+(g.b-.5)*.08; c*=1.+.05*smoothstep(.70,.86,texture(uNoise,at*vec2(.0031,.017)+.11).b);
    c=mix(c,mix(vec3(.86,.87,.81),vec3(.32,.28,.21),uNight)*light*(.90+.28*(g.b-.5)+.2*(f.b-.5)),fringe*.92);
    c=mix(c,mix(vec3(.060,.066,.056),vec3(.010,.009,.007),uNight)*(1.-.62*deepness)*(1.+(g.b-.5)*.3),gap);
    o=vec4(sqrt(clamp(c,0.,1.)),1.-gap);
  }`,

  // The table as it is now: ground times shadows.
  floor: `${HEAD} in vec2 uv; out vec4 o; uniform sampler2D uGround,uNear,uFar; ${ROOM}
  void main(){
    vec4 g=texture(uGround,uv); vec3 c=g.rgb*g.rgb; float a=texture(uNear,uv).r, b=texture(uFar,uv).g;
    c*=1.-.46*a*g.a; c*=1.-.50*b*(.4+.6*g.a); c+=vec3(.004,.002,.0)*b; o=vec4(enc(c),1);
  }`,

  // Ink on the paper, and the lacquer hoop around the leader. Both multiply what is under them.
  markV: `${HEAD} layout(location=0) in vec2 a; uniform vec2 uView,uAt; uniform float uR; out vec2 p; ${SCREEN} void main(){ p=a*1.75; gl_Position=screen(uAt+p*uR,uView); }`,
  stain: `${HEAD} in vec2 p; out vec4 o; uniform sampler2D uNoise; uniform float uTerm,uGrow,uFade,uSeed; ${PIGMENT}
  void main(){
    float th=atan(p.y,p.x); vec4 n=texture(uNoise,p*.17+uSeed*.31), f=texture(uNoise,p*.16+uSeed*.17);
    float d=length(p*vec2(1.,1.12)+vec2(-.12,-.10))+(n.g-.5)*1.5+(f.a-.5)*.20+.07*sin(th*3.+uSeed), edge=1.30*uGrow;
    float wet=smoothstep(edge+.012,edge-.03,d), rim=smoothstep(.11,.0,edge-d)*wet, feather=smoothstep(edge+.16,edge,d+(f.b-.5)*.5)*.22;
    vec3 c=exp(-pigment(uTerm)*(wet*(.60+.30*(f.a-.3))+rim*.38+feather*(1.-wet))*uFade); o=vec4(pow(c,vec3(1./2.2)),1);
  }`,
  hoop: `${HEAD} in vec2 p; out vec4 o; uniform float uPx,uA; ${ROOM}
  void main(){
    float r=length(p*vec2(1.,1.02)), w=.020, d=w-abs(r-1.085), in_=smoothstep(-uPx,uPx,d)*uA; float b=clamp(d/w,0.,1.);
    float sh=smoothstep(.055,.0,abs(length(p*vec2(1.,1.02)-vec2(.015,.03))-1.085))*.30*uA;
    float lit=.65+.55*smoothstep(-.4,1.,dot(normalize(p),normalize(vec2(-.5,-.6)))); vec3 c=vec3(.40,.028,.020)*lit*skyLight()*(.7+.5*b);
    c+=keyLight()*.5*pow(b,3.)*smoothstep(.75,1.,dot(normalize(p),normalize(vec2(-.5,-.6)))); float al=max(in_,sh*(1.-in_)); o=vec4(mix(vec3(.05),enc(c),in_/max(al,.001))*al,al);
  }`,

  // The outer wall of a whole bowl, seen below the lip. x: angle, y: 0 at the lip to 1 at the foot.
  wallV: `${HEAD} layout(location=0) in vec2 a; uniform vec2 uView,uAt; uniform float uR,uWall; out vec2 w; ${PROFILE} ${SCREEN}
  void main(){
    w=a; float up=1.-a.y, r=mix(.50,1.,pow(max(up,.0001),.20)); vec2 p=vec2(cos(a.x)*r,sin(a.x)*r*SQUASH+a.y*.35*uWall);
    gl_Position=screen(uAt+p*uR,uView);
  }`,
  wallF: `${HEAD} in vec2 w; out vec4 o; uniform sampler2D uNoise; uniform vec3 uTint; uniform float uSeed,uDim; ${PROFILE} ${PIGMENT} ${ROOM}
  void main(){
    float up=1.-w.y; vec4 n=texture(uNoise,vec2(w.x*.19,w.y*.2)+uSeed*.137); vec3 alb=uTint*(1.+(n.g-.5)*.12);
    float line=smoothstep(.030,.016,abs(w.y-.17+(n.a-.5)*.03))*.75+smoothstep(.018,.008,abs(w.y-.245+(n.a-.5)*.03))*.45; alb*=exp(-pigment(0.)*line*(.6+n.a*.6));
    float side=dot(vec2(cos(w.x),sin(w.x)),normalize(vec2(-.5,-.6))), foot=smoothstep(.0,.55,up);
    vec3 c=alb*(skyLight()*mix(.24,.60,foot)*(.78+.22*side)+keyLight()*.42*max(side+.12,0.)*foot+mix(vec3(.11,.115,.095),vec3(.03,.02,.012),uNight)*(1.-foot));
    c+=keyLight()*.13*smoothstep(.10,.0,abs(w.y-.30))*smoothstep(.0,.5,-cos(w.x))*smoothstep(1.2,.3,abs(w.x-2.45)); c*=1.-uDim*.10; o=vec4(enc(c),1);
  }`,

  bowlV: `${HEAD} ${PROFILE} ${SCREEN} ${PIECE} out vec2 vp; flat out float vRaw,vChip; flat out mat3 vTurn;
  void main(){
    Spot s=spot(); vp=a.xy; vRaw=step(.5,a.z); vChip=uCentre[int(a.w)].w; vTurn=uTurn[int(a.w)];
    vec2 q=project(s.p)/(1.-s.air*.165); gl_Position=screen(uAt+q*uR,uView); gl_Position.z=clamp(.6-s.p.z*.35,-1.,1.);
  }`,
  bowlF: `${HEAD} in vec2 vp; flat in float vRaw,vChip; flat in mat3 vTurn; out vec4 o;
  uniform sampler2D uNoise,uSeams; uniform vec4 uStroke[36]; uniform vec3 uTint,uPool; uniform vec2 uHit;
  // uOpen: lying in pieces. uCrack: the hairline of the first instant. uLacquer, uGold, uShine: the repair.
  uniform float uOpen,uCrack,uLacquer,uGold,uShine,uInk,uInkTerm,uRipple,uPx,uSeed,uDim; ${PROFILE} ${PIGMENT} ${ROOM}
  const float TAU=6.2831853;

  // One painted stroke for a log entry. Every colour has its own shape, so colour is never the only sign.
  float stroke(float u,float w,vec4 q,float r,out float edge){
    float tip=.02, half_=.047*(.86+.30*q.w), v=clamp((u-tip)/(1.-tip),0.,1.), kind=mod(q.x,5.);
    float body=half_*1.12*sqrt(clamp(1.-pow(clamp(1.-v/.30,0.,1.),2.2),0.,1.))*(1.-.86*pow(smoothstep(.26,1.06,v),1.25))*(.93+.14*texture(uNoise,vec2(u*.35+q.w*5.,q.w)).g);
    if(kind>3.5) body=max(half_*1.05*sqrt(clamp(1.-pow((v-.24)/.24,2.),0.,1.)),half_*.72*sqrt(clamp(1.-pow((v-.72)/.17,2.),0.,1.)));
    edge=body-abs(w); if(kind>.5&&kind<1.5) edge=min(edge,abs(w+.001)-.0085*smoothstep(.05,.2,v));
    if(kind>1.5&&kind<2.5) edge=min(edge,.0125-abs(edge-.0095)); if(kind>2.5&&kind<3.5) edge=min(edge,abs(fract(v*3.2+.1)-.5)*.085-.0095);
    return smoothstep(-uPx*.9,uPx*.9,edge)*step(tip,u)*smoothstep(1.,.985,u);
  }
  float seam(vec2 su,int c){ return texture(uSeams,su)[c]; }
  vec2 across(vec2 su,int c){ vec2 e=vec2(.005,0), g=vec2(seam(su+e.xy,c)-seam(su-e.xy,c),seam(su+e.yx,c)-seam(su-e.yx,c)); float l=length(g); return l>1e-4?g/l:vec2(0); }

  void main(){
    vec2 p=vp; float r=length(p), th=atan(p.y,p.x); vec2 rh=r>1e-4?p/r:vec2(0);
    float cs=cos(uSeed*2.1), sn=sin(uSeed*2.1); vec2 tu=mat2(cs,sn,-sn,cs)*p*.235+vec2(uSeed*.317,uSeed*.173);
    vec4 N=texture(uNoise,tu), N2=texture(uNoise,tu*3.1+.4); vec2 su=p/2.12+.5; vec4 S=texture(uSeams,su)*.18-.03;
    if(vRaw>.5){ // the raw clay inside the wall
      vec3 c=vec3(.80,.755,.665)*(.62+.5*N2.b)*(skyLight()*.62+keyLight()*.20); o=vec4(enc(c),1); return;
    }
    float s=slope(r), h=hgt(r); vec2 mic=vec2(texture(uNoise,tu*1.7+.1).g-.5,texture(uNoise,tu*1.7+.6).g-.5)*.11*smoothstep(1.,.88,r);
    s+=.016*sin(r*74.+N.g*5.); vec3 n=normalize(vec3(-s*rh+mic,1.));

    // Glaze: thin and warm at the lip, thick and cool in the well.
    vec3 alb=mix(uTint,uPool,smoothstep(.80,.08,r)*.62); alb*=1.+(N.g-.5)*.07; alb=mix(alb,vec3(.70,.58,.43),smoothstep(.950,.962,r)*smoothstep(1.,.975,r)*.34*(.4+N.a));
    alb*=1.-smoothstep(.80,.86,texture(uNoise,tu*2.3+.7).b)*.16;

    vec3 ab=vec3(0); float rr=r+(sin(th*3.+uSeed*1.7)*.6+sin(th*7.-uSeed)*.4)*.005, ring=floor((rr-.418)/.150);
    if(ring>=0.&&ring<3.){
      float a=fract(th/TAU+.25), seg=floor(a*12.), u=fract(a*12.); vec4 q=uStroke[int(ring*12.+seg)]; float w=rr-.493-ring*.150+(q.w-.5)*.010+(u-.5)*.034, edge;
      float cov=stroke(u,w,q,r,edge), br=texture(uNoise,vec2(u*.07+q.w*3.7,w*1.9+q.w)).b, dry=texture(uNoise,vec2(u*.25+q.w*2.1,w*5.5+q.w)).a;
      cov*=mix(1.,smoothstep(.38,.58,br*.6+dry*.45),smoothstep(.60,1.,u)*.8);
      float pool=.72+.42*smoothstep(.013,.0,edge)+.24*smoothstep(.7,.1,u)+(br-.5)*.85+(N.a-.5)*.5;
      cov*=smoothstep(q.z*1.3,q.z*1.3-.28+br*.12,u); ab+=pigment(q.x)*cov*pool*q.y;
    }
    float rl=r+(sin(th*2.+uSeed)*.5+sin(th*5.+uSeed*2.3)*.3+sin(th*9.-uSeed)*.2)*.0045;
    ab+=pigment(0.)*(smoothstep(.0095+uPx*.6,.0095-uPx*.6,abs(rl-.897))*.62*(.65+N2.a*.7)+smoothstep(.0035+uPx*.6,.0035-uPx*.6,abs(rl-.868))*.35*(.5+N2.a));
    alb*=exp(-ab);
    float ck=N.r*(.45+.55*smoothstep(.98,.2,r)); alb*=1.-ck*vec3(.12,.135,.14);

    // Light from the window, the shadow of the lip in the well, and light thrown back by the glaze.
    vec3 nn=normalize(vTurn*n); float flat_=smoothstep(0.,.45,uOpen);
    float run=D+.02-h, pen=.05+run*.42, sun=1.-smoothstep(.93-pen,.93+pen*.75,length(p+KEY.xy/KEY.z*run)); sun=mix(sun,.86,flat_);
    float ao=mix(mix(.27,1.,pow(clamp(h/D,0.,1.),.52)),.92,flat_*.8);
    vec3 amb=mix(vec3(.50,.52,.53),vec3(.66,.68,.68),nn.z)*ao*skyLight(), c=alb*(amb*.86+uTint*.17*(1.-ao)*vec3(1.05,1.,.93)*skyLight()+keyLight()*max(dot(nn,KEY),0.)*sun*.90);
    vec3 R=vec3(2.*nn.z*nn.xy,2.*nn.z*nn.z-1.); float F=.045+.955*pow(1.-clamp(nn.z,0.,1.),5.);
    c+=keyLight()*window(R,.10+N.g*.05+.75*smoothstep(.925,.965,r))*(.40+F*2.)*mix(1.,.6,ck); c+=vec3(.86,.93,.95)*skyLight()*F*.35*smoothstep(0.,.4,R.z);

    if(uInk>.01){ // the leader's well holds the ink; a ring runs out when an entry lands
      float lv=.352*uInk, iw=smoothstep(lv+uPx,lv-uPx,r+(N.g-.5)*.02), wave=(r-uRipple*.42)/.045, wob=uRipple<1.?sin(wave*2.6)*exp(-wave*wave)*(1.-uRipple)*.42:0.;
      vec3 m=normalize(vec3(-rh*smoothstep(lv-.035,lv,r)*.75+mic*.25-rh*wob,1.)), Q=vec3(2.*m.z*m.xy,2.*m.z*m.z-1.);
      vec3 ink=exp(-pigment(uInkTerm)*mix(1.02,1.50,smoothstep(lv,lv-.16,r)))*.74*(.62+.38*smoothstep(-.32,.36,dot(p,vec2(.64,.77))))*mix(vec3(1),vec3(.62,.5,.4),uNight);
      vec2 wp=mat2(.90,.43,-.43,.90)*(p+(vec2(N.g,N.a)-.5)*.05+rh*wob*.10-vec2(-.085,-.115)*uInk)/max(uInk,.1);
      ink+=vec3(.9,.95,1.)*keyLight()*mix(panes(wp*6.,vec2(.72,.80),.12),smoothstep(.13,.05,length(wp))*1.4,uNight)*.42+max(wob,0.)*.10; c=mix(c*(1.-.30*smoothstep(lv+.06,lv,r)*uInk),ink,iw);
    }
    // Where it broke the glaze has flaked off the clay.
    if(uOpen>.004){ float fl=smoothstep(.016,.007,S.b-(N2.b-.42)*.045-(N2.a-.5)*.02)*smoothstep(0.,.08,uOpen)*(1.-vChip*.85); c=mix(c,vec3(.88,.835,.74)*(.72+.5*(N2.b-.3))*(amb*.8+keyLight()*max(dot(nn,KEY),0.)*.75),fl); }
    float from=length(p-uHit);
    if(uCrack>0.){ float k=smoothstep(.0055+uPx*.7,.0055-uPx*.7,S.b)*step(from,uCrack*2.4)*(1.-smoothstep(.0,.5,uGold*2.35-from)); c=mix(c,vec3(.05,.045,.04),k*.85); }

    float wv=.0165*(.82+.55*N.a);
    if(uLacquer>0.){ float k=smoothstep(wv*.74+uPx,wv*.74-uPx,S.g)*smoothstep(0.,.12,uLacquer*2.4-from); float gl=pow(max(dot(normalize(vec3(across(su,1)*.8,1.)),KEY),0.),12.); c=mix(c,vec3(.055,.017,.012)+keyLight()*gl*.22,k*.94); }
    // Gold: old seams thin and dark, the new one thick. Its front is a bright bead running away from the impact.
    float front=uGold*2.35-from, grow=clamp(front*7.,0.,1.), bead=exp(-pow(front/.085,2.))*step(-.03,front)*(1.-step(.999,uGold));
    float g1=wv*.80-S.r, g2=wv*1.06*grow*(1.+bead*.7)-S.g-(1.-step(.001,grow)), ga=max(g1,g2);
    if(ga>-.05){
      float e=uPx*.85, cov=smoothstep(-e,e,ga), fresh=step(g1,g2); c*=mix(vec3(1),vec3(.50,.40,.33),smoothstep(-.0095-e,-.001,ga)*.55*(1.-cov));
      vec2 gr=across(su,fresh>.5?1:0); float prof=smoothstep(.022,.0,ga), liquid=fresh*(1.-smoothstep(.0,.9,front))*(1.-step(.999,uGold));
      vec3 gn=normalize(vTurn*normalize(vec3(-s*rh*.75+gr*prof*1.05+((vec2(N2.a,N2.g)-.5)*.75+(vec2(texture(uNoise,tu*7.).b,texture(uNoise,tu*7.+.5).b)-.5)*.55)*(1.-liquid*.8),1.)));
      vec3 GR=vec3(2.*gn.z*gn.xy,2.*gn.z*gn.z-1.); float sky=smoothstep(-.2,1.,dot(GR,normalize(vec3(-.55,-.65,.55))));
      vec3 gold=vec3(.90,.555,.155)*(.16+.95*sky*sky*mix(.55,1.,sun)+.18*max(dot(gn,KEY),0.))*mix(vec3(1),vec3(.95,.78,.62),uNight); gold+=vec3(1.,.80,.42)*pow(max(dot(GR,KEY),0.),14.)*1.15*mix(.35,1.,sun);
      gold*=.86+.32*texture(uNoise,tu*9.).b; gold*=mix(.52,1.,fresh);
      gold+=vec3(1.,.70,.28)*(bead*1.5+liquid*.28)*fresh; float sw=(dot(p,vec2(.62,.78))+1.15-uShine*2.5)/.16; gold+=vec3(1.,.86,.55)*exp(-sw*sw)*.95*fresh*step(.001,uShine)*(1.-step(.999,uShine)); c=mix(c,gold,cov);
    }
    c=mix(c,vec3(dot(c,vec3(.3,.55,.15)))*vec3(.95,.97,.94),uDim*.35); c*=1.-uDim*.10; o=vec4(enc(c),1);
  }`,

  // Messages: a stroke of paint for an entry, a clear drop for an answer.
  dropV: `${HEAD} layout(location=0) in vec2 a; uniform vec2 uView,uDir; uniform vec3 uP; uniform float uKind; out vec2 q,qw,su; ${SCREEN}
  void main(){ q=uKind>.5?a*vec2(3.2,1.9)-vec2(1.35,0.):a*2.1; qw=vec2(q.x*uDir.x-q.y*uDir.y,q.x*uDir.y+q.y*uDir.x); vec2 px=uP.xy+qw*uP.z; su=vec2(px.x/uView.x,1.-px.y/uView.y); gl_Position=screen(px,uView); }`,
  dropF: `${HEAD} in vec2 q,qw,su; out vec4 o; uniform sampler2D uTex,uNoise; uniform vec2 uView,uDir; uniform vec3 uP; uniform float uKind,uTerm,uA; ${PIGMENT}
  float leaf(vec2 p){ float v=(1.15-p.x)/4.6, w=1.02*sqrt(clamp(1.-pow(clamp(1.-v/.30,0.,1.),2.2),0.,1.))*(1.-.90*pow(smoothstep(.26,1.06,v),1.25)); return min(w-abs(p.y+(v-.4)*.28),min(v*4.6,(1.-v)*4.6)); }
  void main(){
    float e=.8/uP.z; vec3 dark=vec3(.10,.13,.12);
    if(uKind>.5){
      float s=leaf(q), in_=smoothstep(-e,e,s); vec2 so=vec2(dot(qw-vec2(.22,.30),uDir),dot(qw-vec2(.22,.30),vec2(-uDir.y,uDir.x))); float sh=smoothstep(-.35,.55,leaf(so))*.26;
      float st=texture(uNoise,vec2(q.x*.012+uP.z,q.y*.055)).b-.5; vec3 c=pow(exp(-pigment(uTerm)*(1.12+.34*smoothstep(.28,.0,s)+st*.6+.10*q.x)),vec3(1./2.2));
      c+=.22*smoothstep(.26,.06,length((qw-vec2(-.22,-.30))*vec2(1.,1.3))); float al=max(in_,sh*(1.-in_)); o=vec4(mix(dark,c,in_)*al,al)*uA; return;
    }
    float d=length(q), in_=smoothstep(1.+e,1.-e,d), sh=smoothstep(1.35,.65,length(qw-vec2(.20,.26)))*.22; vec3 bg=texture(uTex,su-qw*uP.z*.55/uView*vec2(1,-1)).rgb;
    vec3 c=bg*(.95+.42*smoothstep(.0,1.1,dot(qw,vec2(.62,.74)))*smoothstep(1.,.7,d))-.12*smoothstep(.55,1.,d)*smoothstep(.35,-.6,dot(qw,vec2(.6,.7)));
    c+=.45*smoothstep(.26,.10,length((qw-vec2(-.30,-.38))*vec2(1.,1.25))); float al=max(in_,sh*(1.-in_)); o=vec4(mix(dark,c,in_)*al,al)*uA;
  }`,
};
