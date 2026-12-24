// One browsing session in Chrome, with every request's times. node waits.js CHROME PROXY URL STEPS [EXTRA_JSON]
// STEPS: any of first,next,back,again. Prints one JSON line per step.
const {spawn}=require('child_process'),fs=require('fs'),os=require('os'),http=require('http');
const [,,exe,proxy,url,steps,extra]=process.argv,X=JSON.parse(extra||'{}'),sl=ms=>new Promise(r=>setTimeout(r,ms));
const dir=fs.mkdtempSync(os.tmpdir()+'/chr-');
const V=require('child_process').execFileSync(exe,['--version']).toString().match(/\d+/)[0];
const agent=X.agent||`Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/${V}.0.0.0 Safari/537.36`;
const get=(p,path)=>new Promise((r,j)=>http.get({host:'127.0.0.1',port:p,path},x=>{let s='';x.on('data',d=>s+=d);x.on('end',()=>r(JSON.parse(s)))}).on('error',j));
async function start(){
 try{fs.unlinkSync(dir+'/DevToolsActivePort')}catch{}
 const ch=spawn(exe,['--headless=new','--no-sandbox','--disable-gpu','--disable-background-networking','--disable-component-update','--disable-sync','--no-first-run','--window-size=1200,900','--user-agent='+agent,'--user-data-dir='+dir,'--remote-debugging-port=0',...(proxy!='-'?[proxy.startsWith('data:')?'--proxy-pac-url='+proxy:'--proxy-server='+proxy,...(X.local?['--proxy-bypass-list=<-loopback>']:[])]:[]),...(X.flags||[]),'about:blank'],{stdio:'ignore',detached:true});
 let port;for(let i=0;i<200&&!port;i++){await sl(50);try{port=+fs.readFileSync(dir+'/DevToolsActivePort','utf8').split('\n')[0]}catch{}}
 const t=(await get(port,'/json/list')).find(t=>t.type=='page'),ws=new WebSocket(t.webSocketDebuggerUrl);await new Promise(r=>ws.onopen=r);
 const w={};let n=0;const P={ch,R:[],by:{},on:true};
 P.send=(method,params={},ms=1500)=>{const id=++n;return Promise.race([new Promise(r=>{w[id]=r;ws.send(JSON.stringify({id,method,params}))}),sl(ms).then(()=>null)])};
 const H=(h,k)=>{for(const q in h||{})if(q.toLowerCase()==k)return h[q];return''};
 const answer=(r,s)=>{const t=s.timing;r.st=s.status;r.pr=s.protocol;r.mt=s.mimeType;r.cid=s.connectionId;r.re=s.connectionReused?1:0;r.dc=s.fromDiskCache?1:s.fromServiceWorker?2:s.fromPrefetchCache?3:0;
  r.cc=String(H(s.headers,'cache-control')).slice(0,80);r.ce=H(s.headers,'content-encoding');r.vary=String(H(s.headers,'vary')).slice(0,60);r.val=(H(s.headers,'etag')?1:0)+(H(s.headers,'last-modified')?2:0);r.cl=+H(s.headers,'content-length')||0;r.ip=s.remoteIPAddress;
  if(t)r.t=[t.requestTime,t.dnsStart,t.dnsEnd,t.connectStart,t.sslStart,t.sslEnd,t.connectEnd,t.sendStart,t.receiveHeadersStart||t.receiveHeadersEnd,t.receiveHeadersEnd].map((x,i)=>i?Math.round(x):x)};
 ws.onmessage=m=>{m=JSON.parse(m.data);const p=m.params;if(m.id){if(w[m.id]){w[m.id](m.result||m);delete w[m.id]}return}
  if(m.method=='Network.requestWillBeSent'){const old=P.by[p.requestId];if(p.redirectResponse&&old){answer(old,p.redirectResponse);old.end=p.timestamp;old.redir=1;old.len=p.redirectResponse.encodedDataLength}
   const i=p.initiator||{};let from=i.url||'';if(i.stack){let s=i.stack;while(s&&!s.callFrames.length)s=s.parent;if(s)from=s.callFrames[0].url}
   const r={id:p.requestId,u:p.request.url.slice(0,300),m:p.request.method,ty:p.type,ts:p.timestamp,ini:i.type,from:from.slice(0,300),line:i.lineNumber,pri:p.request.initialPriority,rb:p.renderBlockingBehavior,fr:p.frameId==P.main?0:1,hop:p.redirectResponse?1:0};P.R.push(r);P.by[p.requestId]=r;if(P.nav===null&&p.type=='Document'&&r.fr==0){P.nav=p.timestamp;P.wall=p.wallTime}}
  else if(m.method=='Network.responseReceived'){const r=P.by[p.requestId];if(r){answer(r,p.response);r.ty=p.type}}
  else if(m.method=='Network.requestServedFromCache'){const r=P.by[p.requestId];if(r)r.mem=1}
  else if(m.method=='Network.loadingFinished'){const r=P.by[p.requestId];if(r){r.end=p.timestamp;r.len=p.encodedDataLength}}
  else if(m.method=='Network.loadingFailed'){const r=P.by[p.requestId];if(r){r.end=p.timestamp;r.bad=p.canceled?'canceled':p.blockedReason||p.errorText}}
  else if(m.method=='Network.resourceChangedPriority'){const r=P.by[p.requestId];if(r)r.pri2=p.newPriority}
  else if(m.method=='Page.backForwardCacheNotUsed')P.nobf=(p.notRestoredExplanations||[]).map(e=>e.type+':'+e.reason+(e.context?'('+e.context+')':''));
  else if(m.method=='Page.frameNavigated'&&!p.frame.parentId){P.kind=p.type;P.main=p.frame.id}
  else if(m.method=='Page.javascriptDialogOpening')P.send('Page.handleJavaScriptDialog',{accept:true})};
 await P.send('Network.enable',{maxTotalBufferSize:1e6,maxResourceBufferSize:1e5});await P.send('Page.enable');await P.send('Performance.enable');
 const f=await P.send('Page.getFrameTree');P.main=f.frameTree.frame.id;
 if(X.cpu)await P.send('Emulation.setCPUThrottlingRate',{rate:X.cpu});
 if(X.metrics)await P.send('Emulation.setDeviceMetricsOverride',X.metrics);
 if(X.headers)await P.send('Network.setExtraHTTPHeaders',{headers:X.headers});
 await P.send('Page.addScriptToEvaluateOnNewDocument',{source:"if(top===self){window.__q={l:[],t:[],b:0};addEventListener('pageshow',e=>{__q.b=e.persisted?performance.now():0});new PerformanceObserver(l=>{for(const e of l.getEntries())__q.l=[e.startTime,e.url.slice(0,300),e.size,e.element?e.element.tagName:'']}).observe({type:'largest-contentful-paint',buffered:true});new PerformanceObserver(l=>{for(const e of l.getEntries())__q.t.push([Math.round(e.startTime),Math.round(e.duration)])}).observe({type:'longtask',buffered:true})}"+(X.script||'')});
 P.stop=async()=>{P.send('Browser.close');await sl(1200);try{process.kill(-ch.pid,9)}catch{}await sl(300)};
 return P}
