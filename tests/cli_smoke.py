#!/usr/bin/env python3
"""Reproducible user-path test. Usage: python3 tests/cli_smoke.py /abs/herdr-box"""
import json,os,signal,socket,subprocess,sys,tempfile,time,urllib.request
from pathlib import Path
from shutil import copyfile
binary=Path(sys.argv[1]).resolve(); fixtures=Path(__file__).resolve().parent/'fixtures'
with tempfile.TemporaryDirectory(prefix='herdr-box-test-') as temporary:
 root=Path(temporary); home=root/'home'; home.mkdir(); core=root/'core'; core.mkdir()
 fixture_bin = root/'test-bin'
 fixture_bin.mkdir()
 for tool in ('hc', 'ssh'):
  exe = fixture_bin/tool
  copyfile(fixtures/f'fake_{tool}.py', exe)
  exe.chmod(0o700)
 env=dict(os.environ,HOME=str(home),XDG_STATE_HOME=str(root/'xdg'),HERDR_BOX_STATE_DIR=str(root/'box'),FAKE_CORE_DIR=str(core),PATH=str(fixture_bin)+os.pathsep+os.environ['PATH'])
 env.pop('HERDR_BOX_HC', None)
 forwards=True
 def cli(*args):
  p=subprocess.run([str(binary),*args],cwd=root,env=env,text=True,capture_output=True,timeout=40)
  assert p.returncode==0,(args,p.stdout,p.stderr)
  return p.stdout
 def state(): return json.loads((core/'core.json').read_text())
 def services(): return {t['labels']['herdr-box.node']:t for t in state()['terminals'] if t['state']=='live' and t['labels'].get('herdr-box.role')=='service'}
 def closed(port):
  try:
   with socket.create_connection(('127.0.0.1',port),timeout=.3): raise AssertionError('forward remains open: '+str(port))
  except ConnectionRefusedError: pass
 def manifest(reverse=False,ports=False,external=False):
  lines=['version: 1','name: smoke','nodes:']
  for node in (['box-b','box-a'] if reverse else ['box-a','box-b']):
   lines += ['  '+node+':','    ssh: fixture@'+node]
   if not external: lines += ['    command: ["/opt/'+node+'/server", "--node", "'+node+'"]','    env: {WORKSPACE: "/workspace/'+node+'"}']
   if forwards and ports: lines+=['    ports: ["'+('18081' if node=='box-a' else '18082')+':8081"]']
  (root/'herdr-compose.yml').write_text('\n'.join(lines)+'\n')
 def stop_supervisor():
  metadata=root/'box'/'supervisor.json'
  if not metadata.exists(): return
  pid=json.loads(metadata.read_text())['pid']
  try: os.kill(pid,signal.SIGTERM)
  except ProcessLookupError: return
  deadline=time.monotonic()+5
  while metadata.exists() and time.monotonic()<deadline: time.sleep(.05)
  assert not metadata.exists(),'isolated supervisor failed to stop'
 try:
  manifest(ports=forwards); cli('up'); before=services(); assert set(before)=={'box-a','box-b'}
  for node,port in [('box-a',18081),('box-b',18082)]:
   with urllib.request.urlopen('http://127.0.0.1:'+str(port),timeout=2) as response:
    assert json.load(response)=={'host':'fixture@'+node,'remote':8081}
  for node,t in before.items():
   assert t['argv']==['/opt/'+node+'/server','--node',node]
   assert t['labels']['herdr-box.slot']==('1' if node=='box-a' else '2')
  listing=cli('service','list'); assert 'box-a' in listing and 'box-b' in listing,listing
  machines=cli('node','list'); assert 'box-a' in machines and 'box-b' in machines,machines
  runs=[c['params'] for c in state()['calls'] if c['method']=='terminal.run' and c['params'].get('on')]
  assert {r['on']:r.get('env',{}).get('WORKSPACE') for r in runs}=={'box-a':'/workspace/box-a','box-b':'/workspace/box-b'}
  viewers=[t for t in state()['terminals'] if t['state']=='live' and t['labels'].get('herdr-box.role')=='viewer']; assert len(viewers)==2
  assert all(t['labels'].get('herdr.space') and t['labels'].get('herdr.tab') for t in viewers)
  manifest(reverse=True,ports=forwards); cli('up'); assert services()==before,'reorder duplicated or replaced services'
  # A ports-only edit must retain both remote commands/PIDs and numbering.
  text=(root/'herdr-compose.yml').read_text().replace('18081:8081','18083:8081'); (root/'herdr-compose.yml').write_text(text)
  cli('up'); assert services()==before,'port edit replaced service'
  sshcalls=[json.loads(line) for line in (core/'ssh.jsonl').read_text().splitlines()]
  forwardspecs=[args[args.index('-L')+1] for args in sshcalls if '-L' in args]
  assert '127.0.0.1:18083:127.0.0.1:8081' in forwardspecs
  assert '127.0.0.1:18082:127.0.0.1:8081' in forwardspecs
  with urllib.request.urlopen('http://127.0.0.1:18083',timeout=2) as response: assert json.load(response)=={'host':'fixture@box-a','remote':8081}
  closed(18081)
  stop_supervisor()
  cli('up'); assert services()==before,'Box restart duplicated service'
  with urllib.request.urlopen('http://127.0.0.1:18083',timeout=2) as response: assert json.load(response)=={'host':'fixture@box-a','remote':8081}
  # Simulate a genuinely stopped remote, preserving its completed terminal facts.
  saved=state(); next(t for t in saved['terminals'] if t['address']==before['box-a']['address']).update(state='finished',pid=None)
  (core/'core.json').write_text(json.dumps(saved)); cli('up'); after=services()
  assert after['box-a']['address']!=before['box-a']['address']; assert after['box-a']['labels']['herdr-box.slot']=='1'; assert after['box-b']==before['box-b']
  cli('down'); assert not services(); assert len(state()['machines'])==2
  closed(18082); closed(18083)
  # External service is not owned by Box and must survive ports-only up/down.
  saved=state(); external={'address':'box-a/t-external','argv':['external-server'],'labels':{},'state':'live','pid':999}; saved['terminals'].append(external); (core/'core.json').write_text(json.dumps(saved))
  manifest(external=True,ports=forwards); cli('up'); cli('down'); assert external in state()['terminals']; assert not services()
  print('PASS CLI: two commands, stable numbering, reorder, restart, explicit restart, down, external isolation'+(' and forwarding lifecycle' if forwards else ' (forwarding skipped)'))
 finally:
  stop_supervisor()
