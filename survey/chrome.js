// Opens popular websites in an ordinary Chrome window and counts those that turn this address away.
const { spawn } = require('child_process'), fs = require('fs'), os = require('os'), http = require('http');
const sites = fs.readFileSync(process.argv[2], 'utf8').trim().split('\n'), JOBS = 10, sl = ms => new Promise(r => setTimeout(r, ms));
const dir = fs.mkdtempSync(os.tmpdir() + '/chr-');
const ch = spawn('google-chrome', ['--no-first-run', '--no-default-browser-check', '--window-size=1200,900', '--user-data-dir=' + dir, '--remote-debugging-port=9222', 'about:blank'], { stdio: 'ignore' });
const req = (method, path) => new Promise((r, j) => http.request({ host: '127.0.0.1', port: 9222, path, method }, x => { let s = ''; x.on('data', d => s += d); x.on('end', () => { try { r(JSON.parse(s)) } catch { r(null) } }) }).on('error', j).end());
async function visit(site) {
  const tab = await req('PUT', '/json/new?about:blank'), ws = new WebSocket(tab.webSocketDebuggerUrl), out = { site }, wait = {}; let n = 0, first;
  await new Promise(r => ws.onopen = r);
  ws.onmessage = m => { m = JSON.parse(m.data); if (wait[m.id]) wait[m.id](m.result);
    if (m.method == 'Network.responseReceived' && m.params.type == 'Document' && m.params.frameId == tab.id) { const h = Object.fromEntries(Object.entries(m.params.response.headers).map(([k, v]) => [k.toLowerCase(), v])); (out.statuses ||= []).push(m.params.response.status); out.server = h.server; if (h['cf-mitigated']) out.challenge = h['cf-mitigated']; } };
  const send = (method, params = {}) => Promise.race([new Promise(r => { wait[++n] = r; ws.send(JSON.stringify({ id: n, method, params })) }), sl(5000)]);
  await send('Network.enable'); await send('Page.enable'); send('Page.navigate', { url: 'https://' + site });
  await sl(10000);
  const r = await send('Runtime.evaluate', { expression: 'JSON.stringify([document.title.slice(0,60),(document.body?document.body.innerText:"").replace(/\\s+/g," ").slice(0,160),(document.body?document.body.innerText:"").length])', returnByValue: true });
  try { [out.title, out.text, out.len] = JSON.parse(r.result.value) } catch {}
  ws.close(); await req('GET', '/json/close/' + tab.id); return out;
}
(async () => { for (let i = 0; i < 60; i++) { try { await req('GET', '/json/version'); break } catch { await sl(500) } }
  const q = [...sites], all = []; await Promise.all([...Array(JOBS)].map(async () => { while (q.length) { const s = q.shift(); try { { const r = await visit(s); all.push(r); console.log("SITE", JSON.stringify(r)) } } catch (e) { all.push({ site: s, err: String(e).slice(0, 60) }) } } }));
  const last = r => (r.statuses || []).at(-1), turned = all.filter(r => [401, 403, 429, 503].includes(last(r))), wall = all.filter(r => ![401, 403, 429, 503].includes(last(r)) && (r.len || 0) < 1500 && /captcha|unusual traffic|are you (a )?(human|robot)|verify you|access denied|pardon our interruption|blocked/i.test((r.title || '') + (r.text || '')));
  console.log('opened', all.length, 'answered', all.filter(r => r.statuses).length, 'turned away at the end', turned.length, 'passed a check first', all.filter(r => r.challenge && !turned.includes(r)).length, 'other walls', wall.length);
  for (const r of [...turned, ...wall]) console.log(r.site, (r.statuses || []).join('>'), r.challenge || '', '|', r.server, '|', r.title, '|', (r.text || '').slice(0, 90));
  ch.kill(); process.exit(0) })();
