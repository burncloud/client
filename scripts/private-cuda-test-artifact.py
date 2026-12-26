#!/usr/bin/env python3
"""Opt-in encrypted transport for a verified internal CUDA test executable, not a release."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import tarfile
import tempfile

MANIFEST_SHA = "fce66717a81c510ffeb89ecc3e79849ab34af3b80139f750876d9033e31d71c2"
ROOT = Path(__file__).resolve().parent.parent
PARTS = runpy.run_path(str(ROOT / "scripts/private-cuda-parts.py"))
MAX_CIPHER = PARTS["MAX_CIPHER"]

def require(ok, msg):
    if not ok:
        raise ValueError(msg)

def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()

def command(*args):
    return subprocess.check_output(args, stderr=subprocess.DEVNULL, timeout=30, text=True).strip()

def validate_elf(binary):
    require(binary.is_file() and not binary.is_symlink() and os.access(binary, os.X_OK), "not executable")
    h = command("readelf", "-Wh", str(binary))
    d = command("readelf", "-Wd", str(binary))
    require("ELF64" in h and "Advanced Micro Devices X86-64" in h, "not x86-64 ELF")
    require("Shared library: [libcuda.so.1]" in d, "not CUDA-linked executable")
    require(not re.search(r"\((?:RPATH|RUNPATH)\)", d), "embedded runtime library path")
    v = command("readelf", "-WV", str(binary))
    versions = {}
    for family in ("GLIBC", "GLIBCXX", "CXXABI"):
        values = re.findall(r"\b"+family+r"_([0-9]+(?:\.[0-9]+)+)\b", v)
        if values: versions[family] = max(values, key=lambda x:tuple(map(int,x.split("."))))
    return {"elf_sha256": sha(binary), "required_shared_libraries": re.findall(r"Shared library: \[([^\]]+)\]", d),
            "maximum_imported_symbol_versions": versions}

def validate_compile(log, toolkit, binary, source, evidence):
    require(log.is_file() and log.stat().st_size <= 8*1024*1024,"missing or oversized build log")
    lines=log.read_text(errors="replace").splitlines()
    require(f"COMPILE/LINK ONLY source={source} architecture targets=89-real;100-real;103-real" in lines,"source/architecture differs from compile log")
    for entry in ("GGML_CUDA=ON","GGML_NATIVE=OFF","CMAKE_CUDA_ARCHITECTURES=89-real;100-real;103-real",
                  "PASS actual CUDA compile/link, all three native cubins, CPU-package refusal; GPU runtime NOT TESTED, no GPU artifact published."):
        require(entry in lines,"missing verified CUDA compile gate")
    require(any(line.split() and line.split()[0]==evidence["elf_sha256"] for line in lines),"different ELF from compile log")
    cubins=subprocess.check_output([str(toolkit/"bin/cuobjdump"),"--list-elf",str(binary)],text=True,timeout=60)
    counts={arch:len([line for line in cubins.splitlines() if arch+".cubin" in line]) for arch in ("sm_89","sm_100","sm_103")}
    require(all(n>0 for n in counts.values()),"missing real native CUDA object")
    return {"native_cubin_counts":counts,"compile_log_sha256":sha(log)}


def certificate(encoded, path):
    require(0 < len(encoded) <= 20000, "invalid recipient certificate size")
    raw = base64.b64decode(encoded, validate=True)
    require(re.fullmatch(br"-----BEGIN CERTIFICATE-----\r?\n[A-Za-z0-9+/=\r\n]+-----END CERTIFICATE-----\r?\n?", raw) is not None, "exactly one PEM recipient certificate needed")
    path.write_bytes(raw)
    details = command("openssl", "x509", "-in", str(path), "-noout", "-text")
    require("Public Key Algorithm: rsaEncryption" in details, "recipient must be RSA certificate")
    key = re.search(r"Public-Key: \((\d+) bit\)", details)
    require(key is not None and int(key[1]) >= 3072, "recipient RSA key too small")
    subprocess.run(["openssl","x509","-in",str(path),"-noout","-checkend","900"],check=True,
                   stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,timeout=30)
    der = subprocess.check_output(["openssl","x509","-in",str(path),"-outform","DER"],timeout=30)
    return hashlib.sha256(der).hexdigest()

def measure_package(binary, archive, ciphertext=None):
    """Report the actual byte lengths without exposing any package contents."""
    result={"elf_bytes": binary.stat().st_size, "gzip_archive_bytes": archive.stat().st_size,
            "ciphertext_limit_bytes": MAX_CIPHER}
    if ciphertext is not None:
        result["ciphertext_bytes"]=ciphertext.stat().st_size
    return result

def enforce_cipher_limit(dest):
    size=dest.stat().st_size
    require(0 < size <= MAX_CIPHER, f"encrypted test artifact exceeds size limit: {size} bytes (limit {MAX_CIPHER})")

def encrypt(plain, cert, dest):
    require(not dest.exists(), "refuse to overwrite ciphertext")
    require(0 < plain.stat().st_size < MAX_CIPHER, "gzip package cannot fit bounded ciphertext")
    subprocess.run(["openssl","cms","-encrypt","-binary","-aes-256-gcm","-in",str(plain),
        "-outform","DER","-out",str(dest),"-recip",str(cert),"-keyopt","rsa_padding_mode:oaep",
        "-keyopt","rsa_oaep_md:sha256","-keyopt","rsa_mgf1_md:sha256"],check=True,timeout=300)
    enforce_cipher_limit(dest)

REQUEST_PATH = "ci/private-cuda-request.json"

def requested_existing_recipient(root,before,source,committed):
    """Explicit one-time main request may reuse the already authorized public cert."""
    def git(*args):
        return command("git","-C",str(root),*args)
    if git("diff","--name-only","--no-renames",before,source,"--",REQUEST_PATH)!=REQUEST_PATH:
        return False
    require(git("rev-parse","--is-shallow-repository")=="false","full history required for recipient request")
    require(git("rev-parse",source+"^")==before,"request must compare exact first parent")
    def read(commit,required):
        entry=git("ls-tree",commit,"--",REQUEST_PATH)
        if not entry and not required:return None
        require(re.fullmatch(r"100644 blob [0-9a-f]{40}\t"+re.escape(REQUEST_PATH),entry),"recipient request must be tracked regular JSON")
        raw=git("show",commit+":"+REQUEST_PATH)
        require(len(raw)<=1024,"recipient request too large")
        obj=PARTS["parse"](raw.encode())
        require(isinstance(obj,dict) and set(obj)=={"schema","request_id","recipient_certificate_sha256"} and
                type(obj["schema"]) is int and obj["schema"]==1 and
                isinstance(obj["request_id"],str) and re.fullmatch(r"[a-z0-9][a-z0-9.-]{7,63}",obj["request_id"]) and
                isinstance(obj["recipient_certificate_sha256"],str) and re.fullmatch(r"[0-9a-f]{64}",obj["recipient_certificate_sha256"]),
                "invalid recipient request")
        return obj
    current=read(source,True)
    previous=read(before,False)
    if previous and previous["request_id"]==current["request_id"]:return False
    for prior in git("log","--first-parent","--format=%H",before,"--",REQUEST_PATH).splitlines():
        old=read(prior,False)
        if old and old["request_id"]==current["request_id"]:return False
    der=subprocess.check_output(["openssl","x509","-in",str(committed),"-outform","DER"],timeout=30)
    require(hashlib.sha256(der).hexdigest()==current["recipient_certificate_sha256"],"requested recipient certificate mismatch")
    return True

def authorized_recipient(root, event, ref, before, source, manual):
    """Return certificate base64 only for an explicit manual run, new main cert, or fresh existing-recipient marker."""
    if ref != "refs/heads/main":
        return None
    if event == "workflow_dispatch":
        return manual or None
    if event != "push":
        return None
    relative = "ci/private-cuda-recipient.pem"
    committed = root / relative
    if not committed.is_file():
        return None
    require(re.fullmatch(r"[0-9a-f]{40}", before) and re.fullmatch(r"[0-9a-f]{40}", source),
            "missing exact push base/source")
    require(command("git","-C",str(root),"rev-parse","HEAD") == source, "wrong checkout")
    result = subprocess.run(["git","-C",str(root),"diff","--quiet",before,source,"--",relative],
                            stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,timeout=30)
    require(result.returncode in (0,1), "could not establish exact certificate change")
    if requested_existing_recipient(root,before,source,committed):
        return base64.b64encode(committed.read_bytes()).decode("ascii")
    if result.returncode == 0:
        return None
    return base64.b64encode(committed.read_bytes()).decode("ascii")

def select_main_certificate():
    p=argparse.ArgumentParser(description="Select a one-time main push or manual test recipient")
    p.add_argument("--output",type=Path,required=True)
    a=p.parse_args()
    encoded=authorized_recipient(ROOT,os.environ.get("GITHUB_EVENT_NAME",""),
        os.environ.get("GITHUB_REF",""),os.environ.get("GITHUB_EVENT_BEFORE",""),
        os.environ.get("GITHUB_SHA",""),os.environ.get("RECIPIENT_CERT_B64",""))
    if encoded is None:
        return
    with tempfile.TemporaryDirectory() as t:
        print("Recipient certificate SHA256:",certificate(encoded,Path(t)/"cert.pem"))
    with a.output.open("a") as stream:
        stream.write("enabled=true\ncertificate="+encoded+"\n")

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary",type=Path,required=True)
    p.add_argument("--toolkit",type=Path,required=True)
    p.add_argument("--build-log",type=Path,required=True)
    p.add_argument("--out",type=Path,required=True)
    p.add_argument("--measure-only",action="store_true",help="Measure a disposable local archive only; no recipient, ciphertext, upload or output directory")
    a=p.parse_args()
    if not a.measure_only:
        require(os.environ.get("GITHUB_REF")=="refs/heads/main","only explicitly authorized main test")
    source=command("git","-C",str(ROOT),"rev-parse","HEAD")
    tree=command("git","-C",str(ROOT),"rev-parse","HEAD^{tree}")
    run=os.environ.get("GITHUB_RUN_ID","")
    require(source==os.environ.get("GITHUB_SHA") and re.fullmatch(r"[0-9a-f]{40}",source) and run.isdecimal(),"wrong exact run/source")
    require(not command("git","-C",str(ROOT),"status","--porcelain","--untracked-files=normal"),"dirty source")
    encoded=None
    if not a.measure_only:
        encoded=authorized_recipient(ROOT,os.environ.get("GITHUB_EVENT_NAME",""),os.environ.get("GITHUB_REF",""),
            os.environ.get("GITHUB_EVENT_BEFORE",""),source,os.environ.get("RECIPIENT_CERT_B64",""))
        require(encoded is not None and encoded==os.environ.get("RECIPIENT_CERT_B64"),"no explicitly authorized recipient for this run")
    require(not a.out.exists(),"output must not already exist")
    require(not a.binary.is_symlink(), "binary symlink refused")
    binary=a.binary.resolve(strict=True); toolkit=a.toolkit.resolve(strict=True)
    require(sha(toolkit/"redistrib_13.0.2.json")==MANIFEST_SHA,"wrong CUDA toolkit manifest")
    evidence=validate_elf(binary)
    evidence.update(validate_compile(a.build_log,toolkit,binary,source,evidence))
    a.out.parent.mkdir(parents=True,exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="cuda-private-stage-",dir=a.out.parent) as tmp:
        work=Path(tmp); stage=work/"candidate"; stage.mkdir(mode=0o700)
        cert=work/"recipient.pem"
        # A diagnostic archive has no authorized recipient and never leaves this temp directory.
        # The placeholder changes only the 64-character certificate fingerprint field.
        fingerprint="0"*64 if a.measure_only else certificate(encoded,cert)
        shutil.copy2(binary,stage/"burncloud")
        shutil.copy2(ROOT/"THIRD-PARTY-NOTICES.txt",stage/"THIRD-PARTY-NOTICES.txt")
        licenses=toolkit/"licenses"
        require(licenses.is_dir(),"missing toolkit licenses")
        for path in sorted(licenses.rglob("*")):
            if path.is_dir(): continue
            require(path.is_file() and not path.is_symlink(),"unexpected toolkit license entry")
            relative=path.relative_to(licenses)
            require(len(relative.parts)==2 and "LICENSE" in path.name and path.stat().st_size<=1024*1024,"unexpected license source")
            dest=stage/"cuda-licenses"/relative; dest.parent.mkdir(parents=True,exist_ok=True);shutil.copy2(path,dest)
        require((stage/"cuda-licenses").is_dir(),"no CUDA notices")
        record={"source_sha":source,"source_tree":tree,"ci_run_id":run,
                "scope":"internal CUDA test only; compile/link, no GPU execution, no release",
                "cuda_toolkit":"13.0.2","cuda_manifest_sha256":MANIFEST_SHA,
                "architectures":["89-real","100-real","103-real"], "recipient_certificate_sha256":fingerprint,
                "rustc":command("rustc","--version"),"host_compiler":command("g++","--version"),
                "nvcc":command(str(toolkit/"bin/nvcc"),"--version"),**evidence}
        (stage/"BUILD-INFO.json").write_text(json.dumps(record,indent=2)+"\n")
        (stage/"INTERNAL-TEST.txt").write_text("Internal authorized nonproduction test only. No GPU runtime proof, no public release. Do not distribute the decrypted files outside the authorized test. CUDA toolkit/driver/stubs not included. Keep applicable third-party notices.\n")
        entries=sorted(p for p in stage.rglob("*") if p.is_file())
        (stage/"SHA256SUMS").write_text("".join(f"{sha(p)}  {p.relative_to(stage).as_posix()}\n" for p in entries))
        archive=work/"candidate.tar.gz"
        with tarfile.open(archive,"w:gz") as tar: tar.add(stage,arcname="candidate")
        print("CUDA package measurement: "+json.dumps(measure_package(binary,archive),sort_keys=True),flush=True)
        if a.measure_only:
            print("Measurement only: hypothetical gzip archive, no ciphertext or artifact created.")
            return
        # Ciphertext is also temporary until it passes the hard limit. A rejected payload
        # must leave no publishable output directory, even if called outside CI.
        encrypted=work/"candidate.cms"
        encrypt(archive,cert,encrypted)
        print("CUDA encrypted measurement: "+json.dumps(measure_package(binary,archive,encrypted),sort_keys=True),flush=True)
        publish=work/"publish"
        transport=PARTS["stage"](encrypted,{**record,"inner_archive_sha256":sha(archive)},publish)
        require(PARTS["verify_local"](publish,source,run)==transport,"staged split transport verification failed")
        shutil.move(publish,a.out)
        print(json.dumps(transport,indent=2))
if __name__=="__main__": main()
