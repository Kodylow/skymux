const {spawn}=require('child_process'),fs=require('fs'),os=require('os'),http=require('http');
const [,,exe,proxy,url,key,to]=process.argv,sl=ms=>new Promise(r=>setTimeout(r,ms));
const dir=fs.mkdtempSync(os.tmpdir()+'/chr-');
const agent='Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36';
const ch=spawn(exe,['--headless=new','--no-sandbox','--disable-gpu','--disable-background-networking','--disable-component-update','--disable-sync','--no-first-run','--window-size=1200,900','--user-agent='+agent,'--user-data-dir='+dir,'--remote-debugging-port=0',...(proxy!='-'?['--proxy-server='+proxy]:[]),...(key?['--ignore-certificate-errors-spki-list='+key]:[]),'about:blank'],{stdio:'ignore',detached:true});
const get=(p,path)=>new Promise((r,j)=>http.get({host:'127.0.0.1',port:p,path},x=>{let s='';x.on('data',d=>s+=d);x.on('end',()=>r(JSON.parse(s)))}).on('error',j));
(async()=>{let port;for(let i=0;i<200&&!port;i++){await sl(50);try{port=+fs.readFileSync(dir+'/DevToolsActivePort','utf8').split('\n')[0]}catch{}}
 const t=(await get(port,'/json/list')).find(t=>t.type=='page');const ws=new WebSocket(t.webSocketDebuggerUrl);await new Promise(r=>ws.onopen=r);
 let n=0,fail=0,reqs=0,status=0;const w={},why={};ws.onmessage=m=>{m=JSON.parse(m.data);if(m.id&&w[m.id]){w[m.id](m.result);delete w[m.id]}else if(m.method=='Network.requestWillBeSent')reqs++;else if(m.method=='Network.responseReceived'&&m.params.type=='Document'&&!status)status=m.params.response.status;else if(m.method=='Network.loadingFailed'&&!m.params.canceled){fail++;why[m.params.errorText]=(why[m.params.errorText]||0)+1}};
 const send=(method,params={})=>{const id=++n;return Promise.race([new Promise(r=>{w[id]=r;ws.send(JSON.stringify({id,method,params}))}),sl(1500).then(()=>null)])};
 await send('Network.enable');await send('Page.enable');
 await send('Page.addScriptToEvaluateOnNewDocument',{source:"window.__l=0;new PerformanceObserver(l=>{for(const e of l.getEntries())window.__l=e.startTime}).observe({type:'largest-contentful-paint',buffered:true})"});
 const E="(()=>{const n=performance.getEntriesByType('navigation')[0],f=performance.getEntriesByName('first-contentful-paint')[0];return{o:performance.timeOrigin,fcp:f?f.startTime:0,lcp:window.__l||0,first:n.responseStart,html:n.responseEnd,load:n.loadEventEnd,url:location.href,title:document.title.slice(0,50),text:document.body?document.body.innerText.length:0}})()";
 const t0=Date.now();send('Page.navigate',{url});let m,done=0;const end=t0+ +to*1000;
 while(Date.now()<end){await sl(100);const r=await send('Runtime.evaluate',{expression:E,returnByValue:true});m=r&&r.result&&r.result.value||m;if(m&&m.url!='about:blank'&&m.load>0&&m.fcp){done=done||Date.now();if(Date.now()-done>1500)break}}
 const at=x=>m&&x?Math.round(m.o+x-t0):null;
 console.log(JSON.stringify(m?{first:at(m.first),html:at(m.html),fcp:at(m.fcp),lcp:at(m.lcp),load:at(m.load),status,title:m.title,text:m.text,reqs,fail,why}:{}));
 try{process.kill(-ch.pid,9)}catch{}await sl(300);fs.rmSync(dir,{recursive:true,force:true});process.exit(0)})()
