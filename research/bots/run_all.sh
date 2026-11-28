#!/bin/bash
# Read-only. Collect the same block window for several bots, then analyze each.
# Usage: bash run_all.sh OUTDIR [HOURS]
set -u
OUT=${1:-out_bots}; HOURS=${2:-24}
HERE="$(cd "$(dirname "$0")" && pwd)"
mkdir -p "$OUT"
HEAD=$(python3 - <<'P'
import json,urllib.request,ssl,os
ctx=ssl.create_default_context(cafile="/etc/ssl/cert.pem") if os.path.exists("/etc/ssl/cert.pem") else None
r=urllib.request.Request("https://arb1.arbitrum.io/rpc",data=json.dumps({"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}).encode(),headers={"Content-Type":"application/json"})
print(int(json.load(urllib.request.urlopen(r,context=ctx,timeout=30))["result"],16))
P
)
FROM=$((HEAD - HOURS*14400))
echo "window $FROM..$HEAD"
for A in 0x93c30e6e09f698cfea99b09b5166ed90cfaedd17 0x32a4e6384c44687f9061977c662949779a39e802 0x278d858f05b94576c1e6f73285886876ff6ef8d2 0xef0df9a49025512f0d5e3b45dcc27903af984834; do
  python3 -I "$HERE/collect.py" --address $A --out "$OUT/$A" --from-block $FROM --to-block $HEAD --max-detail ${MAXD:-1200} --prev-sample 200 2> "$OUT/$A.log" &
  sleep 20
done
wait
for A in "$OUT"/0x*/; do
  python3 -I "$HERE/analyze.py" "$A" > "${A%/}.analysis.json" 2> "${A%/}.analyze.err" || echo "analyze failed: $A"
done
echo DONE
