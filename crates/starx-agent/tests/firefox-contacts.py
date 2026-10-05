#!/usr/bin/env python3
"""What does Starx Lite's Firefox try to reach on its own?

Runs Firefox exactly as Starx Lite's init does (`--marionette --profile <p>`,
with guest-image's user.js and policies.json) in the sealed test network
(run through run-firefox-contacts.sh), with starx-agent as its proxy and this
script as the host end of the Orbit link. Every place Firefox asks the proxy
for is recorded and REFUSED - nothing leaves this machine. Nobody touches the
welcome / Terms of Use screen.

    python3 firefox-contacts.py <firefox dir with distribution/policies.json> <user.js> [seconds]
"""
import os
import shutil
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import harness  # noqa: E402  (the Host class and constants)

FFDIR, USERJS = sys.argv[1], sys.argv[2]
SECONDS = int(sys.argv[3]) if len(sys.argv) > 3 else 120
EXTRA = sys.argv[4] if len(sys.argv) > 4 and sys.argv[4] else None  # more prefs to try
WORK = os.path.expanduser("~/.cache/starx/agent-test/contacts")
shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK + "/home/.local/share/starx-lite/firefox")
profile = WORK + "/home/.local/share/starx-lite/firefox"
shutil.copy(USERJS, profile + "/user.js")
if EXTRA:
    with open(profile + "/user.js", "a") as f, open(EXTRA) as x:
        f.write("\n// ---- extra prefs under test\n" + x.read())
    print("with extra prefs from", EXTRA)

LINK = 47301
agent = subprocess.Popen([harness.AGENT, "--tcp", str(LINK), "--proxy-port", "3128"],
                         env=dict(os.environ, HOME=WORK + "/home"),
                         stdout=open(WORK + "/agent.log", "wb"), stderr=subprocess.STDOUT)


class RefuseAll(harness.Host):
    def _open(self, chan, target):
        self.send_frame(harness.REFUSED, chan, b"recorded and refused by firefox-contacts.py")


h = RefuseAll(LINK)
h.event("hello")
env = dict(os.environ, HOME=WORK + "/home", MOZ_HEADLESS="1", MOZ_CRASHREPORTER_DISABLE="1")
for kv in os.environ.get("FF_EXTRA_ENV", "").split():
    k, _, v = kv.partition("=")
    env[k] = v
    print("with Firefox environment", kv)
ff = subprocess.Popen([FFDIR + "/firefox", "--marionette", "--profile", profile], env=env,
                      stdout=open(WORK + "/firefox.log", "wb"), stderr=subprocess.STDOUT)
t0 = time.time()
seen = []
while time.time() - t0 < SECONDS:
    while len(seen) < len(h.opens):
        seen.append((round(time.time() - t0, 1), h.opens[len(seen)]))
    time.sleep(0.5)
ff.terminate()
try:
    ff.wait(10)
except subprocess.TimeoutExpired:
    ff.kill()
agent.terminate()
counts = {}
for _, t in seen:
    counts[t] = counts.get(t, 0) + 1
print("Firefox asked the proxy for %d connection(s) in %d s, to %d place(s):" % (len(seen), SECONDS, len(counts)))
for t, n in sorted(counts.items(), key=lambda x: -x[1]):
    first = min(s for s, tt in seen if tt == t)
    print("  %-55s x%-3d first after %ss" % (t, n, first))
prefs = open(profile + "/prefs.js").read() if os.path.exists(profile + "/prefs.js") else ""
print("terms accepted in prefs.js:", "termsofuse.acceptedVersion" in prefs)
