#!/usr/bin/env python3
# Reads, then (with "set") replaces, the B2 bucket's lifecycle rules over B2's S3 API, SigV4-signed with
# mf's backup key (Alex 2026-12-13: deleted files stayed in B2 as hidden versions). Prints no secret.
import datetime, hashlib, hmac, sys, urllib.request, urllib.error
HOST = "s3.eu-central-003.backblazeb2.com"; REGION = "eu-central-003"; BUCKET = "public-microforge"
KEY_ID = "00375ac6a7f0ead0000000004"
SECRET = open("/run/secrets/backblaze-microforge").read().strip()
RULES = b"""<?xml version="1.0" encoding="UTF-8"?>
<LifecycleConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Rule><ID>delete-hidden-after-1-day</ID><Filter><Prefix></Prefix></Filter><Status>Enabled</Status>
    <NoncurrentVersionExpiration><NoncurrentDays>1</NoncurrentDays></NoncurrentVersionExpiration>
    <AbortIncompleteMultipartUpload><DaysAfterInitiation>7</DaysAfterInitiation></AbortIncompleteMultipartUpload></Rule>
</LifecycleConfiguration>"""
def req(method, body=b""):
    now = datetime.datetime.now(datetime.timezone.utc); amz = now.strftime("%Y%m%dT%H%M%SZ"); day = now.strftime("%Y%m%d")
    ph = hashlib.sha256(body).hexdigest()
    hdrs = {"host": HOST, "x-amz-content-sha256": ph, "x-amz-date": amz}
    if body: hdrs["content-md5"] = __import__("base64").b64encode(hashlib.md5(body).digest()).decode()
    signed = ";".join(sorted(hdrs)); canon_h = "".join(f"{k}:{hdrs[k]}\n" for k in sorted(hdrs))
    creq = "\n".join([method, f"/{BUCKET}", "lifecycle=", canon_h, signed, ph])
    scope = f"{day}/{REGION}/s3/aws4_request"
    sts = "\n".join(["AWS4-HMAC-SHA256", amz, scope, hashlib.sha256(creq.encode()).hexdigest()])
    k = ("AWS4" + SECRET).encode()
    for p in (day, REGION, "s3", "aws4_request"): k = hmac.new(k, p.encode(), hashlib.sha256).digest()
    sig = hmac.new(k, sts.encode(), hashlib.sha256).hexdigest()
    h = {kk: v for kk, v in hdrs.items() if kk != "host"}
    h["Authorization"] = f"AWS4-HMAC-SHA256 Credential={KEY_ID}/{scope}, SignedHeaders={signed}, Signature={sig}"
    r = urllib.request.Request(f"https://{HOST}/{BUCKET}?lifecycle=", data=body or None, method=method, headers=h)
    try:
        with urllib.request.urlopen(r, timeout=30) as resp: return resp.status, resp.read().decode()
    except urllib.error.HTTPError as e: return e.code, e.read().decode()
print("before:", *req("GET"))
if sys.argv[1:] == ["set"]:
    print("set:", *req("PUT", RULES))
    print("after:", *req("GET"))
