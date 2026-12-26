#!/usr/bin/env python3
"""Bounded two-part transport for one authenticated CMS ciphertext.

Measured SM89/100/103 gzip package: 454,383,674 bytes, before CMS overhead.
Allow at most 480 MiB total, split into parts of at most 240 MiB so each raw
ZIP stays within the unchanged 256 MiB readback boundary. No plaintext part
or new cryptographic format; recipient reconstructs and authenticates CMS.
"""
import hashlib
import json
from pathlib import Path
import re

MAX_PART = 240 * 1024 * 1024
MAX_CIPHER = 2 * MAX_PART
MAX_META = 64 * 1024
FORMAT = "CMS AuthEnvelopedData AES-256-GCM RSA-OAEP SHA-256"
HEX64 = re.compile(r"[0-9a-f]{64}\Z")


def require(ok,label):
    if not ok:raise ValueError(label)


def sha(path):
    with path.open("rb") as f:return hashlib.file_digest(f,"sha256").hexdigest()


def unique(pairs):
    result={}
    for key,value in pairs:
        require(key not in result,"duplicate transport JSON key")
        result[key]=value
    return result


def parse(raw):
    require(0<len(raw)<=MAX_META,"invalid transport metadata size")
    return json.loads(raw,object_pairs_hook=unique)


def part_file(index):
    require(type(index) is int and index in (1,2),"invalid part index")
    return f"candidate.cms.part-{index:02d}"


def part_dir(index):
    return f"part-{index:02d}"


def validate(meta,source,run):
    require(isinstance(meta,dict) and type(meta.get("transport_schema")) is int and meta["transport_schema"]==2 and
            meta.get("source_sha")==source and meta.get("ci_run_id")==run and meta.get("format")==FORMAT,
            "wrong transport schema/source/run/format")
    total=meta.get("encrypted_bytes")
    require(type(total) is int and 0<total<=MAX_CIPHER and isinstance(meta.get("encrypted_sha256"),str) and
            HEX64.fullmatch(meta["encrypted_sha256"]),"invalid total ciphertext identity")
    parts=meta.get("parts")
    require(isinstance(parts,list) and len(parts)==(1 if total<=MAX_PART else 2),"wrong part count")
    consumed=0
    for index,part in enumerate(parts,1):
        require(isinstance(part,dict) and set(part)=={"index","file","encrypted_bytes","encrypted_sha256"} and
                type(part["index"]) is int and part["index"]==index and part["file"]==part_file(index),
                "unexpected part descriptor/order")
        size=part["encrypted_bytes"]
        require(type(size) is int and size==min(MAX_PART,total-consumed) and size>0 and
                isinstance(part["encrypted_sha256"],str) and HEX64.fullmatch(part["encrypted_sha256"]),
                "invalid part length or hash")
        consumed+=size
    require(consumed==total,"part sizes do not conserve ciphertext")
    return parts


def stage(ciphertext,base_record,out):
    require(not out.exists(),"refuse to overwrite split transport")
    size=ciphertext.stat().st_size
    require(0<size<=MAX_CIPHER,"ciphertext exceeds bounded total")
    out.mkdir(mode=0o700)
    descriptors=[]
    whole=hashlib.sha256()
    with ciphertext.open("rb") as source:
        offset=0
        for index in range(1,(size+MAX_PART-1)//MAX_PART+1):
            length=min(MAX_PART,size-offset)
            d=out/part_dir(index);d.mkdir(mode=0o700)
            filename=part_file(index);h=hashlib.sha256();remaining=length
            with (d/filename).open("xb") as dest:
                while remaining:
                    block=source.read(min(1024*1024,remaining))
                    require(bool(block),"truncated ciphertext")
                    dest.write(block);h.update(block);whole.update(block);remaining-=len(block)
            descriptors.append({"index":index,"file":filename,"encrypted_bytes":length,"encrypted_sha256":h.hexdigest()})
            offset+=length
        require(not source.read(1),"ciphertext grew during split")
    meta={**base_record,"transport_schema":2,"format":FORMAT,"encrypted_bytes":size,
          "encrypted_sha256":whole.hexdigest(),"parts":descriptors}
    validate(meta,base_record["source_sha"],base_record["ci_run_id"])
    require(whole.hexdigest()==sha(ciphertext),"original ciphertext changed during split")
    raw=(json.dumps(meta,indent=2)+"\n").encode()
    require(len(raw)<=MAX_META,"transport metadata too large")
    for part in descriptors:(out/part_dir(part["index"])/"transport.json").write_bytes(raw)
    return meta


def verify_local(dist,source,run):
    first=dist/part_dir(1)/"transport.json"
    require(first.is_file() and not first.is_symlink() and first.stat().st_size<=MAX_META,"missing/invalid transport")
    raw=first.read_bytes();meta=parse(raw);parts=validate(meta,source,run)
    require({p.name for p in dist.iterdir()}=={part_dir(p["index"]) for p in parts},"unexpected local transport entries")
    combined=hashlib.sha256()
    for part in parts:
        d=dist/part_dir(part["index"]);path=d/part["file"];manifest=d/"transport.json"
        require(d.is_dir() and not d.is_symlink() and {p.name for p in d.iterdir()}=={part["file"],"transport.json"},
                "unexpected part directory layout")
        require(manifest.is_file() and not manifest.is_symlink() and manifest.stat().st_size==len(raw) and manifest.read_bytes()==raw,"manifest mismatch")
        require(path.is_file() and not path.is_symlink() and path.stat().st_size==part["encrypted_bytes"],"part length mismatch")
        h=hashlib.sha256()
        with path.open("rb") as f:
            for block in iter(lambda:f.read(1024*1024),b""):
                h.update(block);combined.update(block)
        require(h.hexdigest()==part["encrypted_sha256"],"part hash mismatch")
    require(combined.hexdigest()==meta["encrypted_sha256"],"whole ciphertext hash mismatch")
    return meta
