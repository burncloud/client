#!/usr/bin/env python3
"""Audit an optional Linux CPU endurance journal independently of the harness."""
import argparse
import hashlib
import json
import math
from pathlib import Path
import re

MAX_GAP = 5.0
MAX_SUSPEND = 2.0
MAX_PROGRESS_GAP = 180.0


def need(v, message):
    if not v:
        raise ValueError(message)


def canonical(v):
    return json.dumps(v, sort_keys=True, separators=(',', ':'), allow_nan=False).encode()


def verify(journal_path, report_path, seconds, trusted_candidate):
    need(1 <= seconds <= 86400, 'invalid independently requested duration')
    report_raw = report_path.read_bytes()
    report = json.loads(report_raw)
    need(report.get('result') == 'pass' and report.get('candidate') == trusted_candidate,
         'missing completed passing report or trusted candidate mismatch')
    s = report['soak']
    need(s['requested_seconds'] == seconds and s['duration_s'] >= seconds and s['errors'] == 0 and
         s['post_soak_weight_verification'] is True and s['post_restart_real_inference'] is True,
         'report duration, errors or recovery mismatch')
    expected_counts = {k: v['success'] for k, v in s['requests'].items()}
    need(set(expected_counts) == {'text', 'embedding'} and all(type(v) is int and v > 0 for v in expected_counts.values()),
         'report lacks successful real request counts')
    prior = '0' * 64
    start = last = None
    n = 0
    completed = False
    with journal_path.open('rb') as f:
        while raw := f.readline(16385):
            need(not completed and len(raw) <= 16384 and raw.endswith(b'\n'),
                 'extra, unterminated or oversized journal record')
            e=json.loads(raw)
            need(set(e)=={'sequence','kind','previous_sha256','payload','sha256'} and
                 type(e['sequence']) is int and e['sequence']==n and e['previous_sha256']==prior,
                 'journal sequence or chain broken')
            digest=e.pop('sha256')
            need(digest==hashlib.sha256(canonical(e)).hexdigest(), 'journal record digest mismatch')
            p=e['payload']
            if n==0:
                need(e['kind']=='start' and p['candidate']==report['candidate'] and p['requested_seconds']==seconds and
                     p['elapsed_seconds']==p['boot_elapsed_seconds']==0 and
                     re.fullmatch('[0-9a-f]{64}',p['identity_sha256']) is not None and
                     re.fullmatch('[0-9a-f]{32}',p['nonce']) is not None and
                     p['counts']=={'text':0,'embedding':0},'invalid start or candidate')
                start=p
                last_progress = {k: 0.0 for k in expected_counts}
            elif e['kind']=='complete':
                need(set(p)=={'report_sha256'} and p['report_sha256']==hashlib.sha256(report_raw).hexdigest(),
                     'completed journal does not bind exact final report')
                need(last is not None and last['elapsed_seconds']>=seconds and last['counts']==expected_counts,
                     'incomplete real duration or counter mismatch')
                need(-0.001 <= last['elapsed_seconds'] - s['duration_s'] <= MAX_GAP,
                     'reported duration does not agree with final sample')
                need(s['continuity']=={'identity_sha256':start['identity_sha256'],
                                       'samples_including_start':n,'sample_tip_sha256':prior,
                                       'max_sample_gap_seconds':MAX_GAP,
                                       'max_clock_divergence_seconds':MAX_SUSPEND,
                                       'max_progress_gap_seconds':MAX_PROGRESS_GAP},
                     'report continuity commitment mismatch')
                completed=True
            else:
                need(e['kind']=='sample' and p['identity_sha256']==start['identity_sha256'],'process changed')
                dm=p['elapsed_seconds']-last['elapsed_seconds'];db=p['boot_elapsed_seconds']-last['boot_elapsed_seconds']
                need(0<=dm<=MAX_GAP and 0<=db<=MAX_GAP and abs(db-dm)<=MAX_SUSPEND and
                     abs(p['elapsed_seconds']-p['boot_elapsed_seconds'])<=MAX_SUSPEND,'clock or sampling discontinuity')
                need(set(p['counts'])==set(expected_counts) and all(type(v) is int and v>=last['counts'][k]
                     for k,v in p['counts'].items()),'invalid or regressed counters')
                for kind, count in p['counts'].items():
                    need(p['elapsed_seconds'] - last_progress[kind] <= MAX_PROGRESS_GAP,
                         'no recent successful ' + kind + ' inference')
                    if count > last['counts'][kind]:
                        last_progress[kind] = p['elapsed_seconds']
            if not completed:
                need(type(p['rss_kib']) is int and p['rss_kib']>0 and all(
                     type(p[k]) in (int,float) and math.isfinite(p[k]) and p[k]>=0
                     for k in ('elapsed_seconds','boot_elapsed_seconds')),'invalid sample data')
                last=p
            prior=digest;n+=1
    need(completed, 'journal missing terminal completion; interrupted run cannot pass')
    return {'result':'pass','requested_seconds':seconds,'samples':n-1,'journal_tip_sha256':prior,
            'counts':expected_counts,'scope':'single-process continuity evidence; not cryptographic host attestation or production SLA'}


if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--journal',type=Path,required=True)
    parser.add_argument('--report',type=Path,required=True)
    parser.add_argument('--seconds',type=int,required=True)
    parser.add_argument('--trusted-manifest',type=Path,required=True,
                        help='independently verified original artifact manifest')
    args=parser.parse_args()
    try: print(json.dumps(verify(args.journal,args.report,args.seconds,json.loads(args.trusted_manifest.read_text())),indent=2))
    except (OSError,ValueError,KeyError,TypeError,OverflowError) as e:
        raise SystemExit('continuity rejected: '+str(e)) from None
