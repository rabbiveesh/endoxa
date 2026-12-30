#!/usr/bin/env python3
"""Shape of an endoxa store, as numbers only: no claim, name, scope or repo is ever printed.
usage: shape.py files <beliefs dir> <events.jsonl>      a store of files
       shape.py rows <beliefs.psv> <events.psv> <rates.psv>   a dump of the hosted store
Read-only: opens files for reading and writes to stdout."""
import warnings; warnings.simplefilter('ignore')
import sys, os, re, json, collections, datetime, statistics as st
C = collections.Counter
DEF = {'supersedes','adjudicates','retracts'}
AU = {'judge@1','sweep@1','supersede-hint@1','both-hold@1','mem-forget@1','mem-promote@1','novelty@1','proximity@1','frontier@1','reducer@1','mem-scope@1'}
def ep(s):
    s = s.replace('Z','+00:00')
    try: return datetime.datetime.fromisoformat(s if len(s) > 10 else s+'T00:00:00+00:00').timestamp()
    except ValueError: return 0
class B: pass
def files(d):
    for f in os.listdir(d):
        if not f.endswith('.md'): continue
        t = open(os.path.join(d,f), encoding='utf-8', errors='replace').read().split('\n---',1)[0]
        g = lambda p: (re.search(p,t,re.M) or [None,''])[1].strip()
        b = B(); b.id = g(r'^id: *(\S+)')
        if not b.id: continue
        b.t = ep(g(r'^  txn_time: *(\S+)')); b.ak = g(r'^author:\n  kind: *(.*)'); b.au = g(r'^author:\n  kind: .*\n  id: *(.*)')
        b.promoted = bool(re.search(r'derived_from:\n    - b_',t)); b.scope = g(r'^scope: *(.*)')
        r = re.search(r'^relation:\n  kind: *(\S+)\n  subject: *(\S+)\n  object: *(\S+)',t,re.M)
        b.rel = r.groups() if r else None
        b.inline = re.findall(r'^  - kind: *(\S+)\n    target: *(\S+)',t,re.M)
        yield b
def rows(p):
    by = {}
    for l in open(p, encoding='utf-8'):
        x = l.rstrip('\n').split('|')
        b = by.get(x[1])
        if not b:
            b = by[x[1]] = B(); b.id=x[1]; b.t=ep(x[2]); b.ak=x[4]; b.au=x[5]; b.scope=x[6]; b.rel=None; b.inline=[]; b.promoted=bool(x[11])
        if x[3]=='r': b.rel=(x[7],x[8],x[9])
        elif x[7]: b.inline.append((x[7],x[9]))
    return by.values()
def defeated(bs):
    """memory_core::Graph::defeated, ported. depends_on is counted apart: handled only if present."""
    ids = {b.id for b in bs}; D=set(); V=set()
    dep = collections.defaultdict(list)
    for b in bs:
        for k,o in b.inline:
            if k=='depends_on' and o in ids: dep[b.id].append((o,None))
        if b.rel and b.rel[0]=='depends_on' and b.rel[1] in ids and b.rel[2] in ids: dep[b.rel[1]].append((b.rel[2],b.id))
    act = [b for b in bs if (b.rel and b.rel[0] in DEF) or any(k in DEF for k,_ in b.inline)]
    for _ in range(len(bs)+5):
        n=set(); v=set()
        for b in act:
            if b.id not in V:
                n |= {o for k,o in b.inline if k=='supersedes' and o in ids}
                if b.rel and b.rel[0]=='supersedes' and b.rel[2] in ids and b.rel[1] not in V: n.add(b.rel[2])
            if b.id not in D:
                w = {o for k,o in b.inline if k in DEF-{'supersedes'} and o in ids}
                if b.rel and b.rel[0] in DEF-{'supersedes'} and b.rel[2] in ids and (b.rel[1]==b.rel[2] or b.rel[1] not in V): w.add(b.rel[2])
                n |= w; v |= w
        ch = bool(dep)
        while ch:
            ch=False
            for d,js in dep.items():
                a=[o for o,c in js if c not in n]
                if d not in n and a and all(o in n for o in a): n.add(d); ch=True
        if n==D and v==V: break
        D,V=n,v
    return D
