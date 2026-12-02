#!/usr/bin/env python3
"""Opt-in real localhost SSH + Herdr smoke; no Docker or existing credentials."""
import getpass,json,os,shlex,shutil,socket,subprocess,sys,tempfile,time,urllib.request
from pathlib import Path
if len(sys.argv)!=3: sys.exit('Usage: python3 tests/real_ssh_smoke.py /abs/herdr-box /abs/hc-v0.1.22')
realssh=shutil.which('ssh')
binary,hc=map(lambda p:Path(p).resolve(),sys.argv[1:]); sshd=shutil.which('sshd') or '/usr/sbin/sshd'
def freeport():
 with socket.socket() as s: s.bind(('127.0.0.1',0)); return s.getsockname()[1]
with tempfile.TemporaryDirectory(prefix='hb-',dir='/tmp') as tmp:
 root=Path(tmp); probe=None
 try:
  probe=socket.socket(socket.AF_UNIX); probe.bind(str(root/'probe'))
 except OSError as e: sys.exit('SKIP: real upstream Core requires Unix sockets: '+str(e))
 finally:
  if probe: probe.close()
 env=dict(os.environ,HOME=str(root/'home'),XDG_STATE_HOME=str(root/'controller-state'),XDG_CONFIG_HOME=str(root/'controller-config'),HC_SESSION='smoke',HC_SOCKET=str(root/'c.sock'),HERDR_BOX_STATE_DIR=str(root/'box'),HERDR_BOX_HC=str(hc))
 Path(env['HOME']).mkdir(); (Path(env['HOME'])/'.ssh').mkdir(mode=0o700)
 bindir=root/'bin'; bindir.mkdir(); (bindir/'hc').symlink_to(hc); env['PATH']=str(bindir)+os.pathsep+os.environ['PATH']
 processes=[]; configs=[]; localports=[]; logs=[]
 def run(*args,**kw): return subprocess.run(args,check=True,env=env,text=True,capture_output=True,**kw).stdout
 try:
  run('ssh-keygen','-q','-t','ed25519','-N','','-f',str(root/'client'))
  for i in range(2):
   node=root/('node'+str(i)); node.mkdir(); port=freeport(); localports.append(freeport()); remoteport=freeport()
   run('ssh-keygen','-q','-t','ed25519','-N','','-f',str(node/'host'))
   (node/'authorized_keys').write_text((root/'client.pub').read_text()); (node/'authorized_keys').chmod(0o600)
   wrapper=node/'run'; wrapper.write_text('#!/bin/sh\nexport HC_SOCKET='+shlex.quote(str(node/'c.sock'))+'\nexport HC_SESSION=smoke-node'+str(i)+'\nexport XDG_STATE_HOME='+shlex.quote(str(node/'state'))+'\nexport XDG_CONFIG_HOME='+shlex.quote(str(node/'config'))+'\nexport PATH='+shlex.quote(env['PATH'])+'\nexec /bin/sh -c "$SSH_ORIGINAL_COMMAND"\n'); wrapper.chmod(0o700)
   cfg=node/'sshd_config'; cfg.write_text('\n'.join(['ListenAddress 127.0.0.1','Port '+str(port),'HostKey '+str(node/'host'),'PidFile '+str(node/'sshd.pid'),'AuthorizedKeysFile '+str(node/'authorized_keys'),'StrictModes no','PasswordAuthentication no','KbdInteractiveAuthentication no','UsePAM no','PermitRootLogin prohibit-password','AllowUsers '+getpass.getuser(),'AllowTcpForwarding yes','ForceCommand '+str(wrapper),'LogLevel ERROR'])+'\n')
   run(sshd,'-t','-f',str(cfg)); log=(node/'sshd.log').open('w'); logs.append(log); processes.append(subprocess.Popen([sshd,'-D','-e','-f',str(cfg)],stdout=log,stderr=log))
   configs += ['Host smoke-'+str(i),'  HostName 127.0.0.1','  User '+getpass.getuser(),'  Port '+str(port),'  IdentityFile '+str(root/'client'),'  IdentitiesOnly yes','  UserKnownHostsFile '+str(root/'known_hosts'),'  StrictHostKeyChecking yes']
   # Trust only the locally generated host public key, never a scanned unknown key.
   with (root/'known_hosts').open('a') as f: f.write('[127.0.0.1]:'+str(port)+' '+(node/'host.pub').read_text())
   script='from http.server import BaseHTTPRequestHandler,HTTPServer\nclass H(BaseHTTPRequestHandler):\n def do_GET(self):\n  self.send_response(200); self.end_headers(); self.wfile.write(b"node-'+str(i)+'")\nHTTPServer(("127.0.0.1",'+str(remoteport)+'),H).serve_forever()'
   if i==0: manifest=['version: 1','name: real-smoke','nodes:']
   manifest+=['  smoke-'+str(i)+':','    command: '+json.dumps(['/usr/bin/env','python3','-u','-c',script]),'    ports: ["'+str(localports[i])+':'+str(remoteport)+'"]']
  sshconfig=Path(env['HOME'])/'.ssh'/'config'; sshconfig.write_text('\n'.join(configs)+'\n')
  sshwrapper=bindir/'ssh'; sshwrapper.write_text('#!/bin/sh\nexec '+shlex.quote(realssh)+' -F '+shlex.quote(str(sshconfig))+' "$@"\n'); sshwrapper.chmod(0o700)
  (root/'herdr-compose.yml').write_text('\n'.join(manifest)+'\n')
  # Start the controller ourselves so cleanup owns the exact child PID.
  processes.append(subprocess.Popen([str(binary),'start'],env=env,cwd=root,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL))
  time.sleep(.3)
  for i in range(2):
   run('ssh','-o','BatchMode=yes','smoke-'+str(i),'true')
  run(str(binary),'up',cwd=root)
  for i,port in enumerate(localports):
   deadline=time.monotonic()+15
   while True:
    try:
     with urllib.request.urlopen('http://127.0.0.1:'+str(port),timeout=1) as response: assert response.read()==('node-'+str(i)).encode()
     break
    except OSError:
     if time.monotonic()>deadline: raise
     time.sleep(.1)
  print(run(str(binary),'service','list',cwd=root)); print('PASS real SSH/Core: two isolated localhost nodes and distinct forwarded HTTP responses')
 finally:
  try: run(str(binary),'down',cwd=root)
  except Exception: pass
  # Stop only the dedicated smoke Core sessions while SSH listeners still exist.
  for i in range(2):
   try: run('ssh','-o','BatchMode=yes','smoke-'+str(i),'hc server stop')
   except Exception: pass
  try: run(str(hc),'server','stop')
  except Exception: pass
  for p in reversed(processes):
   if p.poll() is None:
    p.terminate()
    try: p.wait(timeout=5)
    except subprocess.TimeoutExpired: p.kill(); p.wait()
  for log in logs: log.close()
