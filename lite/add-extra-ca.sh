#!/bin/bash
# Trust extra CA certificates inside the Starx Lite root tree.
#
#   bash lite/add-extra-ca.sh <tree>
#
# WHY. Starx Lite has no network card: every byte leaves through starx-agent's web proxy, then through the HOST PC's own network stack. A
# host whose antivirus inspects HTTPS (Norton "Web/Mail Shield" on Storm's PC) re-signs every certificate with its own root, which the host
# trusts and the guest does not, so inside the guest EVERY https:// site fails verification - Firefox, Python, Claude Code, all of it.
# `OrbitPC/tools/export-host-tls-root.ps1` writes the PUBLIC root certificate to OrbitPC/guest/lite/extra-ca/*.pem; this step puts those into
# the image: the system bundle, an openssl hashed link, /usr/local/share/ca-certificates, and Firefox's policy (Certificates.Install).
#
# The agent never runs anything as root (by design), so trust can only be added here, at build time. No files in extra-ca/ = nothing changes.
# To undo: delete the .pem from extra-ca/ and rebuild.
set -euo pipefail
TREE="${1:?usage: add-extra-ca.sh <tree>}"
DIR="${ORBIT_EXTRA_CA_DIR:-/mnt/c/Users/Stormblazer/Documents/Projects/OrbitPC/guest/lite/extra-ca}"
shopt -s nullglob
files=("$DIR"/*.pem)
if [ ${#files[@]} -eq 0 ]; then echo "  extra CAs: none (nothing in $DIR)"; exit 0; fi

BUNDLE="$TREE/etc/ssl/certs/ca-certificates.crt"
[ -f "$BUNDLE" ] || { echo "  extra CAs: $BUNDLE is missing (no CA bundle in this tree)" >&2; exit 1; }
chmod u+w "$BUNDLE" "$TREE/etc/ssl/certs" 2>/dev/null || true
mkdir -p "$TREE/usr/local/share/ca-certificates"
installed=()
for f in "${files[@]}"; do
    name="$(basename "$f" .pem)"
    # only a real certificate, and say whose it is: a typo'd file must not silently become "trust everything in here"
    openssl x509 -in "$f" -noout >/dev/null 2>&1 || { echo "  extra CAs: $f is not a PEM certificate - skipped" >&2; continue; }
    subj="$(openssl x509 -in "$f" -noout -subject | sed 's/^subject= *//')"
    sha1="$(openssl x509 -in "$f" -noout -fingerprint -sha1 | sed 's/.*=//; s/://g')"
    install -m644 "$f" "$TREE/usr/local/share/ca-certificates/$name.crt"
    install -m644 "$f" "$TREE/etc/ssl/certs/$name.pem"
    marker="# EXTRA-CA $name"
    if ! grep -qF "$marker" "$BUNDLE"; then
        { echo "$marker: $subj (sha1 $sha1)"; cat "$f"; } >> "$BUNDLE"
    fi
    h="$(openssl x509 -hash -noout -in "$f")"
    ln -sf "$name.pem" "$TREE/etc/ssl/certs/$h.0"
    installed+=("/usr/local/share/ca-certificates/$name.crt")
    echo "  extra CA trusted: $subj (sha1 $sha1)"
done

# Firefox ignores the system store, so give it the same roots through its enterprise policy.
POL="$TREE/opt/firefox/distribution/policies.json"
if [ -f "$POL" ] && [ ${#installed[@]} -gt 0 ]; then
    python3 - "$POL" "${installed[@]}" <<'PY'
import json, sys
path, certs = sys.argv[1], sys.argv[2:]
with open(path) as f:
    d = json.load(f)
pol = d.setdefault("policies", {})
cur = pol.setdefault("Certificates", {})
have = list(cur.get("Install", []))
for c in certs:
    if c not in have:
        have.append(c)
cur["Install"] = have
with open(path, "w") as f:
    json.dump(d, f, indent=2)
    f.write("\n")
print("  firefox policy: Certificates.Install =", have)
PY
fi
