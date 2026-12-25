const pw=require('playwright');(async()=>{const L='https://sky.example:9443';let bad=0;
const ok=(n,v,x)=>{if(!v)bad++;console.log(v?'ok  ':'FAIL',n,v?'':JSON.stringify(x))};
for(const [name,dev] of [['chromium'],['firefox'],['webkit','iPhone 15']]){console.log('==',name);
 const b=await pw[name].launch();const o={ignoreHTTPSErrors:true};if(dev)Object.assign(o,pw.devices[dev]);const c=await b.newContext(o);const p=await c.newPage();
 try{
 await p.goto(L+'/');await p.fill('#read input','shop.example');await p.click('#read button');await p.waitForURL(/read/);await p.waitForSelector('#n');
 ok('page from the front page',(await p.textContent('h1')).includes('Harbour News'));
 ok('cookie kept',(await c.cookies()).some(k=>k.name.startsWith('__Host-')),await c.cookies());
 const e=await p.evaluate(()=>{const s=document.createElement('script');s.textContent='window.pwned=1';document.body.append(s);let k;try{k=document.cookie}catch(x){k=x.name}return[self.origin,k,window.pwned]});
 ok('own origin, no cookie, no script',e[0]=='null'&&e[1]!=undefined&&!String(e[1]).includes('Host')&&!e[2],e);
 await p.waitForTimeout(500);ok('picture',await p.evaluate(()=>document.querySelector('img').getBoundingClientRect().height>100));
 await p.click('#n');await p.waitForURL(/next/);await p.waitForSelector('#n');ok('link opens',(await p.textContent('h1')).includes('/next'),await p.textContent('h1'));
 await p.goBack();await p.waitForSelector('#n');ok('back',!(await p.textContent('h1')).includes('next'));
 await p.locator('input[type=search]').first().fill('wings');await p.keyboard.press('Enter');await p.waitForURL(/find/);await p.waitForSelector('h1');ok('search',(await p.textContent('h1')).includes('Results'),p.url());
 const q=await c.newPage();await q.goto('https://hostile.example/x');await q.evaluate(()=>{const a=document.createElement('a');a.href='https://sky.example:9443/read?url=https://hostile.example/evil';a.id='e';a.textContent='z';document.body.append(a)});await q.click('#e');await q.waitForURL(/sky/);await q.waitForSelector('#url');ok('foreign link asks first',(await q.textContent('h1')).includes('Read hostile.example?'),await q.textContent('h1'));
 await q.click('button');await q.waitForSelector('#n');ok('then opens',(await q.textContent('h1')).includes('evil'));
 await p.goto(L+'/read');await p.fill('#url','https://shop.example/reset?token=1');await p.click('button');await p.waitForURL(/shop.example\/reset/);ok('private address goes to the site',true);
 await p.screenshot({path:name+'.png'});
 }catch(x){bad++;console.log('FAIL',String(x).slice(0,500),p.url(),(await p.textContent('body').catch(e=>'?')).slice(0,300))}
 await b.close()}
process.exit(bad?1:0)})()