const E="(()=>{const n=performance.getEntriesByType('navigation')[0],f=performance.getEntriesByName('first-contentful-paint')[0],q=window.__q||{l:[],t:[]};return{o:performance.timeOrigin,how:n.deliveryType,now:performance.now(),fcp:f?f.startTime:0,lcp:q.l,tasks:q.t,b:q.b,redir:n.redirectCount,fetch:n.fetchStart,first:n.responseStart,html:n.responseEnd,di:n.domInteractive,dcl:n.domContentLoadedEventEnd,load:n.loadEventEnd,url:location.href,title:document.title.slice(0,50),nodes:document.getElementsByTagName('*').length,text:document.body?document.body.innerText.length:0,imgs:[...document.images].filter(i=>{const r=i.getBoundingClientRect();return r.width>20&&r.height>20&&r.top<innerHeight&&r.bottom>0}).map(i=>[i.currentSrc.slice(0,300),Math.round(i.getBoundingClientRect().width),Math.round(i.getBoundingClientRect().height),i.naturalWidth,i.complete?1:0,i.loading]).slice(0,30),ect:navigator.connection&&[navigator.connection.effectiveType,navigator.connection.rtt,navigator.connection.downlink]}})()";
const LINK="(()=>{const h=location.host,s=[...document.querySelectorAll('a[href]')].filter(a=>{try{const u=new URL(a.href);return u.host==h&&u.protocol=='https:'&&u.pathname.length>12&&u.pathname!=location.pathname&&!/login|sign|account|cart|logout|subscribe|video|live|#/i.test(a.href)&&a.innerText.trim().length>12&&a.offsetWidth}catch{return false}});return s.length?s[Math.min(2,s.length-1)].href:null})()";
(async()=>{let P=await start();const secs=+(X.secs||40);
 const val=async e=>{const r=await P.send('Runtime.evaluate',{expression:e,returnByValue:true});return r&&r.result&&r.result.value};
 for(const step of steps.split(',')){
  let to=url;
  if(step=='next'&&X.early){to=await val(LINK);if(!to){console.log(JSON.stringify({step,skip:'no link'}));break}}else if(step=='next'){to=await val(LINK);if(!to){console.log(JSON.stringify({step,skip:'no link'}));break}}
  if(step=='again'){await P.stop();P=await start()}
  if(step!='first'&&!X.early){await sl(X.pause||3000)}
  if(step=='via'){ // arrive from a link on another site, loaded ahead or not
   P.send('Page.navigate',{url:'https://example.com/'},100);await sl(5000);
   await val("(()=>{const a=document.createElement('a');a.id='skx';a.href="+JSON.stringify(url)+";a.textContent='go';document.body.append(a);"+(X.ahead?"const s=document.createElement('script');s.type='speculationrules';s.textContent=JSON.stringify({prefetch:[{urls:["+JSON.stringify(url)+"]}]});document.head.append(s);":"")+"})()");await sl(X.lead||6000)}
  P.R=[];P.by={};P.nav=null;P.nobf=null;P.kind='';
  const t0=Date.now(),end=t0+secs*1000;
  if(step=='back')P.send('Runtime.evaluate',{expression:'history.back()'});else if(step=='via')P.send('Runtime.evaluate',{expression:"document.getElementById('skx').click()"});else P.send('Page.navigate',{url:to},100);
  let m,done=0,cpu=null,h0=0;
  while(Date.now()<end){await sl(100);const c=!cpu&&await P.send('Performance.getMetrics');const r=await val(E);if(!r||r.url=='about:blank')continue;
   if(step=='back'&&P.kind=='BackForwardCacheRestore'){m=r;m.restored=Date.now()-t0;break}
   if(r.o<t0-50)continue;m=r;if(m.fcp&&!cpu&&c&&c.metrics){cpu={};for(const k of c.metrics)if(/^(Script|Layout|RecalcStyle|Task)Duration$/.test(k.name))cpu[k.name]=+k.value.toFixed(3)}
   if(X.early&&step=='first'&&m.fcp&&m.di){done=done||Date.now();if(Date.now()-done>X.early&&await val(LINK))break;continue}
   if(m.load>0&&m.fcp){done=done||Date.now();if(Date.now()-done>1500)break}}
  const q=x=>x===undefined||P.nav===null?undefined:Math.round((x-P.nav)*1000);
  const R=P.R.filter(r=>!r.u.startsWith('data:')&&!r.u.startsWith('blob:')).map(r=>{const o={...r,ts:q(r.ts),end:q(r.end)};if(r.t)o.t=[q(r.t[0]),...r.t.slice(1)];delete o.id;for(const k in o)if(o[k]===''||o[k]===undefined||o[k]===0&&!['ts','st'].includes(k))delete o[k];return o});
  if(m)m.nav0=P.wall?Math.round(P.wall*1000-m.o):0;
  console.log(JSON.stringify({step,to,chrome:V,ms:Date.now()-t0,kind:P.kind,nobf:P.nobf,cpu,m:m||null,R}));
  if(!m)break}
 await P.stop();fs.rmSync(dir,{recursive:true,force:true});process.exit(0)})().catch(e=>{console.log(JSON.stringify({error:String(e.stack)}));process.exit(1)});
