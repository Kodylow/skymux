"""Which search engines answer a visitor's search with results, and what the 24 sites cost."""
import json,os,re,subprocess,sys,time,urllib.parse as U,urllib.request as Q,pathlib
P=pathlib.Path(__file__).parent
r=subprocess.Popen([sys.argv[1],'relay','--listen','127.0.0.1:9191','--express-pages','--visitor-pages-per-day','9999'],env=dict(os.environ,SKYMUX_AUTH_TOKEN='9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f',RUST_LOG='debug'),stdout=open('relay.log','w'),stderr=subprocess.STDOUT);time.sleep(1.5)
UA='Mozilla/5.0 (iPhone; CPU iPhone OS 18_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.5 Mobile/15E148 Safari/604.1'
def get(u,enc='gzip'):
    t=time.time();q=Q.Request('http://127.0.0.1:9191/read?url='+U.quote(u,safe=''),headers={'User-Agent':UA,'Accept-Language':'en-US,en;q=0.9','Sec-Fetch-Site':'same-origin','Accept-Encoding':enc})
    try:a=Q.urlopen(q,timeout=40);first=a.read1(65536);tf=time.time()-t;b=first+a.read();s=a.status
    except Q.HTTPError as e:b=e.read();s=e.code;tf=0;first=b''
    except Exception as e:return 0,str(e),0,0,0
    n=len(b)
    if b[:2]==b'\x1f\x8b':
        import zlib;b=zlib.decompress(b,31)
    return s,b.decode('utf8','replace'),n,tf,len(first)
def links(h):return [U.unquote(x) for x in re.findall(r'href="/read/[0-9a-f]+\?url=([^"]+)"',h)]
W='best time to visit iceland'
for e in ['https://html.duckduckgo.com/html/?q=','https://lite.duckduckgo.com/lite/?q=','https://duckduckgo.com/html/?q=','https://www.bing.com/search?q=','https://search.brave.com/search?q=','https://www.mojeek.com/search?q=','https://www.startpage.com/do/search?query=','https://www.google.com/search?q=','https://en.wikipedia.org/w/index.php?search=','https://search.yahoo.com/search?p=']:
    s,h,n,tf,_=get(e+U.quote_plus(W));t=re.sub(r'<style.*?</style>|<[^>]+>',' ',h,flags=re.S);l=links(h);direct=re.findall(r'href="(https?:[^"]+)"',h)
    print('SEARCH',e,s,n,'iceland x',t.lower().count('iceland'),'refresh' if 'http-equiv="refresh"' in h else '',f'{tf:.1f}s','links',len(l),l[8:14],'direct',len(direct),direct[1:4],'|',' '.join(t.split())[200:420],flush=True)
kb=0
for u in json.load(open(P/'plan.json'))['sites']:
    s,h,n,tf,f=get(u);kb+=n;print('SITE',u,s,'copy' if 'small copy loaded' in h else 'full' if 'refresh' in h else 'failed',n//1000,'KB first',f'{tf:.1f}s',f//1000,'KB',flush=True)
print('KB in all',kb//1000);r.kill()
