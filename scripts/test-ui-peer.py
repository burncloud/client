#!/usr/bin/env python3
"""Actual browser-driven cold direct-only, same-host, two-source GGUF receive.

Isolated synthetic fixtures and temporary private tickets; no public relays,
customer data, traces, network identifiers or live credentials in evidence.
"""
import argparse
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import re
import runpy
import stat
import subprocess
import sys
import tempfile
import time
import urllib.request

from playwright.sync_api import sync_playwright

EMBED_SHA = '797b70c4edf85907fe0a49eb85811256f65fa0f7bf52166b147fd16be2be4662'
MODEL = 'ui-peer-embedding'


def digest(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def api(base, path, body=None):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(base + path, data=data, headers={'Content-Type': 'application/json'})
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(req, timeout=15) as response:
        return json.load(response)


class AcceptanceFailure(RuntimeError):
    """Fixed, public test assertions only; never instantiate with UI/API text."""


def require(condition, label):
    if not condition:
        raise AcceptanceFailure(label)


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def test(args, manifest, root, out):
    root.mkdir(mode=0o700)
    fixture_size = args.fixture.stat().st_size
    binary_sha = manifest['binary_sha256']
    senders, logs = [], []
    receiver = None
    phase = 'start isolated sources'
    try:
        for n in ('a', 'b'):
            log_path = root / f'{n}.log'
            log = log_path.open('wb')
            logs.append(log)
            senders.append(subprocess.Popen([
                sys.executable, str(args.sender), '--binary', str(args.binary), '--binary-sha256', binary_sha,
                '--fixture', str(args.fixture), '--sha256', EMBED_SHA, '--mode', 'direct',
                '--upload-bps', str(2 * 1024 * 1024), '--hold-seconds', '180',
                '--ticket-file', str(root / f'{n}.ticket'), '--report', str(root / f'{n}.json'),
            ], stdin=subprocess.DEVNULL, stdout=log, stderr=log))
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            require(all(p.poll() is None for p in senders), 'source terminated before readiness')
            if all((root / f'{n}.ticket').is_file() and (root / f'{n}.ticket').stat().st_size for n in ('a', 'b')):
                break
            time.sleep(.1)
        else:
            raise RuntimeError('source readiness timeout')
        tickets = []
        for n in ('a', 'b'):
            path = root / f'{n}.ticket'
            require(stat.S_IMODE(path.stat().st_mode) == 0o600, 'source ticket not private')
            ticket = path.read_text().strip()
            require(ticket.startswith('burncloud1_') and len(ticket.splitlines()) == 1, 'invalid source ticket')
            tickets.append(ticket)
        require(tickets[0] != tickets[1], 'duplicate source tickets')
        phase = 'start isolated registry-disabled direct receiver'
        receiver_log = root / 'receiver.log'
        env = {'HOME': str(root), 'PATH': str(root), 'BURNCLOUD_MODELS': str(root / 'receiver-models'),
               'BURNCLOUD_REGISTRY': 'off', 'BURNCLOUD_HOST': '127.0.0.1:0', 'BURNCLOUD_P2P': 'direct',
               'BURNCLOUD_P2P_PORT': '0', 'BURNCLOUD_NUM_THREAD': '1', 'TOKIO_WORKER_THREADS': '2'}
        with receiver_log.open('wb') as log:
            receiver = subprocess.Popen([str(args.binary), 'serve'], env=env,
                                        stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            require(receiver.poll() is None, 'receiver exited before readiness')
            match = re.search(r'http://127\.0\.0\.1:[0-9]+', receiver_log.read_text(errors='replace'))
            if match:
                break
            time.sleep(.1)
        else:
            raise RuntimeError('receiver readiness timeout')
        base = match.group()
        runtime = api(base, '/api/runtime')
        require(runtime['runtime'] == 'burncloud-node' and runtime['inference'] is True
                and runtime['gpu_offload_supported'] is False and runtime['version'] == manifest['version'], 'wrong runtime')
        require(not api(base, '/api/tags')['models'], 'receiver was not cold')
        state = api(base, '/api/p2p')
        require(state['enabled'] and not state['relay'] and state['downloaded'] == 0, 'receiver not direct-only cold')
        captures = []
        def capture(page, name):
            # Capture only when inputs were cleared normally and private panel hidden.
            require(page.evaluate("!document.querySelector('#privateIn').value && !document.querySelector('#shareTicket').value && !document.querySelector('#ticketLabel').textContent && document.querySelector('#privatePanel').hidden"), 'private fields not cleared')
            path = out / name
            page.screenshot(path=str(path), animations='disabled')
            captures.append({'file': name, 'sha256': digest(path), 'viewport': page.viewport_size,
                             'captured_at': datetime.now(timezone.utc).isoformat()})
        phase = 'actual browser transfer and inference'
        with sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=str(args.browser), headless=True, args=['--disable-dev-shm-usage'])
            outside, errors, requests, responses = [], [], [], []
            page = None
            try:
                context = browser.new_context(viewport={'width': 1280, 'height': 800}, locale='en-US', color_scheme='light')
                def route(r):
                    if r.request.url.startswith(base + '/'):
                        r.continue_()
                    else:
                        outside.append(True)
                        r.abort()
                context.route('**/*', route)
                page = context.new_page()
                page.on('pageerror', lambda _: errors.append(True))
                page.on('request', lambda req: requests.append(True)
                        if req.method == 'POST' and req.url == base + '/api/p2p/fetch' else None)
                page.on('response', lambda res: responses.append(res.status)
                        if res.url == base + '/api/p2p/fetch' else None)
                phase = 'open actual Chromium UI and check direct-only state'
                page.goto(base + '/ui', wait_until='networkidle')
                require(page.title() == 'BurnCloud Node', 'wrong UI')
                if page.locator('html').get_attribute('lang') != 'en':
                    page.locator('#lang').click()
                require(page.locator('html').get_attribute('lang') == 'en', 'wrong UI language')
                page.locator('#peerMenu').click()
                page.locator('#peerContent').wait_for(state='visible')
                require('Direct only' in page.locator('#peerStatus').inner_text(), 'UI not direct-only')
                phase = 'fill two private tickets and model name'
                page.locator('#privateIn').fill('\n'.join(tickets))
                page.locator('#fetchName').fill(MODEL)
                require(page.evaluate("document.querySelector('#privateIn').value.trim().split(/\\s+/).filter(Boolean).length === 2 && document.querySelector('#fetchName').value.length > 0 && document.querySelector('#peerForm').checkValidity()"), 'receive form not ready')
                phase = 'click download button'
                page.locator('#peerFetch').click()
                phase = 'wait for actual UI success or explicit error'
                # Stop waiting if the UI explicitly reports an error, rather
                # than masking a genuine failure as an arbitrary timeout.
                deadline = time.monotonic() + 90
                while time.monotonic() < deadline:
                    require(not page.locator('#peerError').text_content().strip(), 'UI transfer error')
                    if 'Download complete' in page.locator('#peerMessage').text_content():
                        break
                    page.wait_for_timeout(100)
                else:
                    require(False, 'UI transfer completion deadline expired')
                phase = 'wait for actual transfer activity to finish'
                page.locator('#peerActivity').wait_for(state='hidden', timeout=10000)
                phase = 'verify cleared receive fields and exact completion status'
                require(not page.locator('#peerError').inner_text().strip(), 'UI transfer reported an error after completion')
                require(page.evaluate("!document.querySelector('#privateIn').value && !document.querySelector('#fetchName').value"), 'receive fields not cleared')
                require(page.locator('#peerMessage').text_content() == MODEL + ' · Download complete', 'wrong completion status')
                require(len(requests) == 1 and responses == [200], 'expected one successful browser fetch POST')
                phase = 'verify actual cold two-source transfer and installed GGUF'
                state = api(base, '/api/p2p')
                final = state['last']
                require(not state['relay'] and final['status'] == 'success'
                        and final['peer_bytes'] == fixture_size and final['origin_bytes'] == final['reused_bytes'] == 0,
                        'not a cold peer-only transfer')
                validate_sources = runpy.run_path(str(args.receiver))['validate_sources']
                sources = validate_sources(final, fixture_size, 2, 2, 'direct')
                # Direct-only configured and no relay observations; route samples may be unknown.
                # Existing validator conserves bytes and rejects relay samples in direct mode.
                verified = api(base, '/api/verify', {'model': MODEL})
                require(verified['verified'] and verified['digest'] == 'sha256:' + EMBED_SHA and verified['size'] == fixture_size, 'actual installed digest mismatch')
                require(any(m['name'] == MODEL + ':latest' and m['digest'] == EMBED_SHA
                            for m in api(base, '/api/tags')['models']), 'installed model missing')
                page.locator('#peerTransfers details summary').wait_for(state='visible', timeout=10000)
                page.locator('#peerTransfers details summary').click()
                phase = 'capture completed transfer after private fields clear'
                capture(page, 'p2p-receive.png')
                phase = 'real UI embedding inference from downloaded model'
                page.locator('#peerManager .close').click()
                page.locator('#model').select_option(MODEL + ':latest')
                page.locator('#vectorLabel').wait_for(state='visible')
                page.locator('#prompt').fill('hello world')
                page.locator('#send').click()
                page.locator('#thread .answer .tools').wait_for(state='visible', timeout=90000)
                require('384 dimensions' in page.locator('#thread .answer').inner_text(), 'wrong vector UI')
                history = page.evaluate("JSON.parse(localStorage.getItem('burncloud.node.history'))")
                vector = json.loads(history[0]['messages'][-1]['content'])
                require(len(vector) == 384 and all(isinstance(x, (int,float)) and math.isfinite(x) for x in vector), 'invalid vector')
                require(not errors and not outside, 'browser errors or external requests')
                phase = 'capture actual inference'
                capture(page, 'p2p-inference.png')
                browser_version = browser.version
            except Exception as exc:
                # Never print message text or Playwright call logs, form
                # values, URLs, tickets, raw API state or server logs.
                public = {'phase': phase, 'exception_type': type(exc).__name__,
                          'fetch_request_count': len(requests), 'fetch_http_status': responses,
                          'page_error_count': len(errors), 'outside_request_count': len(outside)}
                if isinstance(exc, AcceptanceFailure):
                    public['assertion'] = str(exc)
                try:
                    require(page is not None, 'page unavailable')
                    public['ui'] = page.evaluate("""() => {
                        const get = id => document.getElementById(id);
                        const message = get('peerMessage')?.textContent || '';
                        const error = get('peerError')?.textContent || '';
                        const progress = get('peerProgress')?.textContent || '';
                        const errorKinds = [
                            ['interrupted', 'Transfer interrupted. Try again.'],
                            ['cancelled', 'Cancelled. Reuse the same tickets to resume.'],
                            ['empty-form', 'Enter tickets and a local model name.'],
                            ['disabled', 'P2P is disabled'],
                            ['missing-ticket', 'fetch needs a trusted ticket'],
                            ['network', 'Failed to fetch'],
                            ['origin', 'only same-origin loopback requests are accepted'],
                            ['invalid-ticket', 'invalid ticket'],
                            ['inconsistent-ticket', 'inconsistent'],
                            ['no-source', 'no peer'],
                        ];
                        return {completed: message.includes('Download complete'),
                            error_present: !!error.trim(),
                            error_kind: errorKinds.find(x => error.includes(x[1]))?.[0] || (error ? 'other' : 'none'),
                            progress_present: !!progress.trim(),
                            activity_hidden: !!get('peerActivity')?.hidden,
                            receive_fields_clear: !(get('privateIn')?.value || get('fetchName')?.value),
                            panel_hidden: !!get('privatePanel')?.hidden};
                    }""")
                except Exception:
                    public['ui'] = 'unavailable'
                try:
                    state = api(base, '/api/p2p')
                    final = state.get('last') or {}
                    statuses = {'success', 'interrupted', 'verifying sha256 digest', 'downloading verified pieces'}
                    status = final.get('status')
                    public['receiver'] = {'enabled': state.get('enabled') is True, 'relay': state.get('relay') is True,
                        'active_count': len(state.get('active') or []), 'last_status': status if status in statuses else 'other',
                        **{k: final[k] for k in ('peer_bytes', 'origin_bytes', 'reused_bytes', 'completed', 'total')
                           if type(final.get(k)) is int and final[k] >= 0}}
                except Exception:
                    public['receiver'] = 'unavailable'
                print('SAFE GUI peer diagnostics: ' + json.dumps(public, sort_keys=True), flush=True)
                raise
            finally:
                browser.close()
        phase = 'revoke both source grants and verify upload evidence'
        for proc in senders:
            stop(proc)
            require(proc.returncode == 0, 'source cleanup failed')
        for log in logs:
            log.flush()
        source_reports = []
        for n, ticket in zip(('a','b'), tickets):
            require(not (root / f'{n}.ticket').exists(), 'private source ticket remained after shutdown')
            report_path = root / f'{n}.json'
            data = json.loads(report_path.read_text())
            require(data['share_revoked'] and data['binary_sha256'] == binary_sha and data['weight_sha256'] == EMBED_SHA
                    and data['uploaded_application_bytes'] > 0, 'invalid source upload/revocation evidence')
            require(ticket not in report_path.read_text() and ticket not in (root / f'{n}.log').read_text(), 'source leaked ticket')
            require(ticket not in receiver_log.read_text(errors='replace'), 'receiver leaked ticket')
            source_reports.append(data)
        require({x['local_node_id'] for x in source_reports} == {x['node_id'] for x in sources}, 'source contributors do not match the two sender processes')
        # No raw network identifiers, URLs or tickets are included.
        report = {'result':'pass', 'candidate':{k: manifest[k] for k in ('source_sha', 'ci_run_id', 'version', 'archive_sha256', 'binary_sha256')},
                  'browser_version': browser_version, 'model_sha256': EMBED_SHA, 'bytes': fixture_size,
                  'peer_bytes': final['peer_bytes'], 'origin_bytes': 0, 'reused_bytes': 0,
                  'source_contributions': [{'bytes': s['bytes'], 'sampled_route_bytes': s['sampled_route_bytes']} for s in sources],
                  'verified': True, 'dimensions': len(vector), 'source_grants_revoked': True, 'screenshots': captures,
                  'scope':'actual offline Chromium, same-host direct-only two-source P2P receive; not WAN, wire traffic, GPU, or Xunlei comparison'}
        (out / 'ui-peer-evidence.json').write_text(json.dumps(report, indent=2)+'\n', encoding='utf-8')
        print(json.dumps(report, indent=2), flush=True)
    except Exception:
        # Do not print Playwright call logs, exceptions containing ticket input,
        # or raw server/source logs. Report only the failing public phase.
        raise RuntimeError(f'GUI peer acceptance failed during phase: {phase}') from None
    finally:
        if receiver is not None:
            stop(receiver)
        for proc in senders:
            stop(proc)
        for log in logs:
            log.close()


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for name in ('binary', 'browser', 'fixture', 'sender', 'receiver', 'manifest', 'evidence-dir'):
        p.add_argument('--' + name, required=True, type=Path)
    a = p.parse_args()
    for name in ('binary', 'browser', 'fixture', 'sender', 'receiver', 'manifest'):
        setattr(a, name, getattr(a, name).resolve(strict=True))
    manifest = json.loads(a.manifest.read_text(encoding='utf-8'))
    require(manifest.get('result') == 'bytes-verified' and manifest['binary_sha256'] == digest(a.binary)
            and re.fullmatch(r'[0-9a-f]{40}', str(manifest['source_sha']))
            and re.fullmatch(r'[0-9a-f]{64}', str(manifest['archive_sha256']))
            and re.fullmatch(r'[0-9]+', str(manifest['ci_run_id'])), 'candidate identity mismatch')
    if os.environ.get('GITHUB_SHA'):
        require(manifest['source_sha'] == os.environ['GITHUB_SHA'], 'source differs from checkout')
    if os.environ.get('GITHUB_RUN_ID'):
        require(manifest['ci_run_id'] == os.environ['GITHUB_RUN_ID'], 'run differs from current workflow')
    require(digest(a.fixture) == EMBED_SHA, 'unexpected fixture bytes')
    dest = a.evidence_dir.absolute()
    require(not dest.exists() and not dest.is_symlink(), 'evidence directory must be new')
    dest.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='.ui-peer-evidence-', dir=dest.parent) as temp:
        root = Path(temp)
        out = root / 'evidence'
        out.mkdir()
        test(a, manifest, root / 'private', out)
        out.rename(dest)


if __name__ == '__main__':
    main()
