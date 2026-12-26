#!/usr/bin/env python3
"""One-run private capability exchange for an authorized synthetic P2P benchmark.

Public/ciphertext directories only may become CI artifacts. The receiver's
short-lived private key and decrypted tickets never leave its owner-only
directory or appear in arguments, logs or reports. Artifact provenance (exact
same repository/workflow run, immutable artifact ID and raw ZIP digest) must
be checked by the orchestration layer. No network or public service is used
by this helper.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import stat
import subprocess
import tempfile
import time

SCHEMA=1
MAX_JSON=16*1024
MAX_TICKET=32*1024
MAX_CIPHER=96*1024
MAX_TTL=1200
FORMAT="CMS AuthEnvelopedData AES-256-GCM RSA-OAEP SHA-256"
CTX_FIELDS={"repo","repository_id","run","attempt","candidate_source","candidate_run","candidate_artifact","candidate_zip_sha256","candidate_archive_sha256","binary_sha256","weight_sha256","weight_size","mode"}
HEX40=re.compile(r"[0-9a-f]{40}\Z")
HEX64=re.compile(r"[0-9a-f]{64}\Z")
TICKET=re.compile(rb"(?:burncloud1_|olama1_)[A-Za-z0-9_-]+\Z")


def need(ok,label):
    if not ok:raise ValueError(label)


def unique(pairs):
    d={}
    for k,v in pairs:
        need(k not in d,"duplicate JSON key")
        d[k]=v
    return d


def parse(data):
    return json.loads(data,object_pairs_hook=unique)


def encode(data):
    return (json.dumps(data,sort_keys=True,separators=(",",":"),ensure_ascii=True)+"\n").encode()


def digest(data):return hashlib.sha256(data).hexdigest()


def read_file(path,limit,private=False):
    fd=os.open(path,os.O_RDONLY|os.O_NOFOLLOW|os.O_NONBLOCK)
    try:
        info=os.fstat(fd)
        need(stat.S_ISREG(info.st_mode) and info.st_nlink==1 and 0<info.st_size<=limit,"invalid input file")
        if private:
            need(info.st_uid==os.geteuid() and stat.S_IMODE(info.st_mode)==0o600,"private file must be owner mode 0600")
        with os.fdopen(fd,"rb",closefd=False) as src:
            value=src.read(limit+1)
        after=os.fstat(fd)
        need(len(value)==info.st_size and len(value)<=limit and
             (after.st_size,after.st_mtime_ns,after.st_ctime_ns)==(info.st_size,info.st_mtime_ns,info.st_ctime_ns),
             "input changed or oversized")
        return value
    finally:os.close(fd)


def private_dir(path):
    info=path.lstat()
    need(stat.S_ISDIR(info.st_mode) and info.st_uid==os.geteuid() and stat.S_IMODE(info.st_mode)==0o700,"directory must be caller-owned 0700")


def write_new(path,data):
    private_dir(path.parent)
    fd=os.open(path,os.O_WRONLY|os.O_CREAT|os.O_EXCL|os.O_NOFOLLOW,0o600)
    try:
        with os.fdopen(fd,"wb",closefd=False) as out:
            out.write(data);out.flush();os.fsync(fd)
    finally:os.close(fd)


def mkdir(path):
    path.mkdir(mode=0o700)
    private_dir(path)


def openssl(*args,input_bytes=None):
    p=subprocess.run(["openssl",*map(str,args)],input=input_bytes,stdout=subprocess.PIPE,
                     stderr=subprocess.DEVNULL,timeout=30,check=False)
    need(p.returncode==0,"cryptographic operation failed")
    return p.stdout


def context(data):
    need(isinstance(data,dict) and set(data)==CTX_FIELDS,"invalid context fields")
    need(data["repo"]=="burncloud/node","incorrect repository")
    for key in ("repository_id","run","attempt","candidate_run","candidate_artifact","weight_size"):
        need(type(data[key]) is int,"invalid numeric context")
    need(data["repository_id"]>0 and data["run"]>=0 and data["attempt"]>=1 and data["candidate_run"]>0 and
         data["candidate_artifact"]>0 and 0<data["weight_size"]<=1024**3,"invalid context bounds")
    need(data["mode"] in ("direct","relay") and (data["run"]>0 or data["mode"]=="direct"),"local test cannot authorize relay")
    need(isinstance(data["candidate_source"],str) and HEX40.fullmatch(data["candidate_source"]),"invalid source")
    for k in ("candidate_zip_sha256","candidate_archive_sha256","binary_sha256","weight_sha256"):
        need(isinstance(data[k],str) and HEX64.fullmatch(data[k]),"invalid digest")
    return data


def cert_fingerprint(raw):
    need(re.fullmatch(br"-----BEGIN CERTIFICATE-----\r?\n[A-Za-z0-9+/=\r\n]+-----END CERTIFICATE-----\r?\n?",raw) is not None,"invalid certificate PEM")
    descr=openssl("x509","-noout","-text",input_bytes=raw).decode()
    bits=re.search(r"Public-Key: \((\d+) bit\)",descr)
    need("Public Key Algorithm: rsaEncryption" in descr and bits and 3072<=int(bits[1])<=4096,"invalid recipient RSA key")
    openssl("x509","-noout","-checkend","60",input_bytes=raw)
    return digest(openssl("x509","-outform","DER",input_bytes=raw))


def recipient_record(public,expected,now=None):
    now=int(time.time()) if now is None else now
    private_dir(public)
    raw=read_file(public/"recipient.json",MAX_JSON);j=parse(raw)
    need(isinstance(j,dict) and set(j)=={"schema","context","nonce","created_at","expires_at","recipient_sha256"} and type(j["schema"]) is int and j["schema"]==SCHEMA,"invalid recipient fields")
    need(context(j["context"])==context(expected),"recipient run/candidate mismatch")
    need(isinstance(j["nonce"],str) and HEX64.fullmatch(j["nonce"]),"invalid nonce")
    need(type(j["created_at"]) is int and type(j["expires_at"]) is int and
         60<=j["expires_at"]-j["created_at"]<=MAX_TTL and
         j["created_at"]<=now+15 and j["expires_at"]>now,"recipient expired or invalid clock")
    cert_raw=read_file(public/"recipient.pem",16*1024)
    need(j["recipient_sha256"]==cert_fingerprint(cert_raw),"recipient certificate mismatch")
    return j,digest(raw),cert_raw


def create_recipient(expected,public,private,ttl=900,now=None):
    expected=context(expected);now=int(time.time()) if now is None else now
    need(type(ttl) is int and 60<=ttl<=MAX_TTL,"invalid recipient TTL")
    pub=public.resolve();priv=private.resolve()
    need(pub!=priv and pub not in priv.parents and priv not in pub.parents,"public and private directories must be separate")
    need(not public.exists() and not public.is_symlink() and not private.exists() and not private.is_symlink(),"recipient directories already exist")
    mkdir(public);mkdir(private)
    previous=os.umask(0o077)
    try:
        p=subprocess.run(["openssl","req","-x509","-newkey","rsa:3072","-nodes","-days","1","-subj","/CN=BurnCloud synthetic P2P one-run recipient","-keyout",str(private/"key.pem"),"-out",str(public/"recipient.pem")],
                         stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,timeout=30)
        need(p.returncode==0,"recipient creation failed")
    finally:os.umask(previous)
    read_file(private/"key.pem",16*1024,private=True)
    record={"schema":SCHEMA,"context":expected,"nonce":secrets.token_hex(32),"created_at":now,"expires_at":now+ttl,
            "recipient_sha256":cert_fingerprint(read_file(public/"recipient.pem",16*1024))}
    write_new(public/"recipient.json",encode(record))
    return record


def check_slot(slot):need(type(slot) is int and slot in (1,2),"invalid source slot")


def validate_ticket(raw):
    need(0<len(raw)<=MAX_TICKET and TICKET.fullmatch(raw),"invalid capability")
    return raw.decode("ascii")


def seal(expected,public,ticket_file,slot,out,now=None):
    check_slot(slot);record,record_sha,cert_raw=recipient_record(public,expected,now)
    ticket=validate_ticket(read_file(ticket_file,MAX_TICKET+1,private=True).removesuffix(b"\n"))
    body=encode({"schema":SCHEMA,"recipient_record_sha256":record_sha,"slot":slot,"ticket":ticket})
    with tempfile.TemporaryDirectory(prefix="burncloud-wan-encrypt-") as t:
        cert=Path(t)/"frozen.pem";write_new(cert,cert_raw)
        encrypted=openssl("cms","-encrypt","-binary","-aes-256-gcm","-outform","DER","-recip",cert,
                          "-keyopt","rsa_padding_mode:oaep","-keyopt","rsa_oaep_md:sha256","-keyopt","rsa_mgf1_md:sha256",
                          input_bytes=body)
    need(0<len(encrypted)<=MAX_CIPHER,"invalid ciphertext size")
    transport={"schema":SCHEMA,"context":record["context"],"recipient_record_sha256":record_sha,"slot":slot,
               "format":FORMAT,"encrypted_bytes":len(encrypted),"encrypted_sha256":digest(encrypted)}
    mkdir(out);write_new(out/"ticket.cms",encrypted);write_new(out/"transport.json",encode(transport))
    return transport


def open_ticket(expected,public,private,bundle,slot,now=None):
    check_slot(slot);record,record_sha,cert_raw=recipient_record(public,expected,now)
    private_dir(private);private_dir(bundle)
    key_raw=read_file(private/"key.pem",16*1024,private=True)
    transport=parse(read_file(bundle/"transport.json",MAX_JSON))
    need(isinstance(transport,dict) and set(transport)=={"schema","context","recipient_record_sha256","slot","format","encrypted_bytes","encrypted_sha256"},"invalid transport fields")
    need(type(transport["schema"]) is int and transport["schema"]==SCHEMA and
         context(transport["context"])==record["context"] and transport["recipient_record_sha256"]==record_sha and
         type(transport["slot"]) is int and transport["slot"]==slot and transport["format"]==FORMAT,"transport binding mismatch")
    cipher=read_file(bundle/"ticket.cms",MAX_CIPHER)
    need(type(transport["encrypted_bytes"]) is int and transport["encrypted_bytes"]==len(cipher) and
         transport["encrypted_sha256"]==digest(cipher),"ciphertext digest/size mismatch")
    with tempfile.TemporaryDirectory(prefix="burncloud-wan-decrypt-") as t:
        cert=Path(t)/"frozen.pem";key=Path(t)/"key.pem";write_new(cert,cert_raw);write_new(key,key_raw)
        plain=openssl("cms","-decrypt","-binary","-inform","DER","-recip",cert,"-inkey",key,input_bytes=cipher)
    need(0<len(plain)<=MAX_TICKET+1024,"invalid decrypted envelope")
    payload=parse(plain)
    need(isinstance(payload,dict) and set(payload)=={"schema","recipient_record_sha256","slot","ticket"} and
         type(payload["schema"]) is int and payload["schema"]==SCHEMA and payload["recipient_record_sha256"]==record_sha and
         type(payload["slot"]) is int and payload["slot"]==slot and isinstance(payload["ticket"],str),"decrypted envelope binding mismatch")
    return validate_ticket(payload["ticket"].encode("ascii"))


def main():
    p=argparse.ArgumentParser(description=__doc__)
    sub=p.add_subparsers(dest="action",required=True)
    for action in ("recipient","seal","open"):
        s=sub.add_parser(action);s.add_argument("--context",type=Path,required=True);s.add_argument("--public",type=Path,required=True)
        if action!="seal":s.add_argument("--private",type=Path,required=True)
        if action=="recipient":s.add_argument("--ttl",type=int,default=900)
        if action!="recipient":s.add_argument("--slot",type=int,required=True)
        if action=="seal":s.add_argument("--ticket-file",type=Path,required=True);s.add_argument("--out",type=Path,required=True)
        if action=="open":s.add_argument("--bundle",type=Path,required=True);s.add_argument("--ticket-file",type=Path,required=True)
    a=p.parse_args()
    expected=context(parse(read_file(a.context,MAX_JSON)))
    if a.action=="recipient":create_recipient(expected,a.public,a.private,a.ttl)
    elif a.action=="seal":seal(expected,a.public,a.ticket_file,a.slot,a.out)
    else:write_new(a.ticket_file,(open_ticket(expected,a.public,a.private,a.bundle,a.slot)+"\n").encode())
    print(f"Authorized {a.action} completed; no plaintext capability logged.")

if __name__=="__main__":
    try:main()
    except (OSError,ValueError,subprocess.SubprocessError):
        # Exceptions may contain contents of invalid JSON or sensitive input paths.
        raise SystemExit("WAN capability operation rejected; no ticket printed.") from None
