"""Chooses the core set, writes the older simulated links in the same format."""
import json,sys,collections
D=sys.argv[1];R={}
for f in('plane-geo','plane-leo','car-leo','wifi-mobile-train','car-mobile'):
    R[f]=[json.loads(l) for l in open(f'{D}/{f}.jsonl')]
S=[];mean=lambda v:sum(v)/len(v)
def spread(l,n,key=lambda r:mean(r['down_mbps'])):
    l=sorted(l,key=key);return [l[int((i+.5)*len(l)/n)] for i in range(n)]
def add(f,l):S.extend((f,r['id']) for r in l)
for net,n in(('Inmarsat (SITA OnAir)',5),('Panasonic',4),('Verizon Nederland exit',2),('Intelsat',2),('Viasat',1)):
    add('plane-geo',spread([r for r in R['plane-geo'] if r['network']==net],n))
bad=lambda r:sum(b for a,b in r['outages_up'])/r['seconds']
add('plane-leo',spread(R['plane-leo'],3,bad));add('car-leo',spread(R['car-leo'],2,bad))
for k,n in(('train-fast',3),('wifi-restaurant',2),('mobile-4g',2)):add('wifi-mobile-train',spread([r for r in R['wifi-mobile-train'] if r['kind']==k],n))
add('car-mobile',spread(R['car-mobile'],2))
L=dict(geo=(6,6,600,1,600),ka=(42,10,620,1,400),leo=(85,85,60,1,60),cafe=(20,5,40,.5,300))
with open(f'{D}/fixed.jsonl','w') as f:
    for n,(d,u,r,l,q) in L.items():
        f.write(json.dumps(dict(schema='skymux.link-recording.v1',id='fixed-'+n,kind='fixed',seconds=60,step_ms=1000,down_mbps=[d],up_mbps=[u],rtt_ms=[r],loss_down=[l/100],loss_up=[l/100],queue_ms=q,splits_tcp=False))+'\n');S.append(('fixed','fixed-'+n))
json.dump(S,open(f'{D}/core.json','w'));
A={r['id']:r for v in R.values() for r in v}
for f,i in S:
    r=A.get(i);print(f,i,r and (r.get('network',''),round(mean(r['down_mbps']),2),round(mean(r['up_mbps']),2),round(mean(r['rtt_ms'])),r['splits_tcp'],r.get('split_open_ms')))
