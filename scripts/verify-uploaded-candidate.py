#!/usr/bin/env python3
"""Bounded exact-ID GitHub Actions upload readback, hard ZIP and content checks.

Only the numeric artifact returned by the current upload is requested. The
scoped Actions read token is used for github.com API requests only; a signed
HTTPS download redirect is fetched without credentials and never logged.
"""
import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import runpy
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile

MAX_ZIP = 256 * 1024 * 1024
RETRY_HTTP = {404, 429, 500, 502, 503, 504}
DELAYS = (1, 2, 4, 8, 16)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class ReadbackUnavailable(RuntimeError):
    pass


def require(condition, label):
    if not condition:
        raise ValueError(label)


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def open_response(opener, req):
    try:
        return opener.open(req, timeout=20)
    except urllib.error.HTTPError as exc:
        if exc.code in RETRY_HTTP:
            raise ReadbackUnavailable(f'HTTP {exc.code}') from None
        raise ValueError(f'artifact endpoint refused HTTP {exc.code}') from None
    except (urllib.error.URLError, TimeoutError, http.client.IncompleteRead):
        raise ReadbackUnavailable('transient transport failure') from None


def read_bounded(response, limit):
    try:
        value = response.read(limit + 1)
    except (urllib.error.URLError, TimeoutError, http.client.IncompleteRead):
        raise ReadbackUnavailable('transient response read failure') from None
    require(len(value) <= limit, 'artifact response exceeds expected limit')
    return value


def api_headers(token):
    return {'Authorization': f'Bearer {token}', 'Accept': 'application/vnd.github+json',
            'X-GitHub-Api-Version': '2022-11-28', 'User-Agent': 'BurnCloud-Node-CI-readback'}


def metadata(opener, endpoint, headers, artifact_id, run_id, zip_sha, artifact_name="burncloud-node-linux-x86_64"):
    with open_response(opener, urllib.request.Request(endpoint, headers=headers)) as response:
        data = json.loads(read_bounded(response, 64 * 1024))
    require(data.get('id') == int(artifact_id), 'artifact identity mismatch')
    require(data.get('name') == artifact_name, 'artifact name mismatch')
    require(data.get('expired') is False, 'artifact expired or expiration unknown')
    require((data.get('workflow_run') or {}).get('id') == int(run_id), 'artifact run mismatch')
    if not data.get('digest') or data.get('size_in_bytes') == 0:
        raise ReadbackUnavailable('artifact metadata not finalized')
    require(data.get('digest') == 'sha256:' + zip_sha, 'artifact metadata digest mismatch')
    size = data.get('size_in_bytes')
    require(type(size) is int and 0 < size <= MAX_ZIP, 'invalid artifact ZIP size')
    return size


def stream_zip(opener, endpoint, headers, target, expected_size):
    try:
        response = opener.open(urllib.request.Request(endpoint + '/zip', headers=headers), timeout=20)
    except urllib.error.HTTPError as exc:
        if exc.code in {301, 302, 303, 307, 308}:
            location = exc.headers.get('Location', '')
            url = urllib.parse.urlsplit(location)
            require(url.scheme == 'https' and url.hostname and not url.username and not url.password,
                    'missing or insecure artifact download redirect')
            # Never forward Authorization to a blob store, even with redirects.
            exc.close()
            response = open_response(urllib.request.build_opener(NoRedirect()), urllib.request.Request(location))
        elif exc.code in RETRY_HTTP:
            raise ReadbackUnavailable(f'HTTP {exc.code}') from None
        else:
            raise ValueError(f'artifact ZIP endpoint refused HTTP {exc.code}') from None
    except (urllib.error.URLError, TimeoutError, http.client.IncompleteRead):
        raise ReadbackUnavailable('transient ZIP transport failure') from None
    total = 0
    with response, target.open('wb') as out:
        while True:
            try:
                block = response.read(1024 * 1024)
            except (urllib.error.URLError, TimeoutError, http.client.IncompleteRead):
                raise ReadbackUnavailable('transient ZIP read failure') from None
            if not block:
                break
            total += len(block)
            require(total <= MAX_ZIP and total <= expected_size, 'artifact exceeds expected ZIP size')
            out.write(block)
    if total != expected_size:
        raise ReadbackUnavailable('incomplete artifact ZIP transfer')


def fetch_exact(endpoint, token, artifact_id, run_id, zip_sha, target, artifact_name=None):
    opener = urllib.request.build_opener(NoRedirect())
    headers = api_headers(token)
    for attempt in range(len(DELAYS) + 1):
        try:
            size = (metadata(opener, endpoint, headers, artifact_id, run_id, zip_sha) if artifact_name is None
                    else metadata(opener, endpoint, headers, artifact_id, run_id, zip_sha, artifact_name))
            stream_zip(opener, endpoint, headers, target, size)
            require(digest(target) == zip_sha, 'raw downloaded artifact ZIP digest mismatch')
            return
        except ReadbackUnavailable as exc:
            if attempt == len(DELAYS):
                raise ValueError('artifact readback unavailable after bounded retries') from None
            print(f'Exact artifact {artifact_id} not yet readable ({exc}); retry {attempt+1}', flush=True)
            time.sleep(DELAYS[attempt])
    raise AssertionError('unreachable')


def verify_original(candidate, zip_sha, source, run, dist):
    meta = json.loads((dist / 'release-candidate.json').read_text(encoding='utf-8'))
    require(meta.get('source_sha') == source and meta.get('ci_run_id') == run,
            'local candidate does not match current checkout/run')
    verify = runpy.run_path(str(Path(__file__).with_name('verify-release-candidate.py')))['verify_artifact']
    verified = verify(candidate, zip_sha, source, meta['version'], meta['archive_sha256'], run)
    # verify_artifact already requires these exact 3 known regular filenames.
    # Compare each to the original files in dist, not a reconstructed package.
    with zipfile.ZipFile(candidate) as z:
        for entry in z.infolist():
            with z.open(entry) as uploaded, (dist / entry.filename).open('rb') as original:
                while True:
                    a, b = uploaded.read(1024*1024), original.read(1024*1024)
                    require(a == b, 'uploaded candidate differs from original local file bytes')
                    if not a:
                        break
    return verified


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--dist', type=Path, required=True)
    args = p.parse_args()
    repo = os.environ['GITHUB_REPOSITORY']
    run = os.environ['GITHUB_RUN_ID']
    source = os.environ['GITHUB_SHA']
    artifact_id = os.environ['ARTIFACT_ID']
    zip_sha = os.environ['ARTIFACT_DIGEST'].removeprefix('sha256:')
    token = os.environ['GITHUB_TOKEN']
    require(re.fullmatch(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+', repo) and
            re.fullmatch(r'[0-9]+', run) and re.fullmatch(r'[0-9a-f]{40}', source) and
            re.fullmatch(r'[0-9]+', artifact_id) and int(artifact_id) > 0 and
            re.fullmatch(r'[0-9a-f]{64}', zip_sha) and bool(token), 'invalid exact artifact identity')
    endpoint = f'https://api.github.com/repos/{repo}/actions/artifacts/{artifact_id}'
    with tempfile.TemporaryDirectory(prefix='node-exact-upload-readback-') as tmp:
        candidate = Path(tmp) / 'original-artifact.zip'
        fetch_exact(endpoint, token, artifact_id, run, zip_sha, candidate)
        record = verify_original(candidate, zip_sha, source, run, args.dist)
        print(json.dumps({'artifact_id': artifact_id, 'artifact_sha256': zip_sha,
                          'candidate': record, 'original_three_files_byte_identical': True}, indent=2))


if __name__ == '__main__':
    main()
