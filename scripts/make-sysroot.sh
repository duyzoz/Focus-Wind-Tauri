#!/usr/bin/env bash
# Regenerate .sysroot/ from the apt -dev package closure WITHOUT installing anything.
# Why: this machine's base image pins a custom libzstd1 (+hatch2) whose binary
# differs substantially from stock, so the stock -dev packages cannot be
# installed via apt (they would require downgrading that core library).
# Instead we download the .debs and extract them into a local sysroot that
# pkg-config points at. No system file is touched; delete .sysroot/ to undo.
set -euo pipefail
cd "$(dirname "$0")/.."

PKGS="libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev libxdo-dev libssl-dev build-essential"

# Full recursive closure: parse BOTH "Depends: <name>" lines and bare
# package-name lines (section headers + alternative resolutions).
apt-cache depends --recurse --no-recommends --no-suggests --no-conflicts \
  --no-breaks --no-replaces --no-enhances $PKGS 2>/dev/null \
  | python3 -c "
import re, sys
names = set()
for line in sys.stdin:
    m = re.match(r'^  Depends: <?([a-z0-9][a-z0-9+.-]*)', line)
    if m:
        names.add(m.group(1))
        continue
    m = re.match(r'^\s*([a-z0-9][a-z0-9+.-]*)\s*$', line)
    if m:
        names.add(m.group(1))
print('\n'.join(sorted(names)))
" > /tmp/fw-deps.txt

# Keep only packages whose candidate version is actually downloadable
# (skips virtual packages and Hatch-pinned libs like libzstd1, whose
# candidate has no archive source). Uses one batched apt-cache policy call.
python3 - <<'EOF'
import subprocess, re, sys
pkgs = [l.strip() for l in open('/tmp/fw-deps.txt') if l.strip()]
dl = []
for i in range(0, len(pkgs), 100):
    chunk = pkgs[i:i+100]
    out = subprocess.run(['apt-cache', 'policy'] + chunk, capture_output=True, text=True).stdout
    cur = None; cand = None; cand_ok = False; results = {}; on_cand_entry = False
    for line in out.splitlines():
        m = re.match(r'^([^ \t][^:]*):\s*$', line)
        if m:
            if cur is not None: results[cur] = cand_ok
            cur = m.group(1); cand = None; cand_ok = False; on_cand_entry = False
            continue
        m = re.match(r'^\s+Candidate: (\S+)', line)
        if m:
            cand = m.group(1); continue
        m = re.match(r'^\s+(?:\*\*\* )?(\S+) \d+.*$', line)
        if m:
            on_cand_entry = (cand is not None and m.group(1) == cand)
            continue
        if on_cand_entry and ('http://' in line or 'https://' in line):
            cand_ok = True; on_cand_entry = False
    if cur is not None: results[cur] = cand_ok
    for p in chunk:
        if results.get(p): dl.append(p)
open('/tmp/fw-real.txt','w').write('\n'.join(dl) + '\n')
print(f"{len(dl)} of {len(pkgs)} packages have a downloadable candidate", file=sys.stderr)
EOF

mkdir -p .sysroot-debs
cd .sysroot-debs
apt-get download $(cat /tmp/fw-real.txt | tr '\n' ' ')

rm -rf ../.sysroot
mkdir -p ../.sysroot
for deb in *.deb; do
  dpkg-deb -x "$deb" ../.sysroot
done
echo "sysroot ready: $(du -sh ../.sysroot | cut -f1) ($(ls *.deb | wc -l) packages, $(find ../.sysroot -name '*.pc' | wc -l) .pc files)"
