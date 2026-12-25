#!/usr/bin/env python3
"""Actual loopback CPU owner-controlled admission test of an extracted candidate."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import runpy
import time

BASE=runpy.run_path(str(Path(__file__).with_name('test-runtime-resilience.py')))
require=BASE['require']
native=BASE['native_payload']
real_text=BASE['require_real_text']


def wait_state(server, predicate, seconds=20):
    deadline=time.monotonic()+seconds
    while time.monotonic()<deadline:
        status=server.checked('/api/admission')
        if predicate(status):
            return status
        time.sleep(.02)
    raise RuntimeError('admission state not observed')


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    for name in ('binary','manifest','chat','embed'):
        parser.add_argument('--'+name,type=Path,required=True)
    args=parser.parse_args()
    for name in ('binary','manifest','chat','embed'):
        setattr(args,name,getattr(args,name).resolve(strict=True))
    identity=BASE['candidate'](args)
    with BASE['isolated'](args.binary,2) as (server,runtime):
        require(runtime['gpu_offload_supported'] is False,'CPU-only test')
        server.install('resilience-chat',args.chat,BASE['CHAT_SHA'])
        server.install('resilience-embed',args.embed,BASE['EMBED_SHA'])
        initial=server.checked('/api/admission')
        require(initial['state']['accepting_new_work'] and initial['state']['queue_capacity']==2,
                'initial intake mismatch')
        real_text(server.checked('/api/generate',native(8)))
        before=wait_state(server,lambda s:s['state']['active']==0 and s['state']['queued']==0)
        # A real long request and queued request, not a fabricated metric.
        long=native(512)
        long['prompt']='List the integers from 1 to 500, separated by commas. Start with 1, 2, 3,'
        with ThreadPoolExecutor(max_workers=2) as pool:
            active=pool.submit(server.request,'/api/generate',long)
            wait_state(server,lambda s:s['state']['active']==1)
            queued=pool.submit(server.request,'/api/generate',native(32))
            observed=wait_state(server,lambda s:s['state']['active']==1 and s['state']['queued']==1)
            close=server.checked('/api/admission',{'accepting_new_work':False})
            require(close['state']['accepting_new_work'] is False,'owner control did not close intake')
            messages=[{'role':'user','content':'What is the capital of France?'}]
            valid=[
                ('/api/generate',native(8)),
                ('/api/chat',{'model':'resilience-chat','messages':messages,'stream':False}),
                ('/api/generate',{'model':'resilience-chat','keep_alive':'5m','stream':False}),
                ('/api/embed',{'model':'resilience-embed','input':'synthetic'}),
                ('/api/embeddings',{'model':'resilience-embed','prompt':'synthetic'}),
                ('/v1/embeddings',{'model':'resilience-embed','input':'synthetic'}),
                ('/v1/completions',{'model':'resilience-chat','prompt':'synthetic','max_tokens':8}),
                ('/v1/chat/completions',{'model':'resilience-chat','messages':messages,'max_tokens':8}),
                ('/v1/messages',{'model':'resilience-chat','messages':messages,'max_tokens':8,'stream':False}),
                ('/v1/responses',{'model':'resilience-chat','input':'synthetic','max_output_tokens':8}),
            ]
            rejected=[]
            for path,body in valid:
                status,result=server.request(path,body)
                require(status==503 and 'draining' in json.dumps(result),f'{path} did not reject intake: {status}')
                rejected.append(path)
            for job in (active,queued):
                status,result=job.result(timeout=120)
                require(status==200,'already admitted work was canceled')
                real_text(result)
        closed=wait_state(server,lambda s:s['drained'])
        require(closed['state']['accepted']==before['state']['accepted']+2,'unadmitted request counted')
        require(closed['state']['completed']==before['state']['completed']+2,'admitted work did not complete')
        require(closed['state']['rejected_draining']==before['state']['rejected_draining']+len(rejected),
                'rejected intake count mismatch')
        # Explicit unload is permitted during drain; not a new inference receipt.
        unload=server.checked('/api/generate',{'model':'resilience-chat','keep_alive':0,'stream':False})
        require(unload.get('done') is True,'maintenance unload denied')
        require(server.checked('/api/admission')['state']['accepted']==closed['state']['accepted'],
                'maintenance counted as work')
        resumed=server.checked('/api/admission',{'accepting_new_work':True})
        require(resumed['state']['accepting_new_work'] and not resumed['drained'],'resume failed')
        real_text(server.checked('/api/generate',native(8)))
        final=wait_state(server,lambda s:s['state']['active']==0 and s['state']['queued']==0)
        require(final['state']['completed']==closed['state']['completed']+1,'resume did not execute')
        print(json.dumps({'result':'pass','candidate':identity,'actual_observed_active_queued':observed,
             'closed':closed,'resumed_final':final,'rejected_routes':rejected,
             'scope':'local CPU worker intake; no physical GPU release or WAN claim'},indent=2))


if __name__=='__main__':
    main()
