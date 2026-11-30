# End-to-end: the real Starx Lite image (desktop, Firefox, starx-init) in
# orbitvm, with the newest starx-agent laid over it from a test data disk
# (make-data-disk.sh), driven through orbitvm's control pipe. Hidden; uses
# private copies of orbitvm and of the image so nobody else's files are held.
# Only local servers are reached (orbitvm's --proxy-allow-loopback test flag).
param([int] $Timeout = 900, [switch] $KeepCopies)
$ErrorActionPreference = 'Stop'
$orbit = 'C:\Users\Stormblazer\Documents\Projects\OrbitPC'
$run = Join-Path $orbit 'run\starx-agent'
# A fresh folder per run: a file of an earlier run can stay locked for a while
# (seen: initrd.img refused writes after a run, with no process of ours left).
$stamp = Get-Date -Format 'HHmmss'
$lite = Join-Path $run "lite-$stamp"
$dotnet = Join-Path $env:USERPROFILE '.dotnet\dotnet.exe'
New-Item -ItemType Directory -Force $lite | Out-Null
Copy-Item (Join-Path $orbit 'out\*') $run -Recurse -Force
foreach ($f in 'vmlinuz', 'initrd.img', 'starx-lite.sqfs', 'VERSION') {
    Copy-Item (Join-Path $orbit "guest\lite\$f") $lite -Force
}
$wsl = '/mnt/c/Users/Stormblazer/Documents/Projects'
wsl -d Ubuntu -- bash "$wsl/Starx/crates/starx-agent/tests/vm/make-data-disk.sh" "$wsl/OrbitPC/guest/lite/bin/starx-agent" "$wsl/OrbitPC/run/starx-agent/lite-$stamp/data.img" 512M | Out-Host

$name = 'agentlite'
# starx.offline=1: the agent's proxy opens loopback destinations only, so
# Firefox's own background requests (see run-firefox-contacts.sh) never leave
# the guest during a test. Without it, the 05:07/05:09 test boots let 6 or so
# Firefox requests out to Mozilla/Google through orbitvm.
$cmdline = 'console=ttyS0,115200 acpi=off nolapic noapic pci=conf1 no_timer_check io_delay=none loglevel=4 starx.lite=1 starx.data=/dev/vdb starx.desktops=Ace,Nova,Pebble,Lumen starx.offline=1'
# Fresh log names per run too: files written by an earlier run were seen to stay
# unwritable from PowerShell afterwards (and a redirect into one silently kept
# the old content).
$out = Join-Path $lite 'out.txt'
$err = Join-Path $lite 'err.txt'
$a = @('orbitvm.dll', 'boot', '--name', $name, '--kernel', "`"$lite\vmlinuz`"", '--initrd', "`"$lite\initrd.img`"",
       '--cmdline', "`"$cmdline`"", '--ram', '1024', '--timeout', "$Timeout",
       '--cdrom', "`"$lite\starx-lite.sqfs`"", '--disk', "`"$lite\data.img`"", '--proxy-allow-loopback')
