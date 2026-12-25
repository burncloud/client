"""Actual same-host sender/receiver CLI harness test, no public relay."""
import argparse
import copy
import runpy
import hashlib
import json
import os
import re
import select
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import time

def digest(path):
    with path.open('rb') as f:return hashlib.file_digest(f,'sha256').hexdigest()

def main():
    p=argparse.ArgumentParser()
    p.add_argument('--binary',required=True,type=Path)
    p.add_argument('--fixture',required=True,type=Path)
    p.add_argument('--sha256',required=True)
    p.add_argument('--receiver',type=Path,default=Path(__file__).resolve().with_name('benchmark-peer-receiver.py'))
    p.add_argument('--sender',type=Path,default=Path(__file__).resolve().with_name('benchmark-peer-sender.py'))
    args=p.parse_args()
    binary=args.binary.resolve(strict=True); fixture=args.fixture.resolve(strict=True)
    assert digest(fixture)==args.sha256
    sender=args.sender.resolve(strict=True)
    size=fixture.stat().st_size
    with tempfile.TemporaryDirectory(prefix='node-wan-sender-loopback-') as temp:
        root=Path(temp);procs=[]
        def argv(name):
            return [sys.executable,str(sender),'--binary',str(binary),'--binary-sha256',digest(binary),
                    '--fixture',str(fixture),'--sha256',args.sha256,'--mode','direct',
                    '--upload-bps',str(2*1024*1024),'--hold-seconds','180',
                    '--ticket-file',str(root/f'{name}.ticket'),'--report',str(root/f'{name}.json')]
        bad=root/'existing.ticket';bad.write_text('keep intact')
        result=subprocess.run(argv('existing'),capture_output=True,text=True,timeout=15)
        assert result.returncode!=0 and bad.read_text()=='keep intact' and not (root/'existing.json').exists()
        print('existing ticket preserved: PASS',flush=True)
        protected=root/'protected.json';protected.write_text('do not overwrite')
        bad=argv('protected')
        result=subprocess.run(bad,capture_output=True,text=True,timeout=15)
        assert result.returncode!=0 and protected.read_text()=='do not overwrite'
        assert not (root/'protected.ticket').exists()
        print('existing sender report preserved: PASS',flush=True)
        wrong=argv('bad-pin');wrong[wrong.index('--sha256')+1]='0'*64
        result=subprocess.run(wrong,capture_output=True,text=True,timeout=15)
        assert result.returncode!=0 and not (root/'bad-pin.ticket').exists()
        print('wrong weight pin rejected before share: PASS',flush=True)
        unsafe=root/'unsafe';unsafe.mkdir(mode=0o777);unsafe.chmod(0o777)
        bad=argv('unsafe-dir');bad[bad.index('--ticket-file')+1]=str(unsafe/'test.ticket')
        result=subprocess.run(bad,capture_output=True,text=True,timeout=15)
        assert result.returncode!=0 and not (unsafe/'test.ticket').exists()
        print('unsafe writable ticket directory rejected before share: PASS',flush=True)
        try:
            for name in ['a','b']:
                f=(root/f'{name}.log').open('wb')
                proc=subprocess.Popen(argv(name),stdout=f,stderr=f,stdin=subprocess.DEVNULL)
                f.close();procs.append(proc)
            deadline=time.monotonic()+45
            while time.monotonic()<deadline:
                assert all(x.poll() is None for x in procs)
                if all((root/f'{name}.ticket').is_file() and
                       (root/f'{name}.ticket').stat().st_size>0 for name in ['a','b']):break
                time.sleep(.1)
            else: raise RuntimeError('sender readiness timed out')
            tickets=[]
            for name in ['a','b']:
                path=root/f'{name}.ticket'
                assert stat.S_IMODE(path.stat().st_mode)==0o600
                t=path.read_text().strip();assert t.startswith('burncloud1_')
                tickets.append(t)
            assert tickets[0]!=tickets[1]
            report=root/'receiver.json'
            cmd=[sys.executable,str(args.receiver.resolve(strict=True)),'--binary',str(binary),'--binary-sha256',digest(binary),
                 '--sha256',args.sha256,'--size',str(size),'--mode','direct','--min-sources','2','--deadline','90',
                 '--report',str(report)]
            subprocess.run(cmd,input='\n'.join(tickets)+'\n',text=True,check=True,timeout=120)
            data=json.loads(report.read_text());assert data['verified'] and data['binary_pin_verified'] and data['peer_bytes']==size
            assert data['origin_bytes']==data['reused_bytes']==0
            assert len(data['sources'])==2 and all(x['bytes']>0 for x in data['sources'])
            assert sum(x['bytes'] for x in data['sources'])==size
            for src in data['sources']:
                assert sum(src['sampled_route_bytes'].values())==src['bytes'] and src['sampled_route_bytes']['relay']==0
            print('cold actual two-source delivery, SHA and route accounting: PASS',flush=True)
            validate_sources=runpy.run_path(str(args.receiver))['validate_sources']
            observed={'status':'success','total':size,'completed':size,'peers':2,'sources':data['sources']}
            assert validate_sources(observed,size,2,2,'direct')==data['sources']
            bad_states=[]
            bad=copy.deepcopy(observed);bad['sources'][1]['node_id']=bad['sources'][0]['node_id'];bad_states.append(bad)
            bad=copy.deepcopy(observed);bad['sources'][0]['bytes']=0;bad_states.append(bad)
            bad=copy.deepcopy(observed);bad['sources'][0]['sampled_route_bytes']['direct']+=1;bad_states.append(bad)
            bad=copy.deepcopy(observed);bad['sources'][0]['sampled_route_bytes']['direct']-=1;bad['sources'][0]['sampled_route_bytes']['relay']+=1;bad_states.append(bad)
            bad=copy.deepcopy(observed);bad['sources'][0]['bytes']=True;bad_states.append(bad)
            bad=copy.deepcopy(observed);bad['sources']=bad['sources'][:1];bad['peers']=1;bad_states.append(bad)
            bad=copy.deepcopy(observed);bad['status']='interrupted';bad_states.append(bad)
            bad=copy.deepcopy(observed);bad['sources'][0]['route']='relay';bad_states.append(bad)
            bad=copy.deepcopy(observed);bad['sources'][0]['last_route']='relay';bad_states.append(bad)
            bad=copy.deepcopy(observed);bad['total']=float(size);bad_states.append(bad)
            bad=copy.deepcopy(observed);bad['sources'][0]['node_id']='invalid';bad_states.append(bad)
            for bad in bad_states:
                try:validate_sources(bad,size,2,2,'direct')
                except RuntimeError:pass
                else:raise AssertionError('false contributor accounting accepted')
            print('eleven synthetic contributor-accounting counterexamples rejected: PASS',flush=True)
            # Two copies of the same still-live authorization must not be
            # accepted as two contributing sources. This is an actual cold
            # peer fetch, not just an input-count or synthetic check.
            duplicate=root/'duplicate.json'
            bad=cmd[:];bad[bad.index('--report')+1]=str(duplicate)
            result=subprocess.run(bad,input=tickets[0]+'\n'+tickets[0]+'\n',
                                  text=True,capture_output=True,timeout=120)
            assert result.returncode!=0 and not duplicate.exists()
            assert all(t not in (result.stdout+result.stderr) for t in tickets)
            assert 'not enough verified sources' in result.stderr
            print('duplicated live ticket cannot masquerade as two sources: PASS',flush=True)
            for proc in procs:proc.terminate()
            for proc in procs:assert proc.wait(timeout=15)==0
            senders=[]
            for name,ticket in zip(['a','b'],tickets):
                assert not (root/f'{name}.ticket').exists()
                src=json.loads((root/f'{name}.json').read_text())
                assert src['share_revoked'] and src['binary_sha256']==digest(binary)
                assert src['weight_sha256']==args.sha256
                assert src['uploaded_application_bytes']>0
                assert ticket not in (root/f'{name}.log').read_text()
                assert ticket not in (root/f'{name}.json').read_text()
                senders.append(src)
            assert {x['local_node_id'] for x in senders}=={x['node_id'] for x in data['sources']}
            print('private grants removed, explicit revoke, no ticket logs: PASS',flush=True)
            print(json.dumps({'source_reports':senders,'receiver':data,'scope':'same host direct-only loopback, not WAN'},indent=2))
            insufficient=root/'insufficient.json'
            bad=cmd[:]
            bad[bad.index('--report')+1]=str(insufficient)
            result=subprocess.run(bad,input=tickets[0]+'\n',text=True,capture_output=True,timeout=10)
            assert result.returncode!=0 and not insufficient.exists()
            assert tickets[0] not in (result.stdout+result.stderr)
            print('insufficient source input rejected without token or report: PASS')
            bad_pin=cmd[:];bad_pin[bad_pin.index('--report')+1]=str(root/'bad-receiver.json')
            bad_pin[bad_pin.index('--binary-sha256')+1]='0'*64
            result=subprocess.run(bad_pin,input='\n'.join(tickets)+'\n',text=True,capture_output=True,timeout=10)
            assert result.returncode!=0 and not (root/'bad-receiver.json').exists()
            assert all(t not in (result.stdout+result.stderr) for t in tickets)
            print('wrong receiver binary pin refused without token or report: PASS')
            # Reuse a now-dead revoked ticket against a fresh receiver, never
            # interpret a prior output as a fresh successful report.
            rejected=root/'revoked.json'
            bad=cmd[:]
            bad[bad.index('--report')+1]=str(rejected)
            bad[bad.index('--deadline')+1]='5'
            bad[bad.index('--min-sources')+1]='1'
            result=subprocess.run(bad,input=tickets[0]+'\n',text=True,capture_output=True,timeout=20)
            assert result.returncode!=0 and not rejected.exists()
            assert tickets[0] not in (result.stdout+result.stderr)
            print('stopped source grant refused, no report or token: PASS')
            # Force-kill a separate isolated sender owner after readiness.
            # Its child must not continue listening on an unattended grant.
            killed=root/'killed.ticket'
            killed_log=root/'killed.log'
            killed_tmp=root/'killed-tmp';killed_tmp.mkdir()
            with killed_log.open('wb') as f:
                owner=subprocess.Popen(argv('killed'),stdout=f,stderr=f,stdin=subprocess.DEVNULL,
                                       env={**os.environ,'TMPDIR':str(killed_tmp)})
            procs.append(owner)
            deadline=time.monotonic()+45
            while time.monotonic()<deadline:
                assert owner.poll() is None
                match=re.search(r'Source ready \(pid=([0-9]+)\)',killed_log.read_text())
                if killed.is_file() and killed.stat().st_size and match:
                    break
                time.sleep(.1)
            else:raise RuntimeError('kill-test source readiness timed out')
            private=killed.read_text().strip()
            child_pid=int(match.group(1))
            # pidfd observes actual exit, including a zombie, without
            # relying on a readable /proc task/children or PID reuse.
            descriptor=os.pidfd_open(child_pid)
            try:
                poller=select.poll();poller.register(descriptor,select.POLLIN)
                assert not poller.poll(0), 'source unexpectedly exited before kill'
                owner.kill();assert owner.wait(timeout=10)!=0
                assert poller.poll(10000), 'source child survived owner death'
            finally:
                os.close(descriptor)
            assert not (root/'killed.json').exists()
            assert private not in killed_log.read_text()
            # The stale 0600 ticket may remain after SIGKILL, but a new
            # receiver must not fetch from the dead sender.
            bad=cmd[:];bad[bad.index('--report')+1]=str(root/'killed-receive.json')
            bad[bad.index('--deadline')+1]='40';bad[bad.index('--min-sources')+1]='1'
            result=subprocess.run(bad,input=private+'\n',text=True,capture_output=True,timeout=50)
            assert result.returncode!=0 and not (root/'killed-receive.json').exists()
            assert private not in (result.stdout+result.stderr)
            print('forced owner death stops isolated source; stale private ticket cannot fetch: PASS')
        finally:
            for proc in procs:
                if proc.poll() is None:
                    proc.terminate()
                    try:proc.wait(timeout=15)
                    except subprocess.TimeoutExpired:proc.kill();proc.wait()

if __name__=='__main__':main()