def q(xs,p):
    xs=sorted(xs); return round(xs[min(len(xs)-1,int(p*len(xs)))],2) if xs else None
def longest(edges):
    adj=collections.defaultdict(set)
    for a,b in edges:
        if a!=b: adj[a].add(b)
    memo={}
    def go(n,path):
        if n in memo: return memo[n]
        r=0
        for m in adj.get(n,()):
            if m not in path: r=max(r,1+go(m,path|{m}))
        memo[n]=r; return r
    sys.setrecursionlimit(10**5)
    # depth of each memory that starts a chain nobody continues upward
    tops={a for a,_ in edges}-{b for a,b in edges if a!=b}
    return dict(sorted(C(go(n,{n}) for n in tops).items()))
def comps(edges):
    p={}
    def f(x):
        p.setdefault(x,x)
        while p[x]!=x: p[x]=p[p[x]]; x=p[x]
        return x
    for a,b in edges: p[f(a)]=f(b)
    s=C(C(f(x) for x in p).values()); big=sorted(s.elements(),reverse=True)
    return {'groups':len(big),'largest':big[:3],'size2':s[2],'size3_5':sum(v for k,v in s.items() if 3<=k<=5),'size6plus':sum(v for k,v in s.items() if k>5),'memories':sum(big)}
def shape(bs, sel=lambda b: True):
    """Every memory in bs decides standing; sel picks whose numbers are reported."""
    D=defeated(bs); by={b.id:b for b in bs}
    con=[b for b in bs if not b.rel and sel(b)]; cid={b.id for b in con}; n=len(con) or 1
    allc={b.id for b in bs if not b.rel}
    E=[(b,)+b.rel for b in bs if b.rel]+[(b,k,b.id,o) for b in bs for k,o in b.inline]
    E=[e for e in E if e[2] in cid or e[3] in cid or (e[3] in by and by[e[3]].rel and cid & set(by[e[3]].rel[1:]))]
    live=[e for e in E if e[0].id not in D]
    out={'memories':len(con),'promoted_copies':sum(b.promoted for b in con),'author_kind':dict(C(b.ak if b.ak in('agent','human','linker','user','reducer','cli') else 'other' for b in con)),
         'scopes':len({b.scope.split('@')[0] for b in con})}
    out['edges_ever']={k:v for k,v in C(e[1] if e[1] in DEF|{'supports','refines','attacks','relates-to','analogous','same-as','depends_on','derived_from','renamed-to','blocked_on'} else 'other' for e in E).most_common()}
    out['edges_in_force']={k:v for k,v in C(e[1] if e[1] in out['edges_ever'] else 'other' for e in live).most_common()}
    kinds=collections.defaultdict(set)
    for e in live:
        for x in e[2:4]: kinds[x].add(e[1])
    strong={'supports','refines','attacks','supersedes','retracts','adjudicates','depends_on'}
    out['memories_with']={'no_edge':sum(not kinds[b.id] for b in con),'only_relates_to':sum(bool(kinds[b.id]) and not kinds[b.id]&strong for b in con),
        'reasoned_edge':sum(bool(kinds[b.id]&strong) for b in con),'defeat_or_attack':sum(bool(kinds[b.id]&(DEF|{'attacks'})) for b in con)}
    sup=C(e[3] for e in live if e[1]=='supports'); out['supporters']={str(k):v for k,v in sorted(C(min(sup[b.id],5) for b in con).items())}
    # defeats
    hit=[e for e in E if e[1] in DEF and e[3] in cid]
    real=[e for e in hit if e[0].au!='mem-promote@1']
    out['hide_edges_by_author']=dict(C(e[0].au if e[0].au in AU else 'inline_or_other' for e in hit))
    out['hide_edges_undone_by_author']=dict(C(e[0].au if e[0].au in AU else 'inline_or_other' for e in hit if e[0].id in D))
    tgt={e[3] for e in real}
    out['memories_ever_hidden']=len(tgt); out['hidden_now']=sum(b.id in D for b in con); out['restored']=len(tgt-D)
    out['restored_by_what']=dict(C('edge_withdrawn' if e[0].id in D else 'replacer_withdrawn' for e in real if e[3] not in D))
    out['restored_after_hours']=[q(x,p) for x in [[(u[0].t-e[0].t)/3600 for e in real for u in E if u[1] in DEF and u[3]==e[0].id]] for p in(.1,.5,.9)]
    byau=collections.defaultdict(list)
    for e in real:
        if e[0].id not in D and by[e[3]].t: byau[e[0].au if e[0].au in AU else 'inline_or_other'].append((e[0].t-by[e[3]].t)/3600)
    out['stood_hours_p10_50_90']={k:[len(v)]+[q(v,p) for p in(.1,.5,.9)] for k,v in byau.items()}
    out['stood_over_a_day']={k:sum(x>24 for x in v) for k,v in byau.items()}
    out['hidden_by_month_saved']={m:[t,h] for m,(t,h) in sorted((lambda d:{m:(sum(1 for b in con if mon(b)==m),sum(1 for b in con if mon(b)==m and b.id in D)) for m in d})({mon(b) for b in con}).items())}
    bk=C()
    for e in real:
        if e[0].au in('supersede-hint@1','mem-forget@1') and by[e[3]].t:
            a=e[0].t-by[e[3]].t; bk['under_10_min' if a<600 else 'under_1_day' if a<86400 else 'under_7_days' if a<7*86400 else 'over_7_days']+=1
    out['agent_hid_after']=dict(bk)
    m=collections.defaultdict(lambda:[0,0,0,0,0]); ag={e[3] for e in real if e[0].au in('supersede-hint@1','mem-forget@1')}
    for b in con:
        for i,v in enumerate((1,b.id in D,bool(kinds[b.id]&strong),'attacks' in kinds[b.id],b.id in ag)): m[mon(b)][i]+=v
    out['by_month_saved_hidden_reasoned_attacked_agenthid']=dict(sorted(m.items()))
    # conflicts
    at=[e for e in E if e[1]=='attacks']; op=[e for e in at if e[0].id not in D and e[2] not in D and e[3] not in D]
    out['conflicts']={'ever':len(at),'per_100':round(100*len(at)/n,2),'open':len(op),'settled_one_side_hidden':sum(e[0].id not in D and (e[2] in D or e[3] in D) for e in at),
        'withdrawn':sum(e[0].id in D for e in at),'memories_contested_now':len({x for e in op for x in e[2:4]}&cid),'by':dict(C(e[0].au if e[0].au in AU else 'inline_or_other' for e in at)),
        'open_age_days_p50':q([(max(b.t for b in bs)-e[0].t)/86400 for e in op],.5)}
    # depth
    pr=[(e[2],e[3]) for e in live if e[1]=='supersedes' and e[0].au!='mem-promote@1' and e[2] in allc and e[3] in allc]
    out['replacement_chain_lengths']=longest(pr)
    out['reason_chain_lengths']=longest([(e[2],e[3]) for e in live if e[1] in('supports','refines','depends_on') and e[2] in allc and e[3] in allc])
    out['groups_by_reasoned_edges']=comps([(e[2],e[3]) for e in live if e[1] in strong and e[2] in allc and e[3] in allc and e[2]!=e[3]])
    out['groups_with_relates_to']=comps([(e[2],e[3]) for e in live if e[2] in allc and e[3] in allc and e[2]!=e[3]])
    oe=[e for e in E if e[3] in by and by[e[3]].rel]
    out['edges_about_edges']=dict(C(e[1]+' by '+(e[0].au if e[0].au in AU else 'other')+' on '+by[e[3]].rel[0]+' by '+(by[e[3]].au if by[e[3]].au in AU else 'other') for e in oe))
    out['hidden_that_support_current']=sum(e[2] in D and e[3] not in D for e in live if e[1]=='supports')
    ho=collections.defaultdict(list)
    for e in live:
        if e[1]=='supports' and e[3] in cid: ho[e[3]].append(e[2] in D)
    out['supported_memories']=len(ho); out['current_with_every_supporter_hidden']=sum(all(v) and k not in D for k,v in ho.items())
    out['new_support_after_hidden']=sum(1 for e in live if e[1]=='supports' and e[3] in D for x in real if x[3]==e[3] and x[0].id not in D and by[e[2]].t>x[0].t)
    return out
