#!/usr/bin/env python3
"""Real CPU test of Rust local sharing coordinator. Explicit nonproduction only."""
import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import runpy
import subprocess
import tempfile
import time
import threading
import urllib.error
import urllib.request

BASE = runpy.run_path(str(Path(__file__).with_name('test-runtime-resilience.py')))
require = BASE['require']
MODEL = 'burncloud-smollm2:135m'
DIGEST = 'sha256:' + BASE['CHAT_SHA']
PROMPT = 'What is the capital of France?'

def call(url, route, body=None, task=None, **extra_headers):
    headers = {'Content-Type':'application/json',**extra_headers}
    if task is not None:
        headers['Idempotency-Key'] = task
    request = urllib.request.Request(url+route,
        data=None if body is None else json.dumps(body).encode(),headers=headers)
    opener=urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(request,timeout=125) as response:
            return response.status,json.load(response)
    except urllib.error.HTTPError as error:
        with error:
            try:
                return error.code,json.load(error)
            except ValueError:
                return error.code,{}

def fault_proxy(node):
    """Local fixture: run real inference, then discard one successful response."""
    flags={'drop':False,'actual_completed':0}
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def forward(self, body=None):
            allowed=('/api/runtime','/api/admission','/api/verify','/api/generate')
            if self.path not in allowed:
                self.send_error(404)
                return
            status,result=node.request(self.path,body)
            if self.path=='/api/generate' and flags['drop']:
                require(status==200 and 'Paris' in result['response'],'fault fixture did not execute real inference')
                flags['actual_completed']+=1
                status,result=502,{'error':'test fixture discarded the actual inference response'}
            encoded=json.dumps(result).encode()
            self.send_response(status)
            self.send_header('Content-Type','application/json')
            self.send_header('Content-Length',str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

        def do_GET(self):
            self.forward()

        def do_POST(self):
            size=int(self.headers.get('Content-Length','0'))
            require(0<size<=16384,'unexpected pilot fixture body size')
            self.forward(json.loads(self.rfile.read(size)))

    server=ThreadingHTTPServer(('127.0.0.1',0),Handler)
    thread=threading.Thread(target=server.serve_forever,daemon=True)
    thread.start()
    return server,thread,flags

def main():
    parser=argparse.ArgumentParser(description=__doc__)
    for key in ('binary','manifest','chat','embed','pilot-binary','evidence-dir'):
        parser.add_argument('--'+key,type=Path,required=True)
    parser.add_argument('--authorized-nonproduction',action='store_true',required=True)
    parser.add_argument('--require-same-binary',action='store_true')
    args=parser.parse_args()
    for key in ('binary','manifest','chat','embed','pilot_binary'):
        setattr(args,key,getattr(args,key).resolve(strict=True))
    identity=BASE['candidate'](args)
    coordinator_sha=hashlib.sha256(args.pilot_binary.read_bytes()).hexdigest()
    if args.require_same_binary:
        require(coordinator_sha==identity['binary_sha256'],'coordinator differs from exact Node candidate')
    args.evidence_dir=args.evidence_dir.resolve()
    args.evidence_dir.mkdir(mode=0o700,exist_ok=False)
    ledger=args.evidence_dir/'receipts.ndjson'
    pilot_proc=None
    proxy=None
    proxy_thread=None
    nodes=[]
    checks=[]
    with tempfile.TemporaryDirectory(prefix='burncloud-rust-pilot-') as temp:
        root=Path(temp)
        try:
            for index in range(2):
                node_dir=root/f'node-{index+1}'
                node_dir.mkdir()
                node=BASE['Server'](args.binary,node_dir,4)
                nodes.append(node)
                node.env.update(BURNCLOUD_MAX_LOADED_MODELS='1')
                runtime=node.start()
                require(runtime['gpu_offload_supported'] is False,'CPU-only test required')
                result=subprocess.run([str(args.binary),'quick-deploy','chat-small','--compute','cpu',
                    '--file',str(args.chat),'--json'],env={**node.env,'BURNCLOUD_HOST':node.base},
                    cwd=node_dir,stdin=subprocess.DEVNULL,capture_output=True,text=True,timeout=180,check=True)
                data=json.loads(result.stdout)
                require(data['status']=='ready' and data['digest']==DIGEST
                    and data['real_inference']['real_result'],'real smart deploy failed')
                node.verify(MODEL,BASE['CHAT_SHA'])
            require(nodes[0].proc.pid!=nodes[1].proc.pid and nodes[0].base!=nodes[1].base,'not independent processes')
            command=[str(args.pilot_binary),'pilot','serve','--authorized-nonproduction',
                '--sha256',DIGEST,'--ledger',str(ledger)]
            proxy,proxy_thread,flags=fault_proxy(nodes[0])
            command+=['--node',f'http://127.0.0.1:{proxy.server_port}','--node',nodes[1].base]
            log=args.evidence_dir/'coordinator.log'
            with log.open('w') as handle:
                pilot_proc=subprocess.Popen(command,cwd=root,stdin=subprocess.DEVNULL,stdout=handle,stderr=handle)
            deadline=time.monotonic()+30
            while time.monotonic()<deadline:
                if pilot_proc.poll() is not None:
                    raise RuntimeError('pilot exited: '+log.read_text()[-1000:])
                match=re.search(r'BurnCloud synthetic pilot (http://127\.0\.0\.1:[0-9]+)',log.read_text())
                if match:
                    url=match.group(1)
                    break
                time.sleep(.2)
            else:
                raise RuntimeError('pilot not ready')
            body={'model':MODEL,'prompt':PROMPT,'stream':False}
            for task,expected in [('pilot-1','node-1'),('pilot-2','node-2')]:
                code,result=call(url,'/api/generate',body,task)
                require(code==200 and 'Paris' in result['response'] and
                        result['receipt']['payload']['provider']==expected,'actual inference or round robin failed')
                checks.append({'task':task,'provider':expected,'real_inference':True})
            before_fault=call(url,'/api/pilot/status')[1]['ledger']
            flags['drop']=True
            require(call(url,'/api/generate',body,'lost-response')[0]==502,
                    'ambiguous inference was retried or reported as successful')
            require(flags['actual_completed']==1,'fault did not follow a real completed inference')
            require(call(url,'/api/generate',body,'lost-response')[0]==409,'ambiguous task replay was accepted')
            require(flags['actual_completed']==1 and call(url,'/api/pilot/status')[1]['ledger']==before_fault,
                    'ambiguous task replayed or earned credits')
            flags['drop']=False
            drain=nodes[0].checked('/api/admission',{'accepting_new_work':False})['state']
            require(drain['accepting_new_work'] is False,'owner did not close node')
            status,result=call(url,'/api/generate',body,'pilot-drained')
            require(status==200 and 'Paris' in result['response'] and
                    result['receipt']['payload']['provider']=='node-2','owner-drained node was not skipped')
            skipped=nodes[0].checked('/api/admission')['state']
            require(skipped['accepted']==drain['accepted'] and skipped['rejected_draining']==drain['rejected_draining'],
                    'pilot dispatched to owner-drained node')
            checks.append({'task':'pilot-drained','provider':'node-2','node_1_intake_closed':True,'real_inference':True})
            nodes[0].checked('/api/admission',{'accepting_new_work':True})
            for task,expected in [('pilot-resumed','node-1'),('pilot-next','node-2')]:
                status,result=call(url,'/api/generate',body,task)
                require(status==200 and 'Paris' in result['response'] and
                        result['receipt']['payload']['provider']==expected,'resumed routing failed')
                checks.append({'task':task,'provider':expected,'real_inference':True})
            proxy.shutdown()
            proxy.server_close()
            proxy_thread.join(timeout=5)
            proxy=None
            nodes[0].stop()
            code,result=call(url,'/api/generate',body,'pilot-3')
            require(code==200 and 'Paris' in result['response'] and
                    result['receipt']['payload']['provider']=='node-2','actual pre-dispatch failover failed')
            checks.append({'task':'pilot-3','provider':'node-2','node_1_stopped':True,'real_inference':True})
            require(call(url,'/api/generate',body,'pilot-3')[0]==409,'duplicate not rejected')
            require(call(url,'/api/generate',{**body,'prompt':'not the fixed fixture'},'pilot-4')[0]==400,'arbitrary prompt accepted')
            require(call(url,'/api/generate',body)[0]==400,'missing request ID accepted')
            require(call(url,'/api/generate',body,'pilot-4',Origin='https://invalid.example')[0]==403,'cross-origin accepted')
            code,status=call(url,'/api/pilot/status')
            require(code==200,'status failed')
            state=status['ledger']
            require(state['receipt_count']==len(checks) and state['consumer']+sum(state['providers'].values())==10_000,'credits not conserved')
            root_hash=state['root']
            verify=[str(args.pilot_binary),'pilot','verify','--ledger',str(ledger),'--expected-root',root_hash]
            checked=json.loads(subprocess.check_output(verify,text=True))
            require(checked['verified'] and checked['ledger']==state,'independent verifier disagrees')
            rows=[json.loads(line) for line in ledger.read_text().splitlines()]
            require(len(rows)==len(checks)+1,'duplicate wrote unexpected receipt')
            rows[1]['payload']['result_sha256']='f'*64
            for i in range(1,len(rows)):
                rows[i]['payload']['previous_hash']=rows[i-1]['hash']
                rows[i]['hash']=hashlib.sha256(json.dumps(rows[i]['payload'],separators=(',',':')).encode()).hexdigest()
            tampered=args.evidence_dir/'tampered.ndjson'
            tampered.write_text(''.join(json.dumps(row)+'\n' for row in rows))
            attempt=subprocess.run([str(args.pilot_binary),'pilot','verify','--ledger',str(tampered),'--expected-root',root_hash],
                capture_output=True,text=True)
            require(attempt.returncode!=0 and 'separately retained root' in attempt.stderr,
                'fully rehashed tampered ledger not specifically rejected by pinned root')
            nodes[1].stop()
            require(call(url,'/api/generate',body,'pilot-4')[0]==503,'offline fleet returned a success')
            final=call(url,'/api/pilot/status')[1]['ledger']
            require(final==state,'negative tests changed ledger')
            report={'result':'pass','scope':'Rust local nonproduction synthetic CPU test; same-host two processes; not production Router, WAN, money or attestation',
                'node_candidate':identity,'coordinator_sha256':coordinator_sha,'same_binary':coordinator_sha==identity['binary_sha256'],
                'checks':checks,'ledger':state,'duplicate_rejected':True,'arbitrary_prompt_rejected':True,'missing_id_rejected':True,
                'cross_origin_rejected':True,'rehashed_tamper_rejected':True,'offline_fleet_rejected':True,
                'actual_completed_but_response_lost':flags['actual_completed'],'ambiguous_retry_rejected':True,'ambiguous_credit_unchanged':True,'owner_drain_pre_dispatch_skip':True,'owner_resume_accepted':True}
            (args.evidence_dir/'report.json').write_text(json.dumps(report,indent=2)+'\n')
            print(json.dumps(report,indent=2))
        finally:
            if pilot_proc is not None and pilot_proc.poll() is None:
                pilot_proc.terminate()
                try:
                    pilot_proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    pilot_proc.kill()
                    pilot_proc.wait()
            if proxy is not None:
                proxy.shutdown()
                proxy.server_close()
                proxy_thread.join(timeout=5)
            for node in nodes:
                node.stop()

if __name__=='__main__':
    main()
