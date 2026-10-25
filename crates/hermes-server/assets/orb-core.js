
(()=>{
const{sin,cos,min,max,PI,random,sqrt,abs,floor,hypot}=Math,TAU=PI*2,$=i=>document.getElementById(i),cv=$('c'),x=cv.getContext('2d');
let W,H,cx,cy,R,S=1,px=0,py=0,tx=0,ty=0;
function rs(){const d=min(devicePixelRatio||1,2);W=innerWidth;H=innerHeight;cv.width=W*d;cv.height=H*d;x.setTransform(d,0,0,d,0,0);cx=W/2;cy=H*.46;R=min(W,H)*.26}
addEventListener('resize',rs);rs();
addEventListener('pointermove',e=>{tx=e.clientX/W-.5;ty=e.clientY/H-.5});

/* ---------- state + audio ---------- */
const ST=['idle','listening','thinking','speaking'],SP=[.55,1,2.8,1.5];
let st=0,vi=0,ph=0,lt=0,ac,an,fd,tdd,ms,msrc,mic=0,demo=0,ext=0,man=null,v=.04,B=0,M=0,Tr=0;
const w=[1,0,0,0],C=[255,255,255],f=new Uint8Array(64),td=new Uint8Array(64);
function ens(){if(!ac){ac=new(window.AudioContext||window.webkitAudioContext)();an=ac.createAnalyser();an.fftSize=256;an.smoothingTimeConstant=.8;fd=new Uint8Array(128);tdd=new Uint8Array(128)}if(ac.state=='suspended')ac.resume()}
function au(t){
 if(man===null&&an&&(mic||demo||ext)){an.getByteFrequencyData(fd);an.getByteTimeDomainData(tdd);let s=0,b=0,m=0,r=0;
  for(let i=0;i<64;i++){f[i]=fd[i];td[i]=tdd[i];const q=fd[i]/255;s+=q;i<9?b+=q:i<32?m+=q:r+=q}
  v+=(s/64*2.4-v)*.25;B=b/9;M=m/23;Tr=r/32;return}
 const g=man!==null?man:[.04+.02*sin(t*2),.14+.06*sin(t*4.5)+.03*cos(t*11),.2+.1*sin(t*9)*cos(t*4),.08+.45*max(0,sin(t*6.5)+.6*sin(t*14.2)+.4*cos(t*23))/2*(sin(t*1.4)>-.65?1:.15)][st];
 v+=(g-v)*.18;B=v*(.85+.3*sin(t*5.2));M=v*(.75+.35*cos(t*9.7));Tr=v*(.6+.4*sin(t*15.3));
 for(let i=0;i<64;i++){f[i]=min(255,max(4,v*230*abs(sin(t*7+i*.22)*cos(t*3-i*.1))*(1-i/90)));td[i]=128+v*110*sin(t*14+i*.3)}
}

/* ---------- helpers ---------- */
const c=(a,k=0)=>`rgba(${C[0]+(255-C[0])*k|0},${C[1]+(255-C[1])*k|0},${C[2]+(255-C[2])*k|0},${a})`;
const c2=a=>`rgba(${C[1]|0},${C[2]|0},${C[0]|0},${a})`;
const fq=i=>f[i%64|0]/255;
const dot=(a,b,r,s)=>{x.fillStyle=s;x.beginPath();x.arc(a,b,max(.4,r),0,TAU);x.fill()};
const gl=(a,b,r,k,al)=>{const g=x.createRadialGradient(a,b,0,a,b,r);g.addColorStop(0,c(al,k));g.addColorStop(.4,c(al*.4));g.addColorStop(1,c(0));x.fillStyle=g;x.beginPath();x.arc(a,b,r,0,TAU);x.fill()};
const ring=(r,lw,s,d,al,k)=>{x.save();x.translate(cx,cy);x.rotate(s);x.setLineDash(d||[]);x.strokeStyle=c(al,k);x.lineWidth=lw;x.beginPath();x.arc(0,0,r,0,TAU);x.stroke();x.restore()};
const arc=(r,a0,a1,lw,al,k)=>{x.strokeStyle=c(al,k);x.lineWidth=lw;x.beginPath();x.arc(cx,cy,r,a0,a1);x.stroke()};
const ln=(a,b,d,e,s,lw)=>{x.strokeStyle=s;x.lineWidth=lw;x.beginPath();x.moveTo(a,b);x.lineTo(d,e);x.stroke()};
const P=(a,b,z,rx,ry,s,rz=0)=>{let x1=a*cos(ry)-z*sin(ry),z1=z*cos(ry)+a*sin(ry),y2=b*cos(rx)-z1*sin(rx),z2=z1*cos(rx)+b*sin(rx);if(rz){const q=x1;x1=q*cos(rz)-y2*sin(rz);y2=y2*cos(rz)+q*sin(rz)}const p=4.7/(4.7+z2);return{x:cx+x1*s*p,y:cy+y2*s*p,z:z2,p}};
const fib=n=>Array.from({length:n},(_,i)=>{const y=1-i/(n-1)*2,r=sqrt(1-y*y),a=2.39996*i;return[cos(a)*r,y,sin(a)*r]});
const PS=Array.from({length:300},()=>random()),Pn=fib(240),Q=fib(110),E=[],HX=[];
for(let i=0;i<110;i++)for(let j=i+1;j<110;j++){const a=Q[i],b=Q[j];if(hypot(a[0]-b[0],a[1]-b[1],a[2]-b[2])<.45)E.push([i,j])}
for(let q=-5;q<=5;q++)for(let r=-5;r<=5;r++)if(abs(q+r)<=5){const X=sqrt(3)*(q+r/2),Y=1.5*r;HX.push([X,Y,hypot(X,Y)/9])}
const phi=(1+sqrt(5))/2,nz=sqrt(1+phi*phi),IV=[[0,1,phi],[0,-1,phi],[0,1,-phi],[0,-1,-phi],[1,phi,0],[-1,phi,0],[1,-phi,0],[-1,-phi,0],[phi,0,1],[-phi,0,1],[phi,0,-1],[-phi,0,-1]].map(a=>a.map(q=>q/nz)),IE=[];
for(let i=0;i<12;i++)for(let j=i+1;j<12;j++)if(hypot(IV[i][0]-IV[j][0],IV[i][1]-IV[j][1],IV[i][2]-IV[j][2])<1.2)IE.push([i,j]);

/* ---------- shared state overlay: every orb gets these cues ----------
   listening = ripples contract inward | thinking = orbiting arcs + satellites
   speaking = ripples radiate outward   | idle = faint slow halo            */
function ov(t){
 for(let i=0;i<3;i++){const u=(t*.55+i/3)%1;
  if(w[1]>.02)ring(S*(2.4-1.25*u),1.6,0,[],w[1]*sin(u*PI)*.55,.2);
  if(w[3]>.02)ring(S*(1.15+u*1.15),2,0,[],w[3]*(1-u)*min(.8,.2+v*2),.1);
  if(w[2]>.02){const r=S*(1.5+i*.13);ring(r,2.2,ph*(i%2?-1:1)*1.4+i*2,[r*.7,r*1.4],w[2]*.75,.3)}}
 if(w[2]>.02)for(let i=0;i<3;i++){const a=ph*2.2+i*2.094;dot(cx+cos(a)*S*1.3,cy+sin(a)*S*1.3,4,c(w[2],.8))}
 if(w[0]>.02)ring(S*1.4,1,ph*.1,[2,10],w[0]*.35,0)
}

/* ---------- 20 orbs: [name, [idle, listening, thinking, speaking], draw] ---------- */
const V=[
['JARVIS golden core',['#f59e0b','#22d3ee','#a78bfa','#fde047'],t=>{
 gl(cx,cy,S,.9,.85);const ry=ph*.35+px,rx=ph*.2+py,k=.72+.3*w[3]-.28*w[1];
 for(let i=0;i<170;i++){const[a,b,z]=Pn[i],e=k*(1+fq(i)*.35*(.4+w[3]*1.2)),p=P(a*e,b*e,z*e,rx,ry,S*.9),al=.15+.8*(p.z+1)/2;dot(p.x,p.y,(1.2+PS[i]*2.2)*p.p,i%7?c(al):c(al,.8))}
 [[.82,2.2,.4,28],[.96,1.4,-.65,8],[1.12,3,.25,60],[1.26,1.1,-.3,4]].forEach(([r,lw,s,d],i)=>ring(S*r,lw,ph*s+i,[d*(1+w[0]),d*(.5+w[1]*.5+w[2]*1.5)],.5+.3*w[3],i==2?.5:0));
 for(let i=0;i<64;i++){const a=i/64*TAU-ph*.12,L=3+fq(i)*S*.35*(.15+w[3]*1.2+w[0]*.1),r=S*1.2;ln(cx+cos(a)*r,cy+sin(a)*r,cx+cos(a)*(r+L),cy+sin(a)*(r+L),c(i%4?.4:.9),2)}}],
['Ultron crimson matrix',['#991b1b','#fb923c','#fecaca','#ef4444'],t=>{
 const j=(w[2]+w[3])*v*12,jx=(random()-.5)*j,jy=(random()-.5)*j;gl(cx+jx,cy+jy,S*1.3,.6,.9);
 const ry=-ph*.5+px,rx=ph*.35+py,k=.9-.32*w[1]+.12*w[3],pr=Q.map(([a,b,z],i)=>{const s=k*(1+fq(i%48)**1.6*.6*(w[3]+.3)+w[2]*random()*.1);return P(a*s,b*s,z*s,rx,ry,S)});
 for(const[a,b]of E){const p=pr[a],q=pr[b];if(p.z>-.4&&q.z>-.4)ln(p.x+jx*.4,p.y+jy*.4,q.x,q.y,c(min(.95,(p.z+q.z+1)/3*(.2+v*.9+w[2]*.3))),1.2)}
 for(let i=0;i<24;i++){const a=i/24*TAU+ph*.3,e=fq(i*2),r1=S*(1.02-.3*w[1]+e*.2*w[3]),L=(8+e*45*(.3+w[3])+w[2]*(i%3)*16)*(1-2*w[1]);
  ln(cx+cos(a)*r1,cy+sin(a)*r1,cx+cos(a+.06)*(r1+L),cy+sin(a+.06)*(r1+L),e>.5?c(.9,.6):c(.75),2.5)}}],
['Arc reactor',['#38bdf8','#34d399','#c084fc','#e0f2fe'],t=>{
 gl(cx,cy,S*1.2,1,.9);
 for(let i=0;i<10;i++){const a0=i/10*TAU+ph*.15*(i%2?-1:1),a1=a0+TAU/10*(.74-.32*w[1]),pu=1+fq(i*4)*.2*(.3+2*w[3]),off=(i%2?1:-1)*S*.13*w[2]*sin(ph*1.5),r=S*(.85-.12*w[1]+.06*w[3])+off;
  arc(r,a0,a1,10*pu,.9,.7);arc(S*1.06*pu+off*.5,a0-.03,a1+.03,3,.75,0)}
 const n=[6,3,8,12][st],rr=S*(.42+B*.2+.08*w[3]-.08*w[1]);x.strokeStyle=c(1,.9);x.lineWidth=2.2;x.beginPath();
 for(let i=0;i<=n;i++){const a=i/n*TAU-ph*.5;x[i?'lineTo':'moveTo'](cx+cos(a)*rr,cy+sin(a)*rr)}x.stroke()}],
['Quantum swarm',['#10b981','#60a5fa','#f472b6','#fbbf24'],t=>{
 for(let i=0;i<240;i++){const[a,b,z]=Pn[i],fr=fq(i),m=.8+sin(ph*(.5+PS[i]*1.5)+PS[i]*9)*.2*(1+w[2]),r=m*(1-.5*w[1]+.3*w[3]*(1+fr*1.5))+fr*.3*w[3],fl=1+w[2]*.3,
  p=P(a*r*fl,b*r*(1-.9*w[2]),z*r*fl,sin(ph*.4)*.5*(1-w[2])+w[2]*.9+py,ph*.6+px,S*1.15),al=max(.15,min(1,(p.z+1.3)/2.2));
  dot(p.x,p.y,(1.2+PS[i]*2.2)*p.p*(1+fr*1.6),i%3?c(al):c(al,.7))}}],
['Holo gyroscope',['#a855f7','#22d3ee','#f43f5e','#e879f9'],t=>{
 gl(cx,cy,S*.55,1,.8);
 for(let r=1;r<=8;r++){const rad=S*r/8*(1.15+.2*w[3]),fl=1-.92*w[1],rx=sin(ph*(.3+r*.08)*(r%2?-1:1))*1.3*fl+py,ry=cos(ph*(.4-r*.05)+r)*1.3*fl+px,rz=ph*.1*r;x.beginPath();
  for(let s=0;s<=64;s++){const th=s/64*TAU,wv=1+fq(s+r*5)*.14*(.3+1.8*w[3])+w[1]*.05*sin(th*8-ph*6+r),q=P(cos(th)*wv,sin(th)*wv,0,rx,ry,rad*(1+.04*w[1]*sin(ph*3-r)),rz);s?x.lineTo(q.x,q.y):x.moveTo(q.x,q.y)}
  x.strokeStyle=c(r%2?.65:.85,r%2?0:.4);x.lineWidth=r==8?2.5:1.6;x.stroke()}}],
['Ferrofluid symbiote',['#e2e8f0','#7dd3fc','#c4b5fd','#fda4af'],t=>{
 const sc=S*.9;
 for(let l=3;l>=0;l--){const ls=sc*(.65+l*.16);x.beginPath();
  for(let i=0;i<=120;i++){const a=i/120*TAU,h=w[0]*sin(a*3+ph+l)*.5+w[1]*sin(a*2-ph*1.5)*.4+w[2]*(sin(a*9+ph*3+l)*.5+sin(a*13-ph*4)*.3)+w[3]*(sin(a*6+ph*2+l)*.4+cos(a*11-ph*3)*.3),
   am=.05*w[0]+.03*w[1]+.15*w[2]+(.1+v*.35)*w[3],r=ls*(1+am*h*2+fq(i%48)*.3*w[3]-.07*w[1]);x[i?'lineTo':'moveTo'](cx+cos(a)*r,cy+sin(a)*r)}
  x.closePath();
  if(l){x.strokeStyle=c(.75-l*.18,.3);x.lineWidth=2.2-l*.4;x.stroke()}
  else{const g=x.createRadialGradient(cx-sc*.25,cy-sc*.25,sc*.05,cx,cy,sc*1.1);g.addColorStop(0,'#fff');g.addColorStop(.4,c(1,.55));g.addColorStop(.8,c(.8));g.addColorStop(1,'#0b1220');x.fillStyle=g;x.fill()}}}],
['Geodesic wireframe',['#06b6d4','#4ade80','#e879f9','#fde68a'],t=>{
 const ry=ph*.5+px,rx=ph*.35+py,tw=w[2]*1.7*sin(ph*.8),
 G=(a,b,z,pu)=>{const y=b*pu,q=y*tw;return P(a*pu*cos(q)-z*pu*sin(q),y*(1-.5*w[1]),z*pu*cos(q)+a*pu*sin(q),rx,ry,S*(1+.1*w[3]))};
 x.lineWidth=1.2;x.strokeStyle=c(.55);
 for(let i=1;i<9;i++){const la=(i/9-.5)*PI;x.beginPath();for(let j=0;j<=32;j++){const lo=j/32*TAU,q=G(cos(lo)*cos(la),sin(la),sin(lo)*cos(la),1+fq(i*5+j)*.22*(.3+w[3]*1.5));j?x.lineTo(q.x,q.y):x.moveTo(q.x,q.y)}x.stroke()}
 for(let j=0;j<12;j++){const lo=j/12*PI;x.beginPath();for(let i=0;i<=32;i++){const th=i/32*TAU,q=G(cos(th)*cos(lo),sin(th),cos(th)*sin(lo),1+fq(j*4+i)*.22*(.3+w[3]*1.5));i?x.lineTo(q.x,q.y):x.moveTo(q.x,q.y)}x.stroke()}
 gl(cx,cy,S*.3,.8,.4+w[2]*.3)}],
['Plasma nebula',['#ec4899','#38bdf8','#a3e635','#fb923c'],t=>{
 x.globalCompositeOperation='lighter';
 for(let i=0;i<5;i++){const q=ph*(i%2?-1:1)*(.7+i*.2)+i*1.3,ro=S*(.3*(1-.85*w[1])+.38*w[2]+.22*w[3]*(1+B)+.1),bx=cx+cos(q)*ro,by=cy+sin(q*1.2)*ro*.8,rd=S*(.8+fq(i*10)*.5*w[3]-.2*w[1]),g=x.createRadialGradient(bx,by,rd*.05,bx,by,rd),col=i%2?c:c2;
  g.addColorStop(0,'rgba(255,255,255,.7)');g.addColorStop(.3,col(.45));g.addColorStop(1,col(0));x.fillStyle=g;x.beginPath();x.arc(bx,by,rd,0,TAU);x.fill()}
 for(let i=0;i<6;i++){x.beginPath();const o=i/6*TAU+ph*.4,tw=1+w[2]*2-w[1]*.6;
  for(let r=0;r<S*1.15;r+=8){const u=r/S,a=o+u*2.2*tw+sin(ph*3+u*5)*.35*(.4+w[3]+w[2]);r?x.lineTo(cx+cos(a)*r,cy+sin(a)*r):x.moveTo(cx,cy)}
  x.strokeStyle=c2(.5);x.lineWidth=2.2;x.stroke()}
 x.globalCompositeOperation='source-over'}],
['Synaptic lattice',['#eab308','#2dd4bf','#818cf8','#fb7185'],t=>{
 const ry=ph*.4+px,rx=ph*.25+py,pr=Q.map(([a,b,z],i)=>{const e=(1+fq(i)*.3*(.2+w[3]))*(1-.3*w[1]+.1*w[2]*sin(ph*4+i));return P(a*e,b*e,z*e,rx,ry,S)});
 E.forEach(([a,b],ei)=>{const p=pr[a],q=pr[b];if(p.z<-.6||q.z<-.6)return;ln(p.x,p.y,q.x,q.y,c(max(.08,(p.z+q.z+1.5)/3.2*.55)),1);
  if(ei%17<1+w[1]*3+w[2]*10+w[3]*5){let u=(ph*.8+ei*.37)%1;if(w[1]>.5)u=1-u;dot(p.x+(q.x-p.x)*u,p.y+(q.y-p.y)*u,2.4,c(1,.9))}});
 pr.forEach((p,i)=>{if(p.z>-.6){const on=f[i%64]>140||(w[2]>.5&&sin(i*12.9+floor(t*9)*7.3)>.8);dot(p.x,p.y,(on?3.4:1.8)*p.p,on?'#fff':c(.85,.3))}})}],
['Acoustic harmonics',['#cbd5e1','#38bdf8','#c084fc','#ffffff'],t=>{
 x.beginPath();for(let i=0;i<=180;i++){const a=i/180*TAU,wv=(td[i%64]-128)/128*S*.3*(.3+w[3]),r=S*(1-.15*w[1])+wv*sin(a*2+ph*3);x[i?'lineTo':'moveTo'](cx+cos(a)*r,cy+sin(a)*r)}
 x.closePath();x.strokeStyle=c(.9,.5);x.lineWidth=2.2;x.stroke();
 x.save();x.beginPath();x.arc(cx,cy,S*.96,0,TAU);x.clip();
 for(let l=0;l<7;l++){const off=(l-3)*S*.14*(1-.85*w[1]);x.beginPath();
  for(let X=cx-S;X<=cx+S;X+=5){const n=(X-cx)/S,env=cos(n*PI/2),fr=3.5+l*.6,am=S*(.05+v*.55)*env*(w[0]*.5+w[3]+w[1]*.5),y=cy+off+sin(n*fr+ph*(4+l))*am+w[2]*sin(n*fr*2.3+ph*5)*cos(n*7-ph*3+l)*S*.2*env;X==cx-S?x.moveTo(X,y):x.lineTo(X,y)}
  x.strokeStyle=c(l==3?1:.75-abs(l-3)*.15,l==3?.6:.2);x.lineWidth=l==3?2.5:1.3;x.stroke()}
 x.restore()}],
['DNA helix',['#34d399','#60a5fa','#f59e0b','#f472b6'],t=>{
 const rx=py*.5+.15,ry=px*.5,L=[[],[],[]];
 for(let s=0;s<3;s++){const al=s<2?1:w[2],pp=s?s==1?PI-w[2]*1.05:4.19:0;if(al<.03)continue;x.beginPath();
  for(let i=0;i<=80;i++){const u=i/80*2-1,rr=(.45*(1-.4*w[1])+.12*w[3]+fq(i)*.3*w[3])*(1-.25*u*u),a=u*(2.4+2.4*w[1])*PI+ph*1.2+pp,q=P(cos(a)*rr,u*1.2,sin(a)*rr,rx,ry,S);L[s].push(q);i?x.lineTo(q.x,q.y):x.moveTo(q.x,q.y)}
  x.strokeStyle=c(.7*al,s*.25);x.lineWidth=2.2;x.stroke();L[s].forEach((q,i)=>i%4||dot(q.x,q.y,(2.5+q.z*2)*q.p,c(al*.9,.6)))}
 for(let i=0;i<=80;i+=5)ln(L[0][i].x,L[0][i].y,L[1][i].x,L[1][i].y,c(.25+.3*w[3]),1)}],
['Sonar radar',['#22c55e','#06b6d4','#ef4444','#facc15'],t=>{
 const a=ph*.9,wd=.12+.8*w[1];gl(cx,cy,S*1.1,0,.12);
 for(let i=1;i<=4;i++)ring(S*i*.26*(1+fq(i*8)*.44*w[3]),1.2,0,[],.35,0);
 ln(cx-S*1.05,cy,cx+S*1.05,cy,c(.25),1);ln(cx,cy-S*1.05,cx,cy+S*1.05,c(.25),1);
 const g=x.createConicGradient(a,cx,cy);g.addColorStop(0,c(0));g.addColorStop(1-wd,c(0));g.addColorStop(1,c(.55+.2*w[2],.3));x.fillStyle=g;x.beginPath();x.arc(cx,cy,S*1.05,0,TAU);x.fill();
 ln(cx,cy,cx+cos(a)*S*1.05,cy+sin(a)*S*1.05,c(1,.6),2.5);
 for(let i=0;i<26;i++){const ang=PS[i]*TAU,rd=S*(.15+PS[i+30]*.85),fa=1-(((a-ang)%TAU)+TAU)%TAU/TAU;dot(cx+cos(ang)*rd,cy+sin(ang)*rd,2+3*w[2],c(fa*(.15+.85*w[2]+.4*w[3]),.5))}}],
['Atomic orbitals',['#60a5fa','#2dd4bf','#f97316','#e879f9'],t=>{
 gl(cx,cy,S*.5,.8,.9);const fl=1-.8*w[1],rr=S*(1.1+.25*w[3])*(1-.3*w[1]),
 T=(o,th)=>P(cos(th),sin(th)*.45,0,[.9,.2,-.7][o]*fl+py+w[2]*sin(ph*.7+o*2)*1.3,o*1.05+px+sin(ph*.2+o)*.4,rr);
 for(let o=0;o<3;o++){x.beginPath();for(let i=0;i<=60;i++){const q=T(o,i/60*TAU);i?x.lineTo(q.x,q.y):x.moveTo(q.x,q.y)}x.strokeStyle=c(.35+.2*w[3]);x.lineWidth=1.3;x.stroke();
  for(let k=0;k<14;k++){const q=T(o,ph*(1.1+o*.35)+o*2.1-k*.09);dot(q.x,q.y,(3+fq(o*9+k)*7*w[3]+w[2]*2)*(1-k/16)*q.p,k?c(1-k/16):c(1,.8))}}}],
['Hex shield dome',['#38bdf8','#4ade80','#fbbf24','#f87171'],t=>{
 const hs=S*1.05/9.2*(1-.05*w[1]);x.save();x.translate(cx,cy);x.rotate(sin(ph*.15)*.3);
 HX.forEach(([hx,hy,d],i)=>{const br=.1+w[0]*.25*(.5+.5*sin(t*2-d*3))+w[1]*max(0,sin(d*9+t*5))*.7+w[3]*max(0,sin(d*9-t*7))*(.3+v*1.5)+w[2]*(sin(i*12.9+floor(t*9)*7.3)>.6?.9:.05);
  x.beginPath();for(let k=0;k<6;k++){const a=k/6*TAU+PI/6,X=hx*hs+cos(a)*hs*.92,Y=hy*hs+sin(a)*hs*.92;k?x.lineTo(X,Y):x.moveTo(X,Y)}
  x.closePath();x.fillStyle=c(min(.9,br)*.8,br>.5?.4:0);x.fill();x.strokeStyle=c(.35);x.lineWidth=1;x.stroke()});x.restore()}],
['Iris eye',['#38bdf8','#fbbf24','#a78bfa','#f87171'],t=>{
 const ex=px*S*.25,ey=py*S*.25,pr=S*(.22*w[0]+.42*w[1]+.13*w[2]+(.2+v*.5)*w[3]),ir=S*.95;gl(cx,cy,S*1.3,.2,.45);
 ring(ir,3,0,[],.9,.2);ring(S*1.08,1.5,ph*.3,[10,14],.5,0);
 for(let i=0;i<90;i++){const a=i/90*TAU,e=fq(i),r0=pr+4,r1=ir*(.78+.2*PS[i]+e*.1*w[3]);ln(cx+ex+cos(a)*r0,cy+ey+sin(a)*r0,cx+cos(a)*r1,cy+sin(a)*r1,c(.18+.4*PS[i]+e*.3),1.3)}
 if(w[2]>.02)for(let i=0;i<10;i++){const a=i/10*TAU+ph*.8;ln(cx+cos(a)*ir*.95,cy+sin(a)*ir*.95,cx+ex+cos(a+1.1)*pr*1.1,cy+ey+sin(a+1.1)*pr*1.1,c(w[2]*.7,.3),2)}
 x.fillStyle='#000';x.beginPath();x.arc(cx+ex,cy+ey,pr,0,TAU);x.fill();
 x.strokeStyle=c(.9,.6);x.lineWidth=3;x.stroke();dot(cx+ex-pr*.35,cy+ey-pr*.35,pr*.12,'rgba(255,255,255,.85)')}],
['Singularity',['#f97316','#818cf8','#e11d48','#fde047'],t=>{
 const ty=.28+.62*w[1]+.08*w[2]*sin(ph*2),jt=w[3]*(.3+v*1.6),
 D=b=>{for(let i=0;i<220;i++){const r=.3+PS[(i*7)%240]*.85,a=PS[i]*TAU+ph*.9/(r**1.2),sy=sin(a);if((sy<0)!=b)continue;const rr=r*(1-.3*w[1]*(1-r));
  dot(cx+cos(a)*rr*S*1.35,cy+sy*rr*S*1.35*ty,1+PS[i]*1.8+(b?0:.6),c(.25+.6*(1-r),(1-r)*.9))}};
 gl(cx,cy,S*1.1,.4,.25);
 if(jt>.02){const h=S*(.4+jt*1.4),g=x.createLinearGradient(0,cy-h,0,cy+h);g.addColorStop(0,c(0));g.addColorStop(.5,c(.7*min(1,jt),.5));g.addColorStop(1,c(0));x.fillStyle=g;x.fillRect(cx-3-jt*4,cy-h,6+jt*8,h*2)}
 D(true);x.fillStyle='#000';x.beginPath();x.arc(cx,cy,S*.33,0,TAU);x.fill();ring(S*.345,3,0,[],.95,.7);D(false)}],
['Radial spectrum',['#67e8f9','#a3e635','#c084fc','#fb7185'],t=>{
 gl(cx,cy,S*.75,.3,.25+.3*w[3]);x.lineCap='round';
 for(let i=0;i<96;i++){const a=i/96*TAU-PI/2+ph*.08,e=fq(i<48?i:95-i),sc=max(0,cos(a-ph*2.2))**8,L=3+(1+sin(i*.5+t*2))*3*w[0]+e*S*.6*(w[3]+.5*w[1])+S*.45*sc*w[2],r0=S*(1-.1*w[1]),r1=r0+L*(1-2*w[1]);
  ln(cx+cos(a)*r0,cy+sin(a)*r0,cx+cos(a)*r1,cy+sin(a)*r1,c(.45+.5*min(1,L/S),L>S*.3?.6:0),3.5)}
 x.lineCap='butt';ring(S*.9,1,0,[3,9],.3,0)}],
['Crystal icosahedron',['#a5f3fc','#86efac','#f0abfc','#fde68a'],t=>{
 const sh=(k,rx,ry,al)=>{const pr=IV.map(([a,b,z],i)=>{const e=k*(1+fq(i*5)*.5*w[3]);return P(a*e,b*e,z*e,rx,ry,S*1.05)});
  IE.forEach(([a,b])=>ln(pr[a].x,pr[a].y,pr[b].x,pr[b].y,c(al*(.7+.3*(pr[a].z+pr[b].z)/2)),1.6));pr.forEach(p=>dot(p.x,p.y,3.2*p.p,c(min(1,al+.2),.8)))};
 gl(cx,cy,S*.8,.5,.35);sh((1-.3*w[1])*(1+.25*w[2]),ph*.3+py,ph*.4+px,.9);sh(.55*(1+.25*w[1]),-ph*.5+py,-ph*.35+px,.5+.4*w[1]+.3*w[2])}],
['Harmonograph',['#f0abfc','#5eead4','#fcd34d','#fda4af'],t=>{
 const a=3*w[0]+1.02*w[1]+5*w[2]+3*w[3],b=2*w[0]+w[1]+4*w[2]+4*w[3],am=S*1.05*(1+v*.5*w[3]);
 for(let k=0;k<3;k++){x.beginPath();for(let i=0;i<=420;i++){const s=i/420*TAU*(1+w[2]),X=sin(a*s+ph*.35+k*.5)*am,Y=sin(b*s+ph*.18*(k+1)+PI/2*w[1]+k*.4)*am,Z=1+.15*sin(s*7+ph);i?x.lineTo(cx+X*Z,cy+Y*Z):x.moveTo(cx+X*Z,cy+Y*Z)}
  x.strokeStyle=c(.7-.18*k,k*.3);x.lineWidth=1.8-k*.3;x.stroke()}}],
['Liquid core',['#3b82f6','#14b8a6','#8b5cf6','#f472b6'],t=>{
 x.save();x.beginPath();x.arc(cx,cy,S,0,TAU);x.clip();
 const lv=S*(.15*w[0]+.5*w[1]+.05*w[2]-.25*w[3]),am=S*(.03*w[0]+.02*w[1]+.11*w[2]+(.05+v*.5)*w[3]);gl(cx,cy,S,.5,.12);
 for(let l=0;l<3;l++){x.beginPath();x.moveTo(cx-S,cy+S);for(let X=-S;X<=S;X+=6){const n=X/S;x.lineTo(cx+X,cy+lv+sin(n*(3+l*1.3)+ph*(2+l)*(l%2?-1:1))*am*(1-l*.25)+n*S*.14*sin(ph*1.7)*w[2])}
  x.lineTo(cx+S,cy+S);x.closePath();x.fillStyle=c(.3+.15*l,l*.25);x.fill()}
 for(let i=0;i<16;i++){const u=(ph*.12*(.5+PS[i])+PS[i+40]*3)%1,bx=cx+(PS[i]-.5)*S*1.5+sin(ph+i)*8,by=cy+S-u*S*2;if(by>cy+lv)dot(bx,by,2+PS[i+20]*5,c(.5,.7))}
 x.restore();ring(S,2.5,0,[],.9,.4);ring(S*.9,3,-.6,[S*.5,S*5],.5,1)}]
].map(([n,p,r])=>({n,p:p.map(h=>[1,3,5].map(i=>parseInt(h.substr(i,2),16))),r}));

/* ---------- main loop ---------- */
function fr(now){
 const t=now/1e3,dt=min(.05,t-lt||.016);lt=t;au(t);
 let sp=0;for(let i=0;i<4;i++){w[i]+=((st==i)-w[i])*min(1,dt*4.5);sp+=SP[i]*w[i]}ph+=dt*sp;
 const pal=V[vi].p;for(let k=0;k<3;k++){C[k]=0;for(let i=0;i<4;i++)C[k]+=pal[i][k]*w[i]}
 px+=(tx-px)*.06;py+=(ty-py)*.06;
 S=R*(1+v*.35)*(1+.05*sin(t*1.7)*w[0]-.2*w[1]+.12*w[3]+.04*sin(t*11)*w[2]);
 x.setLineDash([]);x.globalCompositeOperation='source-over';x.clearRect(0,0,W,H);
 gl(cx,cy,S*2.6,0,.22);V[vi].r(t);ov(t);if(!(fc++%6))tele();
 requestAnimationFrame(fr)
}

/* ---------- public API ---------- */
const sb=$('sb'),vb=$('vb'),md=$('md'),vn=$('vn'),vc=$('vc'),ts=$('ts'),tr=$('tr'),tf=$('tf'),mkb=(p,t,fn,cl,ti)=>{const b=document.createElement('button');b.textContent=t;b.onclick=fn;if(cl)b.className=cl;if(ti)b.title=ti;p.append(b);return b};
let lastVi=-1;const lab=()=>{if(lastVi!=vi){lastVi=vi;document.body.dataset.pg=vi>9?'2':'1'}const q=$('pg');if(q)q.textContent=document.body.dataset.pg+'/2';vc.textContent=String(vi+1).padStart(2,'0');vn.textContent=V[vi].n;ts.textContent=ST[st];document.title='Agent Orb · '+V[vi].n;
 vb.querySelectorAll('.v').forEach((b,i)=>b.classList.toggle('on',i==vi));
 sb.querySelectorAll('.s').forEach((b,i)=>{b.classList.toggle('on',i==st);b.style.setProperty('--sc','rgb('+V[vi].p[i]+')')})};
const srcs=new WeakMap();
const O=window.AgentOrb={
 setVariant(n){n=+n;if(!V[n-1])return;vi=n-1;lab();try{localStorage.orbVariant=n}catch(e){}},
 setState(s){const i=ST.indexOf(s);if(i<0)return;st=i;lab()},
 setVolume(l){man=l==null?null:max(0,min(1,+l))},
 connectAudioElement(el){ens();let s=srcs.get(el);if(!s){s=ac.createMediaElementSource(el);s.connect(an);an.connect(ac.destination);srcs.set(el,s)}ext=1;return s},
 connectAudioNode(n){ens();n.connect(an);ext=1},
 connectMediaStream(m){ens();const s=ac.createMediaStreamSource(m);s.connect(an);ext=1;return s},
 disconnectExternal(){ext=0;man=null},
 async toggleMicrophone(){ens();
  if(mic){ms.getTracks().forEach(t=>t.stop());msrc.disconnect();mic=0;mb.textContent='mic off';O.setState('idle');return false}
  try{ms=await navigator.mediaDevices.getUserMedia({audio:true});msrc=ac.createMediaStreamSource(ms);msrc.connect(an);mic=1;mb.textContent='mic live';O.setState('listening');return true}catch(e){mb.textContent='mic blocked';return false}},
 speakDemo(){ens();if(demo)return;demo=1;O.setState('speaking');
  const n=ac.currentTime,d=3.4,o1=ac.createOscillator(),o2=ac.createOscillator(),fl=ac.createBiquadFilter(),g=ac.createGain(),b=vi==1?88:118;
  o1.type=vi==1?'sawtooth':'triangle';o1.frequency.value=b;o2.frequency.value=b*1.5;
  [1,1.12,.95,1.18,1.05,.88,1.08,.92].forEach((m,i,a)=>{const s=n+i*d/a.length;o1.frequency.exponentialRampToValueAtTime(b*m,s+.05);o2.frequency.exponentialRampToValueAtTime(b*1.5*m,s+.05);g.gain.setValueAtTime(.02,s);g.gain.linearRampToValueAtTime(.2,s+.08);g.gain.exponentialRampToValueAtTime(.03,s+d/a.length-.04)});
  fl.type='bandpass';fl.frequency.value=650;fl.Q.value=3.5;o1.connect(fl);o2.connect(fl);fl.connect(g);g.connect(an);g.connect(ac.destination);o1.start(n);o2.start(n);o1.stop(n+d);o2.stop(n+d);
  setTimeout(()=>{demo=0;O.setState(mic?'listening':'idle')},d*1e3)},
 setHudVisible(on){lock=!on;document.body.classList.toggle('hide',!on);document.body.classList.toggle('pure',!on);if(on)show()},
 getStatus(){return{variant:vi+1,name:V[vi].n,state:ST[st],mic:!!mic,volume:v}}
};

/* ---------- hud (hidden by default: ?hud=1 or press H) ---------- */
mkb(sb,'‹',()=>cyc(-1),0,'Previous orb');
ST.forEach(s=>mkb(sb,s,()=>O.setState(s),'s'));
const mb=mkb(sb,'mic off',()=>O.toggleMicrophone(),0,'Live microphone (M)');
mkb(sb,'test voice',()=>O.speakDemo(),0,'Simulated TTS (Space)');
mkb(sb,'›',()=>cyc(1),0,'Next orb');
V.forEach((o,i)=>mkb(vb,i+1,()=>O.setVariant(i+1),'v p'+(i<10?1:2),(i+1)+' · '+o.n).style.setProperty('--sw','linear-gradient(90deg,'+o.p.map(p=>'rgb('+p+')').join(',')+')'));
mkb(vb,'1/2',()=>{const d=document.body.dataset;d.pg=d.pg=='2'?'1':'2';$('pg').textContent=d.pg+'/2'},'pg','Switch hotbar page').id='pg';
let lock=0,hT,fc=0;
const show=()=>{if(lock)return;document.body.classList.remove('hide');clearTimeout(hT);hT=setTimeout(()=>{if(!md.classList.contains('open'))document.body.classList.add('hide')},4200)};
['pointermove','pointerdown','keydown'].forEach(e=>addEventListener(e,show));
const api=o=>md.classList.toggle('open',!!o);
$('bapi').onclick=()=>api(1);$('bx').onclick=()=>api(0);md.onclick=e=>{if(e.target===md)api(0)};
$('bhide').onclick=()=>O.setHudVisible(false);
$('bfs').onclick=()=>document.fullscreenElement?document.exitFullscreen():document.documentElement.requestFullscreen&&document.documentElement.requestFullscreen();
$('bcp').onclick=e=>{const t=$('cd').innerText,b=e.target,ok=()=>{b.textContent='Copied';setTimeout(()=>b.textContent='Copy snippet',1600)};
 const fb=()=>{const a=document.createElement('textarea');a.value=t;document.body.append(a);a.select();document.execCommand('copy');a.remove();ok()};
 navigator.clipboard?navigator.clipboard.writeText(t).then(ok,fb):fb()};
cv.onclick=()=>O.setState(ST[(st+1)%4]);
addEventListener('dblclick',()=>O.setHudVisible(true));
$('bctl').onclick=()=>document.body.classList.toggle('nochat');
const msgs=$('msgs'),ci=$('ci');let rt=0;
function say(role,text){const b=document.createElement('div');b.className='b '+role;msgs.append(b);while(msgs.children.length>40)msgs.firstChild.remove();
 const h={el:b,set(t){b.textContent=t;msgs.scrollTop=msgs.scrollHeight}};h.set(text);return h}
function reply(t){const id=++rt;O.setState('thinking');
 setTimeout(()=>{if(id!=rt)return;const words=('I heard “'+t+'”. Set AgentOrb.onSend to route messages to your model.').split(' '),h=say('agent','…');let i=0;O.setState('speaking');
  const iv=setInterval(()=>{if(id!=rt){clearInterval(iv);return}h.set(words.slice(0,++i).join(' '));if(i>=words.length){clearInterval(iv);setTimeout(()=>{if(id==rt)O.setState('idle')},700)}},110)},1200)}
function send(){const t=ci.value.trim();if(!t)return;ci.value='';say('user',t);O.onSend?O.onSend(t,O):reply(t)}
ci.onkeydown=e=>{e.stopPropagation();if(e.key=='Enter')send();else if(e.key=='Escape')ci.blur()};
$('cs').onclick=send;
Object.assign(O,{say,onSend:null});
say('agent','Type a message here. Press C to hide this chat.');
function tele(){tr.textContent=v.toFixed(2);tf.textContent=Math.round(95+B*240+M*410)+' Hz';document.documentElement.style.setProperty('--oc','rgb('+(C[0]|0)+','+(C[1]|0)+','+(C[2]|0)+')')}

/* ---------- control: keys, swipe, postMessage, URL ---------- */
const cyc=d=>O.setVariant((vi+d+20)%20+1);
addEventListener('keydown',e=>{
 if(/^Digit\d$/.test(e.code)){O.setVariant((+e.code[5]||10)+(e.shiftKey?10:0));return}
 const k=e.key.toLowerCase(),si='qwer'.indexOf(k);
 if(e.key=='ArrowRight')cyc(1);else if(e.key=='ArrowLeft')cyc(-1);
 else if(si>=0)O.setState(ST[si]);else if(k=='m')O.toggleMicrophone();
 else if(k=='h')O.setHudVisible(lock);else if(k=='i')api(!md.classList.contains('open'));else if(e.key=='Escape')api(0);else if(k=='c')document.body.classList.toggle('nochat');else if(k=='/'||(e.key=='Enter'&&e.target==document.body)){e.preventDefault();ci.focus()}
 else if(e.code=='Space'){e.preventDefault();O.speakDemo()}
});
let tx0=null;
addEventListener('touchstart',e=>tx0=e.touches[0].clientX,{passive:true});
addEventListener('touchend',e=>{if(tx0===null)return;const d=e.changedTouches[0].clientX-tx0;if(abs(d)>50)cyc(d<0?1:-1);tx0=null});
addEventListener('message',e=>{const{type,value}=e.data||{};if(type=='orb:variant')O.setVariant(value);if(type=='orb:state')O.setState(value);if(type=='orb:volume')O.setVolume(value)});
const qs=new URLSearchParams(location.search);let sv=1;try{sv=+localStorage.orbVariant||1}catch(e){}
O.setVariant(+qs.get('variant')||sv);if(qs.get('state'))O.setState(qs.get('state'));if(qs.get('hud')=='0')O.setHudVisible(false);else show();
requestAnimationFrame(fr);
})();