def mon(b): return datetime.datetime.utcfromtimestamp(b.t).strftime('%Y-%m') if b.t else 'none'
def payoff(bs, rec, rates, t0, t1, hosted):
    """Do recalls show memories whose standing an edge changed? Uses only edges older than the recall."""
    D=defeated(bs); by={b.id:b for b in bs}
    E=[(b,)+b.rel for b in bs if b.rel]
    win=collections.defaultdict(list); los=collections.defaultdict(list); att=collections.defaultdict(list); sup=collections.defaultdict(list)
    und={}
    for e in E:
        if e[1] in DEF: und.setdefault(e[3],e[0].t)
    for e in E:
        if e[1]=='supersedes' and e[0].au!='mem-promote@1': win[e[2]].append(e)
        if e[1] in DEF and e[0].au!='mem-promote@1': los[e[3]].append(e)
        if e[1]=='attacks': att[e[2]].append((e,e[3])); att[e[3]].append((e,e[2]))
        if e[1]=='supports': sup[e[3]].append(e)
    up=lambda e,t: e[0].t<=t and und.get(e[0].id,9e99)>t
    hid=lambda i,t: any(up(e,t) for e in los[i])
    cl=lambda h,t: {'replaced_another':any(up(e,t) for e in win[h]),'restored':any(e[0].t<=t for e in los[h]) and not hid(h,t),
        'contested':any(up(e,t) and not hid(o,t) and not hid(h,t) for e,o in att[h]),'supported':any(up(e,t) for e in sup[h]),'hidden_at_the_time':hid(h,t),
        'hidden_later':any(e[0].t>t and e[0].id not in D for e in los[h])}
    rr=[r for r in rec if t0<=r[0]<t1]; H=C(); R=C(); n=0
    for t,rid,hits in rr:
        a=C()
        for h in hits:
            if h not in by: H['unknown']+=1; continue
            n+=1
            for k,v in cl(h,t).items(): a[k]+=v
        H.update(a); R.update(k for k,v in a.items() if v); R['standing_changed']+=bool(a['replaced_another'] or a['restored'] or a['contested'])
    con=[b for b in bs if not b.rel and b.id not in D]; te=t1 if t1<9e9 else max(b.t for b in bs)
    base=C(); con=[b for b in con if b.t<=te]
    for b in con: base.update(k for k,v in cl(b.id,te).items() if v)
    L=collections.defaultdict(C); idx={r[1]:r[0] for r in rec}; stale=[]
    for t,rid,ls in rates:
        if not t0<=t<t1: continue
        for h,l in ls:
            c=cl(h,t); g='changed' if c['replaced_another'] or c['restored'] or c['contested'] else 'plain'
            L[g][l]+=1
            if c['contested']: L['contested_only'][l]+=1
            L['supported' if c['supported'] else 'unsupported'][l]+=1
            if l in('stale','wrong'): stale.append((h,t))
    seen=collections.defaultdict(list)
    for t,rid,hits in rec:
        for h in hits: seen[h].append(t)
    ag=[e for e in E if e[1] in DEF and e[0].au in('supersede-hint@1','mem-forget@1') and t0<=e[0].t<t1 and e[3] in by and not by[e[3]].rel]
    old=[e for e in ag if e[0].t-by[e[3]].t>3600]; saw=lambda x:sum(any(0<=e[0].t-t<86400 for t in seen[e[3]]) for e in x)
    loop={'agent_hides':len(ag),'shown_in_a_recall_in_the_day_before':saw(ag),'of_memories_over_an_hour_old':len(old),'those_shown_before':saw(old)}
    su=set(stale); fx=sum(any(e[0].t>t-3600 for e in los[h]) for h,t in su)
    return {'recalls':len(rr),'hits':n,'hits_by_standing':dict(H),'recalls_with':dict(R),'base_current_memories':len(con),'base_by_standing':dict(base),
        'labels':{k:dict(v) for k,v in L.items()},'loop':loop,'called_stale_or_wrong':len(su),'distinct':len({h for h,_ in su}),'then_hidden_or_already':fx,'distinct_then_hidden':len({h for h,t in su if any(e[0].t>t-3600 for e in los[h])})}
