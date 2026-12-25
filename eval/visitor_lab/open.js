// open.js CHROME PROXY URL KEY LIMIT EXTENSION LINKS
const {spawn}=require('child_process'),fs=require('fs'),os=require('os'),http=require('http');
const [,,exe,proxy,url,key,to,ext,linksFile]=process.argv,sl=ms=>new Promise(r=>setTimeout(r,ms));
const links=fs.readFileSync(linksFile,'utf8');
const dir=fs.mkdtempSync(os.tmpdir()+'/chr-');
const agent='Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36';
const ch=spawn(exe,['--headless=new','--no-sandbox','--disable-gpu','--disable-background-networking','--disable-component-update','--disable-sync','--disable-features=DnsOverHttpsUpgrade','--no-first-run','--window-size=1200,900','--user-agent='+agent,'--user-data-dir='+dir,'--remote-debugging-port=0',...(proxy!='-'?['--proxy-server='+proxy]:[]),...(ext!='-'?['--load-extension='+ext]:[]),...(key?['--ignore-certificate-errors-spki-list='+key]:[]),'about:blank'],{stdio:'ignore',detached:true});
let port;
const get=path=>new Promise((r,j)=>http.get({host:'127.0.0.1',port,path},x=>{let s='';x.on('data',d=>s+=d);x.on('end',()=>r(JSON.parse(s)))}).on('error',j));
async function attach(match=t=>t.type=='page'){const t=(await get('/json/list')).find(match);if(!t)return;const ws=new WebSocket(t.webSocketDebuggerUrl);await new Promise((r,j)=>{ws.onopen=r;ws.onerror=j});
 const w={},s={on:()=>{},close:()=>ws.close()};let n=0;ws.onmessage=m=>{m=JSON.parse(m.data);if(m.id){w[m.id]&&w[m.id](m.result);delete w[m.id]}else s.on(m)};
 s.send=(method,params={})=>{const id=++n;return Promise.race([new Promise(r=>{w[id]=r;ws.send(JSON.stringify({id,method,params}))}),sl(1500).then(()=>null)])};
 s.ev=async e=>{const r=await s.send('Runtime.evaluate',{expression:e,returnByValue:true,awaitPromise:true});return r&&r.result&&r.result.value};return s}
// As a reader has no debugger attached.
const once=async(e,match)=>{try{const s=await attach(match);if(!s)return;const v=await s.ev(e);s.close();return v}catch{}};
const E="(()=>{const n=performance.getEntriesByType('navigation')[0],f=performance.getEntriesByName('first-contentful-paint')[0];return{o:performance.timeOrigin,act:n.activationStart||0,fcp:f?f.startTime:0,lcp:window.__l||0,first:n.responseStart,html:n.responseEnd,load:n.loadEventEnd,url:location.href,title:document.title.slice(0,50),text:document.body?document.body.innerText.length:0,bar:!!document.body&&document.body.innerText.includes('a small copy loaded by SkyMux')}})()";
(async()=>{for(let i=0;i<300&&!port;i++){await sl(50);try{port=+fs.readFileSync(dir+'/DevToolsActivePort','utf8').split('\n')[0]}catch{}}
 // The browser is open already and has shown a page of another site, as for anyone who browses.
 if(process.env.FIRST){await once(`void setTimeout(()=>location.href=${JSON.stringify(process.env.FIRST)})`);for(let i=0;i<150;i++){await sl(100);const m=await once(E);if(m&&m.url.startsWith('http')&&m.load>0)break}await sl(1500)}
 const s=await attach();let reqs=0,status=0;s.on=m=>{if(m.method=='Network.requestWillBeSent')reqs++;else if(m.method=='Network.responseReceived'&&m.params.type=='Document'&&!status)status=m.params.response.status};
 await s.send('Network.enable');await s.send('Page.enable');
 await s.send('Page.addScriptToEvaluateOnNewDocument',{source:"window.__l=0;new PerformanceObserver(l=>{for(const e of l.getEntries())window.__l=e.startTime}).observe({type:'largest-contentful-paint',buffered:true})"});
 let start=null;if(process.env.VISIT){const a=Date.now();s.send('Page.navigate',{url:process.env.VISIT});let v;for(let i=0;i<600;i++){await sl(50);v=await s.ev(E);if(v&&v.o>=a-50&&v.fcp)break}
  if(!v||!v.fcp){console.log(JSON.stringify({error:'no start page'}));process.exit(0)}
  start=Math.round(v.o+v.fcp-a);await sl(1500)}
 const t0=Date.now();if(start!=null)s.send('Runtime.evaluate',{expression:`void setTimeout(()=>{document.querySelector('#url').value=${JSON.stringify(url)};document.querySelector('button').click()})`});else s.send('Page.navigate',{url});let m,done=0;const end=t0+ +to*1000;
 while(Date.now()<end){await sl(100);const v=await s.ev(E);m=v||m;if(m&&m.o>=t0-50&&m.load>0&&m.fcp){done=done||Date.now();if(Date.now()-done>1500)break}}
 if(!m||m.o<t0-50)m=null;
 const at=x=>m&&x?Math.round(m.o+x-t0):null;
 const out=m?{first:at(m.first),html:at(m.html),fcp:at(m.fcp),lcp:at(m.lcp),load:at(m.load),status,title:m.title,text:m.text,reqs,start,bar:m.bar,url:m.url.slice(0,120)}:{};
 if(ext!='-')out.words=await once("chrome.scripting.getRegisteredContentScripts().then(a=>a.map(s=>s.id).join())",t=>t.type=='service_worker')||'';
 s.close();
 // Reads for a while, then opens the story the rules in links.js would pick, whatever the system.
 if(m&&m.fcp&&process.env.READ){
  const next=await once(`(()=>{const had=globalThis.SkyMuxLinks;${links};const u=globalThis.SkyMuxLinks.likelyNext(document)[0];if(!had)delete globalThis.SkyMuxLinks;return u||''})()`);
  if(next){await sl(+process.env.READ*1000);out.next=next;const c0=Date.now();
   await once(`void setTimeout(()=>{const a=[...document.querySelectorAll('a[href]')].find(a=>a.href.split('#')[0]===${JSON.stringify(next)});a?a.click():location.href=${JSON.stringify(next)}})`);
   let k;while(Date.now()<c0+40000){await sl(100);const v=await once(E);if(v&&v.url.split('#')[0]!=m.url.split('#')[0]&&v.fcp){k=v;break}}
   if(k){const start=k.act?k.o+k.act:0;out.ahead=!!k.act;out.next_fcp=Math.max(0,Math.round(Math.max(k.o+k.fcp,start)-c0));out.next_url=k.url}}
 }
 console.log(JSON.stringify(out));
 try{process.kill(-ch.pid,9)}catch{}await sl(300);fs.rmSync(dir,{recursive:true,force:true});process.exit(0)})()
