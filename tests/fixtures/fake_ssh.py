#!/usr/bin/env python3
"""Log isolated SSH setup/forward calls; never access a host or user config."""
import json,os,signal,socket,sys,time
from pathlib import Path
root=Path(os.environ['FAKE_CORE_DIR']); root.mkdir(parents=True,exist_ok=True)
with (root/'ssh.jsonl').open('a') as f: f.write(json.dumps(sys.argv[1:])+'\n')
if '-G' in sys.argv:
 host=sys.argv[-1]; print('hostname '+host+'\nuser fixture\nport 22\nidentityfile '+os.environ['HOME']+'/.ssh/fixture')
elif '-N' in sys.argv or any(a.startswith('-N') for a in sys.argv[1:]):
 if '-L' in sys.argv:
  spec=sys.argv[sys.argv.index('-L')+1].split(':'); listener=socket.socket(); listener.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1); listener.bind((spec[0],int(spec[1]))); listener.listen()
  print('debug1: Local forwarding listening on 127.0.0.1 port '+spec[1]+'.',file=sys.stderr,flush=True)
 for argument in sys.argv:
  if argument.startswith('LocalCommand=printf '): print(argument.split(' ',1)[1],end='',flush=True)
 signal.signal(signal.SIGTERM,lambda *_:sys.exit(0))
 listener.settimeout(.2)
 while True:
  try:
   connection,_=listener.accept()
   with connection:
    connection.settimeout(1); connection.recv(4096)
    body=json.dumps({'host':sys.argv[-1],'remote':int(spec[3])}).encode()
    connection.sendall(b'HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: '+str(len(body)).encode()+b'\r\n\r\n'+body)
  except socket.timeout: pass
