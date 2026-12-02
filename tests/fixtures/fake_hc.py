#!/usr/bin/env python3
"""Sandbox Core v0.1.22 newline JSON-RPC peer. No sockets or child services."""
import fcntl,json,os,re,sys
from pathlib import Path
root=Path(os.environ['FAKE_CORE_DIR']); root.mkdir(parents=True,exist_ok=True)
def transaction(request):
 with (root/'lock').open('a') as lock:
  fcntl.flock(lock,fcntl.LOCK_EX)
  path=root/'core.json'
  state=json.loads(path.read_text()) if path.exists() else {'machines':[], 'terminals':[], 'docs':{},'calls':[]}
  m=request['method']; p=request.get('params') or {}; state['calls'].append({'method':m,'params':p})
  result={}
  if m=='hello': result={'generation':1,'version':'0.1.22','core':{'id':'fake-local','host':'local'},'framed':False,'methods':['doc.get','doc.set'],'features':[]}
  elif m=='rpc.discover': result={'openrpc':'1.3.2','methods':[]}
  elif m=='machine.list': result={'machines':state['machines']}
  elif m=='machine.add':
   result={'id':'id-'+p['name'],'name':p['name'],'target':p['target'],'host':p['name'],'version':'0.1.22','state':'connected','via':False}; state['machines'].append(result)
  elif m=='terminal.run':
   assert not p.get('name') or re.fullmatch(r'[a-z0-9_.-]{1,32}',p['name']), 'invalid upstream terminal name'
   assert p.get('no_parent') is True, 'Box terminal must have no parent'
   assert not p.get('keep'), 'Box must not auto-restart commands'
   assert not p.get('wait'), 'Box must launch asynchronously'
   number=len(state['terminals'])+1; address=(''+p['on']+'/' if p.get('on') else '')+'t'+str(number)
   result={'address':address,'argv':p.get('argv',[]),'labels':p.get('labels',{}),'cwd':p.get('cwd') or '/tmp','state':'live','pid':1000+number,'created_ms':number,'screen':'exact','cols':80,'rows':24}; state['terminals'].append(result)
  elif m=='terminal.list': result={'terminals':[t for t in state['terminals'] if (p.get('all') or t['state']=='live') and all(t['labels'].get(k)==v for k,v in p.get('labels',{}).items())],'hidden_finished':0,'machines':state['machines']}
  elif m in ('terminal.get','terminal.kill'):
   result=next((t for t in state['terminals'] if t['address']==p['terminal']),None)
   if result is None: raise ValueError('not_found')
   if m=='terminal.kill': result.update(state='finished',pid=None,reason='killed',exit_code=143)
  elif m=='doc.get': result=state['docs'].get(p['name'],{'version':0,'value':None})
  elif m=='doc.set':
   old=state['docs'].get(p['name'],{'version':0})
   if old['version']!=p['version']: raise ValueError('conflict')
   state['docs'][p['name']]={'version':old['version']+1,'value':p['value']}; result={'version':old['version']+1}
  else: raise ValueError('unsupported method '+m)
  temporary=path.with_suffix('.tmp'); temporary.write_text(json.dumps(state)); temporary.replace(path)
  return result
if 'machine' in sys.argv and 'add' in sys.argv:
 args=sys.argv; result=transaction({'method':'machine.add','params':{'target':args[args.index('add')+1],'name':args[args.index('--name')+1]}})
 print(json.dumps(result)); sys.exit(0)
if 'connect' not in sys.argv[1:]:
 # hc startup/version are harmless in the fixture; unexpected commands fail closed.
 if any(x in sys.argv for x in ['start','--version','version']): print('hc 0.1.22'); sys.exit(0)
 print('fake hc only supports connect/start/version',file=sys.stderr); sys.exit(2)
for line in sys.stdin:
 try:
  req=json.loads(line); reply={'jsonrpc':'2.0','id':req.get('id'),'result':transaction(req)}
 except Exception as e: reply={'jsonrpc':'2.0','id':locals().get('req',{}).get('id'),'error':{'code':-32000,'message':str(e),'data':{'kind':str(e)}}}
 print(json.dumps(reply),flush=True)
