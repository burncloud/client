#!/usr/bin/env python3
"""Authorized isolated NVIDIA runtime acceptance, not a GPU compile-only test.

Requires an independently pinned GPU-enabled BurnCloud binary, actual selected
nonproduction device, NVIDIA driver + nvidia-smi, and the two pinned local GGUFs.
No drivers, packages, weights, credentials or services are fetched or installed.
"""
import argparse
import csv
from datetime import datetime, timezone
import hashlib
import io
import json
import math
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys
import tempfile
import threading
import time

CHAT_SHA = 'f535f83ec568d040f88ddc04a199fa6da90923bbb41d4dcaed02caa924d6ef57'
EMBED_SHA = '797b70c4edf85907fe0a49eb85811256f65fa0f7bf52166b147fd16be2be4662'
SUPPORTED_CC = ('8.9', '10.0', '10.3')
UUID = re.compile(r'GPU-[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}')


class AcceptanceFailure(ValueError):
    """A fixed public diagnostic string, not raw driver or model output."""


def require(ok, label):
    if not ok:
        raise AcceptanceFailure(label)


def sha(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def cpu_or_gpu_preflight(binary, binary_sha, source):
    require(re.fullmatch(r'[0-9a-f]{64}', binary_sha) and re.fullmatch(r'[0-9a-f]{40}', source), 'invalid exact source/binary SHA')
    require(binary.is_file() and os.access(binary, os.X_OK) and sha(binary) == binary_sha, 'binary SHA or executable mismatch')
    readelf_env={'PATH':'/usr/bin:/bin','LC_ALL':'C'}
    header = subprocess.check_output(['readelf','-Wh',str(binary)], text=True, stderr=subprocess.DEVNULL, timeout=15, env=readelf_env)
    require('ELF64' in header and 'Advanced Micro Devices X86-64' in header,'expected Linux x86-64 ELF candidate')
    data = subprocess.check_output(['readelf','-Wd',str(binary)], text=True, stderr=subprocess.DEVNULL, timeout=15, env=readelf_env)
    require('Shared library: [libcuda.so.1]' in data, 'not a CUDA-linked candidate (actual libcuda.so.1 dependency required)')
    require(not re.search(r'\((?:RPATH|RUNPATH)\)',data), 'reject candidate with embedded runtime search path')


def device_buffer_and_layers(log):
    # Pinned llama-cpp-sys-2 model.cpp prints an offload layer summary and
    # buffer sizes; layer summary alone can reflect a requested placement.
    # CUDA_Host is NOT a device-resident model buffer.
    offload = [(int(a), int(b)) for a,b in re.findall(r'\boffloaded\s+(\d+)/(\d+) layers to GPU\b',log)]
    device = [float(n) for n in re.findall(r'\bCUDA\d+\s+model buffer size\s*=\s*([0-9]+(?:\.[0-9]+)?)\s*MiB\b',log)]
    require(len(offload)==1 and 0 <= offload[0][0] <= offload[0][1] and offload[0][1]>0, 'missing/ambiguous backend layer evidence')
    return {'layers_offloaded':offload[0][0], 'layers_reported_total':offload[0][1], 'cuda_device_model_buffer_mib':round(sum(device),2)}


def memory_for_pid(text, pid, gpu_uuid):
    """Filter nvidia-smi CSV before retaining any process data."""
    rows=[]
    for r in csv.reader(io.StringIO(text), skipinitialspace=True):
        if not r or not any(x.strip() for x in r):
            continue
        if len(r)==1 and r[0].strip()=='No running processes found':
            continue
        require(len(r)==3,'unexpected process telemetry shape')
        p,device,mem=(x.strip() for x in r)
        if p!=str(pid) or device!=gpu_uuid:
            continue
        require(mem.isdecimal(), 'process memory telemetry unavailable (not zero)')
        rows.append(int(mem))
    require(len(rows)<=1,'ambiguous selected PID/device process telemetry')
    return rows[0] if rows else None


def sm_for_pid(text, pid, index):
    """Parse pmon `gpu pid type sm ...` rows, ignore other processes."""
    values=[]
    for line in text.splitlines():
        row=line.split()
        if not row or line.lstrip().startswith('#'):
            continue
        if len(row)<4 or row[0]!=str(index) or row[1]!=str(pid):
            continue
        if row[3]=='-':
            continue
        require(row[3].isdecimal() and int(row[3])<=100,'invalid SM utilization sample')
        values.append(int(row[3]))
    return values


def smi(args):
    # No user environment credentials inherited; driver and utilities must
    # already be correctly installed on the explicitly authorized host.
    p=subprocess.run(['nvidia-smi',*args], env={'PATH':'/usr/bin:/bin','LC_ALL':'C'},
                     stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                     text=True, timeout=20)
    require(p.returncode==0, 'nvidia-smi command unavailable/failed for selected device')
    return p.stdout


def device_info(uuid, expected_cc):
    require(UUID.fullmatch(uuid),'explicit physical GPU UUID required (no wildcard or MIG device)')
    require(expected_cc in SUPPORTED_CC,'unsupported acceptance compute capability')
    raw=smi(['-i',uuid,'--query-gpu=uuid,index,name,compute_cap,driver_version,memory.total,mig.mode.current','--format=csv,noheader,nounits'])
    rows=list(csv.reader(io.StringIO(raw),skipinitialspace=True));require(len(rows)==1 and len(rows[0])==7,'ambiguous selected device metadata')
    got,index,name,cc,driver,memory,mig=(x.strip() for x in rows[0]);require(got==uuid and index.isdecimal() and cc==expected_cc and memory.isdecimal(),'wrong GPU UUID/compute capability or missing device metadata')
    # MIG prevents attributable pmon SM telemetry. Ada consumer devices
    # may report MIG as unsupported; Blackwell must explicitly be disabled.
    mig_value=mig.lower().strip('[]')
    require(mig_value=='disabled' or (cc=='8.9' and mig_value in ('n/a','not supported')),
            'MIG must be disabled or explicitly unsupported on Ada')
    return {'device_uuid_sha256':hashlib.sha256(uuid.encode()).hexdigest(), 'index':int(index), 'name':name, 'compute_capability':cc,'driver_version':driver,'memory_total_mib':int(memory),'mig_mode':mig}


def gpu_driver_present(pid, binary_sha):
    require(sha(Path(f'/proc/{pid}/exe'))==binary_sha,'running server executable hash differs')
    data=Path(f'/proc/{pid}/maps').read_text(errors='replace')
    mappings=[l for l in data.splitlines() if re.search(r'/libcuda\.so(?:\.[\d.]+)?(?:\s|$)',l)]
    require(mappings and not any('/stubs/' in l for l in mappings),'real mapped driver not established or runtime stub detected')
    return True


def check_arm(label, result, positive):
    placement=result['placement']; peak=result['resident_process_gpu_memory_mib']
    require(result['real_inference'] and result['driver_mapped'], label+' did not prove actual inference/driver mapping')
    if positive:
        require(placement['layers_offloaded']>0 and placement['cuda_device_model_buffer_mib']>0,'positive request did not prove GPU-resident model buffers')
        require(type(peak) is int and peak>0,'no observed matching PID/device GPU-memory row')
        require(result['sm_utilization_samples'] and max(result['sm_utilization_samples'])>0,'no attributable positive SM utilization; test inconclusive (not CPU fallback pass)')
    else:
        require(placement['layers_offloaded']==0 and placement['cuda_device_model_buffer_mib']==0,'num_gpu=0 control placed model on CUDA')
        # A CUDA context can retain some GPU memory even for a CPU model.
        # Do not require literal zero process/card memory.


def query_memory(uuid,pid):
    return memory_for_pid(smi(['-i',uuid,'--query-compute-apps=pid,gpu_uuid,used_gpu_memory','--format=csv,noheader,nounits']),pid,uuid)


def arm(args, server_class, device, model_path, model_sha, modality, positive):
    label=f'{modality}-'+('gpu' if positive else 'cpu-control')
    with tempfile.TemporaryDirectory(prefix='burncloud-gpu-acceptance-') as temp:
        root=Path(temp);server=server_class(args.binary,root,1)
        # Discard inherited endpoints, proxy keys, LD_LIBRARY_PATH and CUDA
        # selection. Only the caller-selected UUID is visible to the server.
        server.env={'PATH':'/usr/bin:/bin','HOME':str(root),'XDG_CONFIG_HOME':str(root/'config'),
                    'XDG_DATA_HOME':str(root/'data'),'XDG_CACHE_HOME':str(root/'cache'),
                    'CUDA_VISIBLE_DEVICES':args.gpu_uuid,'BURNCLOUD_DEBUG':'1','BURNCLOUD_HOST':'127.0.0.1:0',
                    'BURNCLOUD_MODELS':str(root/'models'),'BURNCLOUD_REGISTRY':'off','BURNCLOUD_P2P':'off',
                    'BURNCLOUD_MAX_QUEUE':'1','BURNCLOUD_MAX_LOADED_MODELS':'1','BURNCLOUD_NUM_THREAD':'1','TOKIO_WORKER_THREADS':'2'}
        try:
            runtime=server.start();require(runtime['gpu_offload_supported'] is True,'runtime does not advertise CUDA offload support')
            pid=server.proc.pid;require(gpu_driver_present(pid,args.binary_sha256),'driver mapping missing')
            server.install('gpu-check',model_path,model_sha)
            require(server.checked('/api/ps')['models']==[],'model already resident before explicit arm')
            baseline=query_memory(args.gpu_uuid,pid)
            options={'num_gpu':10000 if positive else 0,'num_thread':1,'temperature':0,'num_predict':16,'seed':42}
            if modality=='chat':
                path='/api/generate';payload={'model':'gpu-check','prompt':'What is the capital of France?','stream':False,'keep_alive':'60s','options':options}
                def check(body):
                    require(body.get('done') is True and body.get('eval_count',0)>0 and 'Paris' in body.get('response',''),'real chat fixture failed')
                    return body['eval_count']
            else:
                path='/api/embed';payload={'model':'gpu-check','input':'hello world','keep_alive':'60s','options':options}
                def check(body):
                    vector=body.get('embeddings',[[]])[0]
                    require(len(vector)==384 and all(isinstance(x,(int,float)) and math.isfinite(x) for x in vector),'real embedding fixture failed')
                    return len(vector)
            first=server.checked(path,payload);check(first)
            resident=server.checked('/api/ps')['models'];require(any(x.get('digest')==model_sha and x.get('name')=='gpu-check:latest' for x in resident),'pinned model not warm/resident')
            # Repeated bounded real requests keep the model resident while
            # sampling process-specific memory and SM utilization.
            samples=[];sm=[];stop=threading.Event();fail=[];pmon_unavailable=[]
            def sample():
                try:
                    while not stop.is_set():
                        samples.append(query_memory(args.gpu_uuid,pid))
                        if not pmon_unavailable:
                            try:
                                sm.extend(sm_for_pid(smi(['pmon','-i',str(device['index']),'-s','u','-c','1']),pid,device['index']))
                            except (ValueError, subprocess.TimeoutExpired):
                                # Preserve memory/placement and actual inference evidence
                                # even if the driver doesn't expose SM samples (e.g. MIG).
                                # An empty SM series cannot pass positive GPU acceptance.
                                pmon_unavailable.append(True)
                        stop.wait(.25)
                except Exception:
                    fail.append(True)
            start=time.monotonic();worker=threading.Thread(target=sample,daemon=True);worker.start()
            calls=0;units=0
            try:
                while time.monotonic()-start<args.seconds or calls<2:
                    require(time.monotonic()-start<args.seconds+120,'bounded inference window expired')
                    units+=check(server.checked(path,payload));calls+=1
            finally:
                stop.set();worker.join(timeout=45)
            require(not worker.is_alive() and not fail,'process telemetry unsupported or sampling failed')
            elapsed=time.monotonic()-start
            final=query_memory(args.gpu_uuid,pid)
            gpu_driver_present(pid,args.binary_sha256)
            server.verify('gpu-check',model_sha)
            placement=device_buffer_and_layers((root/'server-1.log').read_text(errors='replace'))
            observed=[x for x in samples+[final] if x is not None]
            result={'label':label,'requested_num_gpu':options['num_gpu'],'real_inference':True,'driver_mapped':True,
                    'model_sha256':model_sha,'calls':calls,'output_units':units,'seconds':round(elapsed,3),
                    'baseline_process_gpu_memory_mib':baseline,'resident_process_gpu_memory_mib':max(observed) if observed else None,
                    'memory_samples_mib':samples,'sm_utilization_samples':sm,'pmon_unavailable':bool(pmon_unavailable),'placement':placement,
                    'note':'process samples not exact peak; null indicates no matching process row; API size_vram is policy, not telemetry'}
            return result
        finally:
            server.stop()


def compare_control(control, gpu):
    peak=gpu['resident_process_gpu_memory_mib'];base=control['resident_process_gpu_memory_mib'];warm_baseline=gpu['baseline_process_gpu_memory_mib']
    # Context memory may be nonzero in either arm. Compare against each
    # observed baseline; absence of a matching process row is not measured 0.
    observed=[v for v in (base,warm_baseline) if v is not None]
    require(type(peak) is int and peak>0 and all(peak>v for v in observed), 'no positive resident memory increment over observed control/baseline')


def main():
    p=argparse.ArgumentParser(description=__doc__)
    for key in ('binary','chat','embed','report'):
        p.add_argument('--'+key,type=Path,required=True)
    p.add_argument('--binary-sha256',required=True);p.add_argument('--source-sha',required=True);p.add_argument('--gpu-uuid',required=True)
    p.add_argument('--expected-cc',required=True,choices=SUPPORTED_CC)
    p.add_argument('--seconds',type=int,default=8);p.add_argument('--authorized-nonproduction',action='store_true',required=True)
    args=p.parse_args()
    require(sys.platform.startswith('linux') and args.authorized_nonproduction and 5<=args.seconds<=60,'authorized isolated Linux and bounded 5–60s warm samples required')
    for name in ('binary','chat','embed'):setattr(args,name,getattr(args,name).resolve(strict=True))
    require(not args.report.exists() and not args.report.is_symlink(), 'report already exists; cannot overwrite')
    require(args.report.parent.is_dir() and os.access(args.report.parent, os.W_OK), 'report parent must already be writable')
    cpu_or_gpu_preflight(args.binary,args.binary_sha256,args.source_sha)
    require(sha(args.chat)==CHAT_SHA and sha(args.embed)==EMBED_SHA,'fixed fixture digest mismatch')
    device=device_info(args.gpu_uuid,args.expected_cc)
    server_class=runpy.run_path(str(Path(__file__).with_name('test-runtime-resilience.py')))['Server']
    results=[];phase='initial';reason=None
    try:
        for name,path,pin in [('chat',args.chat,CHAT_SHA),('embedding',args.embed,EMBED_SHA)]:
            phase=name+' CPU control'
            control=arm(args,server_class,device,path,pin,name,False);results.append(control)
            check_arm(phase,control,False)
            phase=name+' positive GPU'
            gpu=arm(args,server_class,device,path,pin,name,True);results.append(gpu)
            check_arm(phase,gpu,True)
            compare_control(control,gpu)
        require(sha(args.binary)==args.binary_sha256,'candidate changed during acceptance')
    except AcceptanceFailure as exc:
        reason=str(exc)  # only fixed labels above, not raw tool/driver output
    except Exception as exc:
        reason='unexpected test error: '+type(exc).__name__
    outcome='pass' if reason is None else 'inconclusive'
    report={'result':outcome,'scope':'actual selected physical NVIDIA GPU; independent num_gpu=0 vs explicit positive, pinned same ELF; not other devices, multi-GPU, WAN or SLA',
            'source_sha':args.source_sha,'binary_sha256':args.binary_sha256,'device':device,'captured_at':datetime.now(timezone.utc).isoformat(),'arms':results}
    if reason is not None:report.update(failed_phase=phase,reason=reason)
    with args.report.open('x',encoding='utf-8') as f:json.dump(report,f,indent=2);f.write('\n')
    print(json.dumps({'result':outcome,'device':device,'source_sha':args.source_sha,'binary_sha256':args.binary_sha256,'arms':[r['label'] for r in results],'reason':reason},indent=2))
    if reason is not None:raise SystemExit(1)


if __name__=='__main__':
    main()