$p = Start-Process -FilePath $dotnet -ArgumentList $a -WorkingDirectory $run -WindowStyle Hidden `
     -RedirectStandardOutput $out -RedirectStandardError $err -PassThru
$null = $p.Handle

$reqn = 0
function Ctl([string] $json, [int] $max = 700) {
    $script:reqn++
    $f = Join-Path $lite "req-$($script:reqn).json"
    [System.IO.File]::WriteAllText($f, $json)
    $o = (& $dotnet (Join-Path $run 'orbitvm.dll') ctl --name $name "@$f" 2>&1) -join "`n"
    $s = if ($o.Length -gt $max) { $o.Substring(0, $max) + "...($($o.Length) chars)" } else { $o }
    "REQ $json`n  -> $s"
}
function Shot([string] $file) {
    & $dotnet (Join-Path $run 'orbitvm.dll') ctl --name $name shot (Join-Path $lite $file) 2>&1 | Out-Null
    "shot: $(Join-Path $lite $file)"
}
$deadline = (Get-Date).AddSeconds(180)
do {
    Start-Sleep -Seconds 2
    $s = (& $dotnet (Join-Path $run 'orbitvm.dll') ctl --name $name status 2>&1) -join ''
} until ($s -match '"connected":\s*true' -or (Get-Date) -gt $deadline -or $p.HasExited)
"status: $s"
Start-Sleep -Seconds 20   # let the desktop and Firefox settle
Ctl '{"op":"hello"}'
Ctl '{"op":"sysinfo"}'
Ctl '{"op":"ui.desktops"}'
Ctl '{"op":"ui.windows"}' 1500
Shot 'lite-1-start.png'
Ctl '{"op":"ui.desktop","n":"Pebble"}'
Start-Sleep -Seconds 1
Shot 'lite-2-pebble.png'
Ctl '{"op":"ui.launch","app":"terminal","desktop":"Nova"}' 1500
Start-Sleep -Seconds 2
Shot 'lite-3-terminal-on-nova.png'
Ctl '{"op":"ui.windows"}' 1500
Ctl '{"op":"clipboard.set","text":"orbit clipboard test \u00e9"}'
Ctl '{"op":"clipboard.get"}'
Ctl '{"op":"ui.desktop","n":1}'
Ctl '{"op":"browser.read"}'
Ctl '{"op":"browser.open","url":"https://example.com"}'
Ctl '{"op":"ui.launch","app":"firefox"}'
Ctl '{"op":"exec","cmd":"id; cat /run/starx-lite/session; ls -la /usr/bin/starx-agent; ip -br addr 2>/dev/null || cat /proc/net/if_inet6"}' 1500
$port = 47091
$site = '/home/stormblazer/.cache/starx/agent-test/run/site'
$web = Start-Process -FilePath 'wsl' -ArgumentList @('-d', 'Ubuntu', '--', 'python3', '-m', 'http.server', "$port", '--bind', '127.0.0.1', '--directory', $site) -WindowStyle Hidden -PassThru
Start-Sleep -Seconds 3
# The image has python3 but no curl: a tiny fetcher, put there with write_file.
$py = @"
import hashlib, sys, time, urllib.request
o = urllib.request.build_opener(urllib.request.ProxyHandler({'http': 'http://127.0.0.1:3128'}))
t = time.time()
d = o.open('http://127.0.0.1:%s/big.bin' % sys.argv[1], timeout=90).read()
print(len(d), 'bytes in', round(time.time() - t, 2), 's', hashlib.sha256(d).hexdigest())
p = o.open('http://127.0.0.1:%s/page2.html' % sys.argv[1], timeout=30).read().decode()
print('page2 title ok' if '<title>Page Two</title>' in p else 'page2 wrong: ' + p[:200])
import threading
sums = []
def one():
    d = o.open('http://127.0.0.1:%s/big.bin' % sys.argv[1], timeout=120).read()
    sums.append(hashlib.sha256(d).hexdigest())
t = time.time()
th = [threading.Thread(target=one) for _ in range(8)]
[x.start() for x in th]
[x.join() for x in th]
print('8 parallel x 5 MB in', round(time.time() - t, 2), 's;', len(sums), 'done;', 'all same' if len(set(sums)) == 1 else 'DIFFERENT', sums[0] if sums else '')
"@
$b64 = [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($py))
Ctl ('{"op":"write_file","path":"~/proxytest.py","data_b64":"' + $b64 + '"}')
# no_proxy cleared: the exec environment rightly says 127.0.0.1 is not proxied,
# but this test's server is reached through the link on purpose.
Ctl ('{"op":"exec","cmd":"no_proxy= NO_PROXY= python3 ~/proxytest.py ' + $port + '; rm -f ~/proxytest.py","timeout_s":120}') 1500
"host big.bin: $(wsl -d Ubuntu -- sha256sum $site/big.bin)"
Stop-Process -Id $web.Id -ErrorAction SilentlyContinue
wsl -d Ubuntu -- pkill -f "http.server $port"
Shot 'lite-4-end.png'
Ctl '{"op":"power.shutdown"}'
$null = $p.WaitForExit(90000)
if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force; "orbitvm did not exit in 90 s; stopped" }
"orbitvm exit code: $($p.ExitCode)  (0 = clean power-off through starx-init)"
Get-Content $out | Select-String -Pattern 'starx-agent|powering|off after' | Select-Object -Last 12 | ForEach-Object { $_.Line }
Get-Content $err | Select-String -Pattern 'proxy opened' | ForEach-Object { "orbitvm says: " + $_.Line.Trim() }
if (-not $KeepCopies) {
    # Only this run's own copies, in this run's own folder. Through WSL: from
    # PowerShell these files were seen refusing deletion for a while after a run.
    Start-Sleep -Seconds 2
    wsl -d Ubuntu -- rm -f "$wsl/OrbitPC/run/starx-agent/lite-$stamp/starx-lite.sqfs" "$wsl/OrbitPC/run/starx-agent/lite-$stamp/data.img"
}
