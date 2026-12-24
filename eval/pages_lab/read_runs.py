"""read_runs.py RUN OUT.jsonl: collects the results from a run's job logs."""
import sys,json,subprocess,zlib,base64
R='repos/kodylow/skymux/actions/'
g=lambda *a:subprocess.run(['gh','api',*a],capture_output=True,text=True).stdout
n=0
with open(sys.argv[2],'w') as f:
    for j in json.loads(g(R+f'runs/{sys.argv[1]}/jobs?per_page=100'))['jobs']:
        if not j['name'].startswith('Part'): continue
        buf='';k=0
        for l in g(R+f"jobs/{j['id']}/logs").splitlines():
            l=l.split(' ',1)[-1]
            if l.startswith('Z '):
                _,i,c,d=l.split(' ',3)
                if i=='0':buf=''
                buf+=d
                if int(i)+1==int(c):
                    try:row=zlib.decompress(base64.b85decode(buf)).decode()
                    except Exception:print('bad row',len(buf),c);continue
                    f.write(row+'\n');n+=1;k+=1
        print(j['name'],j['status'],j['conclusion'],k)
print(n)
