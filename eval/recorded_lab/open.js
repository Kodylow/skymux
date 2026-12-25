// open.js CHROME PROXY URL KEY LIMIT EXTENSION LINKS
const {spawn}=require('child_process'),fs=require('fs'),os=require('os'),http=require('http');
const [,,exe,proxy,url,key,to,ext,linksFile]=process.argv,sl=ms=>new Promise(r=>setTimeout(r,ms));
const links=fs.readFileSync(linksFile,'utf8');
const dir=fs.mkdtempSync(os.tmpdir()+'/chr-');
const agent='Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36';
const ch=spawn(exe,['--headless=new','--no-sandbox','--disable-gpu','--disable-background-networking','--disable-component-update','--disable-sync','--disable-features=DnsOverHttpsUpgrade','--no-first-run','--window-size=1200,900','--user-agent='+agent,'--user-data-dir='+dir,'--remote-debugging-port=0',...(process.env.ECT?['--force-effective-connection-type='+process.env.ECT]:[]),...(proxy.endsWith('.pac')?['--proxy-pac-url='+proxy]:proxy!='-'?['--proxy-server='+proxy]:[]),...(ext!='-'?['--load-extension='+ext]:[]),...(key?['--ignore-certificate-errors-spki-list='+key]:[]),'about:blank'],{stdio:'ignore',detached:true});
let port;
const get=path=>new Promise((r,j)=>http.get({host:'127.0.0.1',port,path},x=>{let s='';x.on('data',d=>s+=d);x.on('end',()=>r(JSON.parse(s)))}).on('error',j));
async function attach(match=t=>t.type=='page'){const t=(await get('/json/list')).find(match);if(!t)return;const ws=new WebSocket(t.webSocketDebuggerUrl);await new Promise((r,j)=>{ws.onopen=r;ws.onerror=j});
 const w={},s={on:()=>{},close:()=>ws.close()};let n=0;ws.onmessage=m=>{m=JSON.parse(m.data);if(m.id){w[m.id]&&w[m.id](m.result);delete w[m.id]}else s.on(m)};
 s.send=(method,params={})=>{const id=++n;return Promise.race([new Promise(r=>{w[id]=r;ws.send(JSON.stringify({id,method,params}))}),sl(1500).then(()=>null)])};
 s.ev=async e=>{const r=await s.send('Runtime.evaluate',{expression:e,returnByValue:true,awaitPromise:true});return r&&r.result&&r.result.value};return s}