def main():
    if sys.argv[1]=='files':
        bs=list(files(sys.argv[2])); rec=[]; rates=[]; cmds=C(); sups=C()
        for l in open(sys.argv[3],encoding='utf-8',errors='replace'):
            try: j=json.loads(l)
            except ValueError: continue
            cmds[j.get('cmd')]+=1
            if j.get('cmd')=='remember': sups[str(j.get('supersedes'))]+=1
            if j.get('cmd')=='recall': rec.append((j.get('t',0),j.get('recall'),(j.get('hits')or[])+[x for x in (j.get('elsewhere')or[]) if x not in (j.get('hits')or[])]))
            if j.get('cmd')=='rate': rates.append((j.get('t',0),j.get('recall'),[(x.get('id'),x.get('label')) for x in j.get('labels')or[]]))
        known=('recall','expand','remember','rate','forget','link','resolve','ask','hook')
        print(json.dumps({'commands':{k:cmds[k] for k in known},'remember_named_a_replaced_one':dict(sups),'first_event':min((r[0] for r in rec),default=0)}))
    else:
        bs=list(rows(sys.argv[2])); f=lambda s:['b_'+x for x in s.split(',') if x]
        ev=[l.rstrip('\n').split('|') for l in open(sys.argv[3])]
        rec=[(int(x[1]),x[3],f(x[4])+[y for y in f(x[5]) if y not in f(x[4])]) for x in ev if x[0]=='recall']
        rates=[(int(x[1]),x[2],[('b_'+y.split(':')[0],y.split(':')[1]) for y in x[4].split(',') if y]) for x in (l.rstrip('\n').split('|') for l in open(sys.argv[4]))]
    cut=ep('2026-12-27T20:00:00Z'); d30=cut-30*86400
    P=lambda name,x: print('##',name,json.dumps(x))
    ts=sorted(b.t for b in bs if b.t); print(json.dumps({'first':datetime.datetime.utcfromtimestamp(ts[0]).isoformat(),'last':datetime.datetime.utcfromtimestamp(ts[-1]).isoformat()}))
    P('all',shape(bs))
    P('as it stood at the cut',shape([b for b in bs if b.t<cut]))
    P('saved after the cut',shape(bs,lambda b:b.t>=cut))
    if sys.argv[1]=='files': P('saved Dec 1 to the cut',shape(bs,lambda b:ep('2026-12-01')<=b.t<cut)); P('recall payoff before the cut',payoff(bs,rec,rates,0,cut,False))
    else:
        P('after the cut, perl-lsp',shape(bs,lambda b:b.t>=cut and b.scope.startswith('repo:perl-lsp'))); P('after the cut, the rest',shape(bs,lambda b:b.t>=cut and not b.scope.startswith('repo:perl-lsp')))
    P('recall payoff after the cut',payoff(bs,rec,rates,cut,9e10,True))
    if '--dump' in sys.argv: open('/tmp/defeated.txt','w').write('\n'.join(sorted(defeated(bs))))
main()
