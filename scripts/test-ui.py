#!/usr/bin/env python3
"""Exercise the actual compiled offline UI with pinned real GGUFs and Chromium.

Developer/CI test only. Requires Python 3.11+, Playwright and a Chromium/Chrome
executable. Uses a fresh loopback server, isolated model store and browser
profile. No model weights or browser tools are needed by the packaged runtime.
"""
import argparse
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
import urllib.request

from playwright.sync_api import expect, sync_playwright

CHAT_SHA = 'f535f83ec568d040f88ddc04a199fa6da90923bbb41d4dcaed02caa924d6ef57'
EMBED_SHA = '797b70c4edf85907fe0a49eb85811256f65fa0f7bf52166b147fd16be2be4662'


def file_sha(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def api(base, path):
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(base + path, timeout=10) as response:
        return json.load(response)


def waitflag(page, selector, visible=True, timeout=90000):
    page.locator(selector).wait_for(state='visible' if visible else 'hidden', timeout=timeout)


def test(args, base, runtime, capture_dir=None):
    checks = []
    captures = []

    def capture(page, name):
        if capture_dir is None:
            return
        path = capture_dir / name
        page.screenshot(path=str(path), animations='disabled')
        captures.append({'file': name, 'sha256': file_sha(path),
                         'viewport': page.viewport_size,
                         'captured_at': datetime.now(timezone.utc).isoformat()})

    def passed(name):
        checks.append(name)
        print(name + ': PASS', flush=True)

    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(executable_path=str(args.browser), headless=True,
                                              args=['--disable-dev-shm-usage'])
        try:
            ctx = browser.new_context(viewport={'width': 1280, 'height': 800},
                                      locale='en-US', color_scheme='light')
            errors, external = [], []

            def local_only(route):
                if route.request.url.startswith(base + '/'):
                    route.continue_()
                else:
                    external.append(route.request.url)
                    route.abort()

            ctx.route('**/*', local_only)
            page = ctx.new_page()
            page.on('pageerror', lambda e: errors.append(str(e)))
            page.goto(base + '/ui', wait_until='networkidle')
            expect(page).to_have_title('BurnCloud Node')
            waitflag(page, '#openImport')
            if page.locator('html').get_attribute('lang') != 'en':
                page.locator('#lang').click()
            expect(page.locator('html')).to_have_attribute('lang', 'en')
            passed('clean offline UI opens')

            def choose_model(path, name, pin):
                page.locator('#openImport').click()
                page.locator('#importFile').set_input_files(str(path))
                page.locator('#importName').fill(name)
                page.locator('#importSha').fill(pin)

            choose_model(args.chat, 'ui-chat', '0' * 64)
            page.locator('#startImport').click()
            expect(page.locator('#importStatus')).to_contain_text('Import failed', timeout=90000)
            assert api(base, '/api/tags')['models'] == [], 'bad hash created a model'
            passed('wrong SHA rejected, no model created')
            page.locator('#importSha').fill(CHAT_SHA)
            page.locator('#warmAfterImport').check()
            page.locator('#startImport').click()
            waitflag(page, '#importDialog', False)
            expect(page.locator('#model')).to_have_value('ui-chat:latest', timeout=90000)
            deadline = time.monotonic() + 90
            while time.monotonic() < deadline:
                if any(m['name'] == 'ui-chat:latest' and m['digest'] == CHAT_SHA
                       for m in api(base, '/api/ps')['models']):
                    break
                page.wait_for_timeout(200)
            else:
                raise AssertionError('warm import not confirmed; ' + page.locator('#deployStatus').text_content())
            assert api(base, '/api/tags')['models'][0]['digest'] == CHAT_SHA
            passed('browser upload, pin, actual model residency')

            page.locator('#tune').click()
            page.locator('#temperature').fill('0')
            page.locator('#num_predict').fill('12')
            page.locator('#settings button.primary').click()
            waitflag(page, '#preferences', False)
            prompt = 'What is the capital of France?'
            page.locator('#prompt').fill(prompt)
            page.locator('#send').click()
            waitflag(page, '#thread .answer .tools')
            assert page.locator('#alert').is_hidden()
            history = page.evaluate("JSON.parse(localStorage.getItem('burncloud.node.history'))")
            content = history[0]['messages'][-1]['content']
            assert history[0]['messages'][-1]['role'] == 'assistant' and content.strip()
            passed('real streamed text and local history')
            capture(page, 'chat.png')
            page.reload(wait_until='networkidle')
            expect(page.locator('#history')).to_contain_text(prompt)
            page.locator('#history button').first.click()
            expect(page.locator('#thread .answer')).to_contain_text(content)
            passed('reload and history recovery')

            page.locator('#theme').click()
            expect(page.locator('html')).to_have_class(re.compile(r'\bdark\b'))
            page.locator('#lang').click()
            expect(page.locator('html')).to_have_attribute('lang', 'zh-CN')
            page.reload(wait_until='networkidle')
            expect(page.locator('html')).to_have_attribute('lang', 'zh-CN')
            expect(page.locator('html')).to_have_class(re.compile(r'\bdark\b'))
            page.locator('#lang').click()
            passed('language and theme persistence')

            page.locator('#manage').click()
            choose_model(args.embed, 'ui-embed', EMBED_SHA)
            page.locator('#startImport').click()
            waitflag(page, '#importDialog', False)
            expect(page.locator('#installed')).to_contain_text('ui-embed:latest', timeout=60000)
            assert any(m['name'] == 'ui-embed:latest' and m['digest'] == EMBED_SHA
                       for m in api(base, '/api/tags')['models'])
            page.locator('#manager .close').click()
            page.locator('#newChat').click()
            page.locator('#model').select_option('ui-embed:latest')
            waitflag(page, '#vectorLabel')
            page.locator('#prompt').fill('hello world')
            page.locator('#send').click()
            waitflag(page, '#thread .answer .tools')
            expect(page.locator('#thread .answer')).to_contain_text('384 dimensions')
            history = page.evaluate("JSON.parse(localStorage.getItem('burncloud.node.history'))")
            vector = json.loads(history[0]['messages'][-1]['content'])
            assert len(vector) == 384 and all(isinstance(x, (int, float)) and math.isfinite(x) for x in vector)
            passed('browser embedding upload and real 384 dimensions')
            capture(page, 'embedding.png')

            page.locator('#peerMenu').click()
            waitflag(page, '#peerManager')
            expect(page.locator('#peerStatus')).to_contain_text('disabled', ignore_case=True)
            page.locator('#peerManager .close').click()
            passed('offline P2P state surfaced')

            page.set_viewport_size({'width': 390, 'height': 844})
            waitflag(page, '#showSide')
            assert page.evaluate('document.documentElement.scrollWidth <= innerWidth')
            page.locator('#showSide').click()
            waitflag(page, '#sidebar')
            page.locator('#hideSide').click()
            waitflag(page, '#sidebar', False)
            passed('390px mobile sidebar and no horizontal overflow')
            capture(page, 'mobile-emulated.png')
            assert not errors, errors
            assert not external, 'UI attempted an external web request'
            passed('no uncaught JS errors or attempted external web requests')
            return {
                'result': 'pass', 'runtime': runtime, 'binary_sha256': file_sha(args.binary),
                'browser_version': browser.version, 'model_sha256': {'chat': CHAT_SHA, 'embed': EMBED_SHA},
                'checks': checks, 'screenshots': captures,
                'scope': 'actual offline Chromium; 1280x800 desktop and 390x844 emulated viewport; not iOS Safari, GPU or WAN',
            }
        finally:
            browser.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('binary', 'browser', 'chat', 'embed'):
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--manifest', type=Path,
                        help='verified release-candidate JSON for screenshot evidence')
    parser.add_argument('--evidence-dir', type=Path,
                        help='new directory to save actual screenshots and manifest-bound report')
    args = parser.parse_args()
    if bool(args.manifest) != bool(args.evidence_dir):
        parser.error('--manifest and --evidence-dir must be supplied together')
    manifest = None
    for name in ('binary', 'browser', 'chat', 'embed'):
        setattr(args, name, getattr(args, name).resolve(strict=True))
    if args.manifest:
        manifest = json.loads(args.manifest.read_text(encoding='utf-8'))
        if (manifest.get('result') != 'bytes-verified' or
                manifest.get('binary_sha256') != file_sha(args.binary) or
                not re.fullmatch(r'[0-9a-f]{40}', str(manifest.get('source_sha'))) or
                not re.fullmatch(r'[0-9a-f]{64}', str(manifest.get('archive_sha256'))) or
                not re.fullmatch(r'[0-9]+', str(manifest.get('ci_run_id')))):
            raise ValueError('candidate manifest identity does not match binary')
        if os.environ.get('GITHUB_SHA') and manifest['source_sha'] != os.environ['GITHUB_SHA']:
            raise ValueError('candidate source differs from CI checkout')
        if os.environ.get('GITHUB_RUN_ID') and manifest['ci_run_id'] != os.environ['GITHUB_RUN_ID']:
            raise ValueError('candidate run differs from CI run')
        args.evidence_dir = args.evidence_dir.absolute()
        if args.evidence_dir.exists() or args.evidence_dir.is_symlink():
            raise ValueError('evidence directory must not already exist')
        args.evidence_dir.parent.mkdir(parents=True, exist_ok=True)
    if file_sha(args.chat) != CHAT_SHA or file_sha(args.embed) != EMBED_SHA:
        raise ValueError('unexpected GGUF fixture bytes')
    with tempfile.TemporaryDirectory(prefix='burncloud-ui-') as tmp:
        root = Path(tmp)
        log_path = root / 'server.log'
        env = {k: v for k, v in os.environ.items()
               if not k.lower().startswith(('burncloud_', 'olama_', 'ollama_'))}
        env.update(BURNCLOUD_HOST='127.0.0.1:0', BURNCLOUD_MODELS=str(root / 'models'),
                   BURNCLOUD_REGISTRY='off', BURNCLOUD_P2P='off',
                   BURNCLOUD_MAX_LOADED_MODELS='2', BURNCLOUD_NUM_THREAD='1', TOKIO_WORKER_THREADS='2')
        with log_path.open('wb') as log:
            server = subprocess.Popen([str(args.binary), 'serve'], env=env, stdin=subprocess.DEVNULL,
                                      stdout=log, stderr=log)
            try:
                deadline = time.monotonic() + 30
                while time.monotonic() < deadline:
                    assert server.poll() is None, 'server exited before listening'
                    match = re.search(r'http://127\.0\.0\.1:[0-9]+', log_path.read_text(errors='replace'))
                    if match:
                        break
                    time.sleep(.1)
                else:
                    raise RuntimeError('server never listened')
                base = match.group()
                runtime = api(base, '/api/runtime')
                assert runtime['runtime'] == 'burncloud-node' and runtime['inference'] is True
                version = subprocess.check_output([str(args.binary), '--version'], text=True).strip()
                assert version == 'burncloud ' + runtime['version']
                if manifest is None:
                    print(json.dumps(test(args, base, runtime), indent=2), flush=True)
                else:
                    assert manifest['version'] == runtime['version']
                    # Stage captures privately on the same filesystem. Publish the
                    # directory only if every existing browser assertion passed.
                    with tempfile.TemporaryDirectory(prefix='.burncloud-ui-evidence-',
                                                     dir=args.evidence_dir.parent) as evidence_temp:
                        capture_dir = Path(evidence_temp) / 'screenshots'
                        capture_dir.mkdir()
                        report = test(args, base, runtime, capture_dir)
                        assert {item['file'] for item in report['screenshots']} == {
                            'chat.png', 'embedding.png', 'mobile-emulated.png'}
                        assert report['binary_sha256'] == manifest['binary_sha256']
                        report['candidate'] = {key: manifest[key] for key in (
                            'source_sha', 'ci_run_id', 'version', 'archive_sha256', 'binary_sha256')}
                        report['scope'] += '; synthetic chat and embedding prompts, no GPU, WAN, or handset'
                        (capture_dir / 'ui-evidence.json').write_text(
                            json.dumps(report, indent=2) + '\n', encoding='utf-8')
                        capture_dir.rename(args.evidence_dir)
                        print(json.dumps(report, indent=2), flush=True)
            finally:
                if server.poll() is None:
                    server.terminate()
                    try:
                        server.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        server.kill()
                        server.wait()


if __name__ == '__main__':
    main()