// As a reader has no debugger attached.
const once=async(e,match)=>{try{const s=await attach(match);if(!s)return;const v=await s.ev(e);s.close();return v}catch{}};
const E="(()=>{const n=performance.getEntriesByType('navigation')[0],f=performance.getEntriesByName('first-contentful-paint')[0];return{o:performance.timeOrigin,act:n.activationStart||0,fcp:f?f.startTime:0,lcp:window.__l||0,first:n.responseStart,html:n.responseEnd,load:n.loadEventEnd,how:n.deliveryType||'',url:location.href,title:document.title.slice(0,50),text:document.body?document.body.innerText.length:0,net:navigator.connection?[navigator.connection.effectiveType,navigator.connection.rtt,navigator.connection.downlink].join():''}})()";
(async()=>{for(let i=0;i<300&&!port;i++){await sl(50);try{port=+fs.readFileSync(dir+'/DevToolsActivePort','utf8').split('\n')[0]}catch{}}
 // The browser is open already and has shown a page of another site, as for anyone who browses.
 if(process.env.FIRST){await once(`void setTimeout(()=>location.href=${JSON.stringify(process.env.FIRST)})`);for(let i=0;i<150;i++){await sl(100);const m=await once(E);if(m&&m.url.startsWith('http')&&m.load>0)break}await sl(1500)}
 const s=await attach();let reqs=0,status=0;const W={};let T0=0;s.on=m=>{const p=m.params,q=p&&W[p.requestId];if(m.method=='Network.requestWillBeSent'){T0=T0||p.wallTime-p.timestamp;const x=p.redirectResponse;W[p.requestId]={s:p.timestamp,ty:p.type,pr:p.request.initialPriority,rb:p.renderBlockingBehavior||'',u:p.request.url.slice(8,90),re:(q?q.re:0)+(x?1:0),i:(p.initiator&&(p.initiator.url||(p.initiator.stack&&p.initiator.stack.callFrames[0]||{}).url)||'').slice(8,90)}}
  else if(m.method=='Network.responseReceived'&&q){const t=p.response.timing;if(t)q.t=[t.requestTime,t.dnsStart,t.dnsEnd,t.connectStart,t.sslStart,t.connectEnd,t.sendEnd,t.receiveHeadersEnd].map(Math.round.bind(Math)).map((v,i)=>i?v:t.requestTime);q.pt=p.response.protocol}
  else if(m.method=='Network.loadingFinished'&&q){q.e=p.timestamp;q.b=p.encodedDataLength}
  if(m.method=='Network.requestWillBeSent')reqs++;else if(m.method=='Network.responseReceived'&&m.params.type=='Document'&&!status)status=m.params.response.status};
 await s.send('Network.enable');await s.send('Page.enable');
 await s.send('Page.addScriptToEvaluateOnNewDocument',{source:"window.__l=0;new PerformanceObserver(l=>{for(const e of l.getEntries())window.__l=e.startTime}).observe({type:'largest-contentful-paint',buffered:true})"});
 const t0=Date.now();s.send('Page.navigate',{url});let m,done=0;const end=t0+ +to*1000;
 while(Date.now()<end){await sl(100);const v=await s.ev(E);m=v||m;if(m&&m.o>=t0-50&&(m.load>0||process.env.EARLY)&&m.fcp){done=done||Date.now();if(Date.now()-done>1500)break}}
 if(!m||m.o<t0-50)m=null;
 const at=x=>m&&x?Math.round(m.o+x-t0):null;
 const out=m?{first:at(m.first),html:at(m.html),fcp:at(m.fcp),lcp:at(m.lcp),load:at(m.load),status,title:m.title,net:m.net,text:m.text,reqs}:{};
 if(ext!='-')out.words=await once("chrome.scripting.getRegisteredContentScripts().then(a=>a.map(s=>s.id).join())",t=>t.type=='service_worker')||'';
 s.close();
 if(m&&m.fcp){const z=x=>Math.round((x+T0)*1000-t0),F=m.o+m.fcp-t0;out.water=Object.values(W).map(q=>[z(q.s),q.t?[z(q.t[0]),...q.t.slice(1)]:0,q.e?z(q.e):0,q.b||0,q.ty,q.pr,q.rb,q.pt,q.re,q.u,q.i]).filter(q=>q[0]<F).slice(0,90)}
 // Reads for a moment, then points at a link picked by chance and clicks it.
 if(m&&m.fcp&&process.env.READ){
  await sl(+process.env.READ*1000);const D=+process.env.DWELL,c0=Date.now();
  const go=await once(`(()=>{const had=globalThis.SkyMuxLinks;${links};const S=globalThis.SkyMuxLinks;
   const h=t=>{let x=2166136261;for(const c of ${JSON.stringify(process.env.PICK)}+t)x=Math.imul(x^c.charCodeAt(0),16777619)>>>0;x^=x>>>15;x=Math.imul(x,2246822519)>>>0;return (x^x>>>13)>>>0};
   const here=location.href.split('#')[0];
   const mid=a=>{const r=a.getClientRects()[0];return r&&[r.x+r.width/2,r.y+r.height/2]},under=a=>{const m=mid(a);return m&&a.contains(document.elementFromPoint(...m))};
   const all=[...document.querySelectorAll('a[href]')].filter(a=>{const r=a.getBoundingClientRect(),t=a.textContent.trim();
     return a.href.startsWith(location.origin+'/')&&a.href.split('#')[0]!=here&&(!a.target||a.target=="_self")&&r.width>2&&r.height>2&&r.top>=0&&r.top<innerHeight&&under(a)&&t.length>=8&&!S.isAction(t)&&!/\\.(pdf|zip|jpg|png)$/i.test(a.pathname)});
   const L=all.filter(a=>getComputedStyle(a).visibility!='hidden').sort((a,b)=>h(a.href)-h(b.href)),a=L[0];
   if(!a){if(!had)delete globalThis.SkyMuxLinks;return null}
   const guess=S.likelyNext(document),safe=S.safeLink(a,location.href);if(!had)delete globalThis.SkyMuxLinks;
   const e=(t,b)=>a.dispatchEvent(new PointerEvent(t,{bubbles:true,composed:true,pointerType:'mouse',button:b}));
   addEventListener('pointerover',()=>{globalThis.__t=Date.now();setTimeout(()=>e('pointerdown',0),${D}-80);setTimeout(()=>{${process.env.STOP?'window.stop();':''}a.click()},${D})},{once:true,capture:true});
   return{at:mid(a),o:performance.timeOrigin,href:a.href,n:L.length,safe:!!safe,target:a.target,guess:guess.indexOf(a.href.split('#')[0])}})()`);
  // A real mouse, because the browser starts some loads itself when the pointer rests.
  if(go){await sl(300);const p=await attach();await p.send('Input.dispatchMouseEvent',{type:'mouseMoved',x:go.at[0],y:go.at[1]});go.t=(await p.ev('globalThis.__t')||Date.now())+D;p.close();
   out.click={href:go.href,links:go.n,safe:go.safe,target:go.target,guess:go.guess};await sl(Math.max(0,go.t+30-Date.now()));
   let k;while(Date.now()<go.t+40000){await sl(80);const v=await once(E);if(v&&v.o!=go.o&&v.fcp){k=v;if(v.load>0||process.env.EARLY||Date.now()>go.t+15000)break}else if(v&&v.o==go.o&&v.url.split('#')[0]==go.href.split('#')[0]){out.click.swaps=true;break}}
   if(k){const s=k.act?k.o+k.act:0,at=x=>Math.max(0,Math.round(Math.max(k.o+x,s)-go.t));Object.assign(out.click,{t:go.t,tf:k.o+k.first,tp:k.o+k.fcp,url:k.url,ahead:!!k.act,first:at(k.first),fcp:at(k.fcp),lcp:k.lcp?at(k.lcp):null,load:k.load?at(k.load):null,how:k.how})}}
 }
 console.log(JSON.stringify(out));
 try{process.kill(-ch.pid,9)}catch{}await sl(300);fs.rmSync(dir,{recursive:true,force:true});process.exit(0)})()
