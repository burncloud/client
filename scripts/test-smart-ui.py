#!/usr/bin/env python3
"""Real starter GUI acceptance against the exact CPU candidate in offline Chromium."""
import argparse
import hashlib
import json
from pathlib import Path
import runpy
import subprocess
import tempfile

from playwright.sync_api import expect, sync_playwright

base = runpy.run_path(str(Path(__file__).with_name('test-runtime-resilience.py')))


def main():
    p=argparse.ArgumentParser(description=__doc__)
    for key in ('binary','manifest','browser','chat','embed'):
        p.add_argument('--'+key,type=Path,required=True)
    p.add_argument('--evidence-dir',type=Path,required=True)
    args=p.parse_args()
    for key in ('binary','manifest','browser','chat','embed'):
        setattr(args,key,getattr(args,key).resolve(strict=True))
    identity=base['candidate'](args)
    if args.evidence_dir.exists() or args.evidence_dir.is_symlink():
        raise ValueError('evidence directory must not already exist')
    args.evidence_dir.parent.mkdir(parents=True,exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='burncloud-smart-ui-') as root:
        server=base['Server'](args.binary,Path(root),8)
        server.env['BURNCLOUD_MAX_LOADED_MODELS']='2'
        try:
            runtime=server.start()
            assert runtime['gpu_offload_supported'] is False
            # Existing trusted pinned weight: test real GUI reuse without
            # requiring registry/network traffic. Seed a wrong alias first.
            server.install('burncloud-smollm2:135m',args.embed,base['EMBED_SHA'])
            with sync_playwright() as pw:
                browser=pw.chromium.launch(executable_path=str(args.browser),headless=True,
                                           args=['--disable-dev-shm-usage'])
                try:
                    ctx=browser.new_context(viewport={'width':1280,'height':800},locale='en-US',color_scheme='light')
                    errors=[]; external=[]; pulls=[]
                    def route(r):
                        if not r.request.url.startswith(server.base+'/'):
                            external.append(True);r.abort();return
                        if r.request.url==server.base+'/api/pull':
                            pulls.append(True);r.abort();return
                        r.continue_()
                    ctx.route('**/*',route)
                    page=ctx.new_page()
                    page.on('pageerror',lambda _:errors.append(True))
                    page.on('dialog',lambda d:d.accept())
                    page.goto(server.base+'/ui',wait_until='networkidle')
                    if page.locator('html').get_attribute('lang')!='en':
                        page.locator('#lang').click()
                    page.locator('#manage').click()
                    expect(page.locator('#smartHardware')).to_contain_text('Observed RAM free',timeout=15000)
                    expect(page.locator('[data-starter="chat-small"]')).to_be_enabled()
                    page.locator('[data-starter="chat-small"]').click()
                    expect(page.locator('#smartStatus')).to_contain_text('refusing replacement',timeout=15000)
                    server.verify('burncloud-smollm2:135m',base['EMBED_SHA'])
                    assert not pulls, 'wrong alias triggered a pull'
                    assert not server.checked('/api/ps')['models'], 'wrong alias was loaded'
                    server.checked('/api/tags')
                    # Replace ONLY the isolated test fixture through the CLI;
                    # the application itself never overwrites the wrong alias.
                    subprocess.run([str(args.binary),'rm','burncloud-smollm2:135m'],
                                   env={**server.env,'BURNCLOUD_HOST':server.base},cwd=root,check=True,
                                   stdout=subprocess.PIPE,stderr=subprocess.PIPE,timeout=30)
                    server.install('burncloud-smollm2:135m',args.chat,base['CHAT_SHA'])
                    server.install('burncloud-minilm:latest',args.embed,base['EMBED_SHA'])
                    page.locator('#smartRefresh').click()
                    for kind,model,digest in (
                        ('chat-small','burncloud-smollm2:135m',base['CHAT_SHA']),
                        ('embedding-small','burncloud-minilm:latest',base['EMBED_SHA']),
                    ):
                        expect(page.locator(f'[data-starter="{kind}"]')).to_be_enabled(timeout=15000)
                        page.locator(f'[data-starter="{kind}"]').click()
                        expect(page.locator('#smartStatus')).to_contain_text('Real inference passed',timeout=90000)
                        expect(page.locator('#model')).to_have_value(model,timeout=15000)
                        assert any(m['name']==model and m['digest']==digest
                                   for m in server.checked('/api/ps')['models'])
                        server.verify(model,digest)
                        print(kind+' actual UI smart-deploy PASS',flush=True)
                    assert not errors and not external and not pulls,'unexpected browser error, network pull or external request'
                    with tempfile.TemporaryDirectory(dir=args.evidence_dir.parent,prefix='.smart-ui-') as tmp:
                        out=Path(tmp)/'evidence';out.mkdir()
                        png=out/'smart-deploy.png'
                        page.screenshot(path=str(png),animations='disabled')
                        report={'result':'pass','candidate':{k:identity[k] for k in ('source_sha','ci_run_id','version','archive_sha256','binary_sha256')},
                                'screenshot_sha256':hashlib.sha256(png.read_bytes()).hexdigest(),
                                'browser_version':browser.version,'viewport':page.viewport_size,
                                'checks':['wrong alias refused, not loaded or overwritten','pinned text and embedding actual one-click smoke','no external browser request or registry pull'],
                                'scope':'offline same-host Chromium on actual extracted CPU candidate; reused pinned weights, no GPU/WAN or actual network download'}
                        (out/'smart-ui-evidence.json').write_text(json.dumps(report,indent=2)+'\n')
                        out.rename(args.evidence_dir)
                finally:
                    browser.close()
        finally:
            server.stop()

if __name__=='__main__':
    main()
