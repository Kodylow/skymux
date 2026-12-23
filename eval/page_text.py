"""Text of a later page: alone, as named pieces (the relay's cut), and with a dictionary."""
import re,subprocess,sys,pathlib,statistics as st,hashlib,json
from collections import defaultdict
D=pathlib.Path(sys.argv[1]);IMG=re.compile(rb"<style>[^<]{0,300}skymux-[ib][^<]*data:image[^<]*</style>")
import zstandard
def z(t,d=None):
    n=len(t)+len(d or b'')
    p=zstandard.ZstdCompressionParameters.from_level(12,window_log=max(10,min(23,n.bit_length())),source_size=len(t))
    k=dict(dict_data=zstandard.ZstdCompressionDict(d,dict_type=zstandard.DICT_TYPE_RAWCONTENT)) if d else {}
    return len(zstandard.ZstdCompressor(compression_params=p,**k).compress(t))
M=(1<<64)-1
def cut(t,bits,mn,mx):
    out=[];s=0;n=len(t)
    while s<n:
        h=0;e=min(s+mx,n)
        for i in range(s,e):
            h=((h<<1)+((t[i]+1)*0x9E3779B97F4A7C15&M))&M
            if i-s+1>=mn and h>>(64-bits)==0: e=i+1;break
        out.append(t[s:e]);s=e
    return out
P=defaultdict(dict)
for f in D.rglob('*.html'):
    m=re.match(r'(.*)-(front|first|other section|same section)\.html',f.name);P[m[1]][m[2]]=f.read_bytes().split(b'\r\n\r\n',1)[1]
rows=[]
for s,p in P.items():
    prev=[]
    for step in('front','first','other section','same section'):
        if step not in p: continue
        t=IMG.sub(b'',p[step])
        if prev:
            r=dict(site=s,step=step,alone=z(t),dict1=z(t,prev[-1]),dictall=z(t,b''.join(prev)[-1500000:]))
            for name,a in(('2k',(11,512,8192)),('512',(9,128,2048))):
                known={hashlib.sha256(x).digest() for q in prev for x in cut(q,*a)}
                ps=cut(t,*a);new=b''.join(b'12345' if hashlib.sha256(x).digest() in known else x for x in ps)
                r['p'+name]=z(new);r['n'+name]=len(known)
            rows.append(r)
        prev.append(t)
json.dump(rows,open('text.json','w'))
for step in('first','other section','same section'):
    R=[r for r in rows if r['step']==step]
    if R: print(step,len(R),{k:round(st.median(r[k]/r['alone'] for r in R),2) for k in('dict1','dictall','p2k','p512')},'alone KB',round(st.median(r['alone'] for r in R)/1000,1),'names',st.median(r['n2k'] for r in R),st.median(r['n512'] for r in R))
