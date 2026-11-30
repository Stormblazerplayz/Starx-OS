# Run starx-agent inside orbitvm with the Starx Lite kernel and a tiny test
# initramfs (see make-initramfs.py). Hidden processes only; nothing on screen.
#
#   selftest : the agent as PID 1 runs its root-only checks (requests really
#              run as orbit, files are created as orbit, no capabilities...)
#              and powers off; exit code 80 ('P') = passed, 70 ('F') = failed.
#   link     : the agent runs on the real Orbit link (/dev/hvc0); this script
#              then drives it through orbitvm's control pipe (ctl) and checks
#              the answers, including the web proxy end to end.
param(
    [ValidateSet('selftest', 'link')] [string] $Mode = 'selftest',
    [int] $Timeout = 120
)
$ErrorActionPreference = 'Stop'
# Fresh file names per run: files of an earlier run were seen to stay unwritable.
$stamp = Get-Date -Format 'HHmmss'
$orbit = 'C:\Users\Stormblazer\Documents\Projects\OrbitPC'
$run = Join-Path $orbit 'run\starx-agent'
$dotnet = Join-Path $env:USERPROFILE '.dotnet\dotnet.exe'
New-Item -ItemType Directory -Force $run | Out-Null
# orbitvm is rebuilt in out\ during the night: run a private copy.
Copy-Item (Join-Path $orbit 'out\*') $run -Recurse -Force
$wslRun = '/mnt/c/Users/Stormblazer/Documents/Projects/OrbitPC/run/starx-agent'
$agent = '/mnt/c/Users/Stormblazer/Documents/Projects/OrbitPC/guest/lite/bin/starx-agent'
wsl -d Ubuntu -- python3 /mnt/c/Users/Stormblazer/Documents/Projects/Starx/crates/starx-agent/tests/vm/make-initramfs.py $agent "$wslRun/agent-test-$stamp.img" | Out-Host

$kernel = Join-Path $orbit 'guest\lite\vmlinuz'
$cmdline = "console=ttyS0,115200 acpi=off nolapic noapic pci=conf1 no_timer_check io_delay=none loglevel=4 starx.agent.test=$Mode starx.desktops=Ace,Nova"
$out = Join-Path $run "vm-$Mode-$stamp.out.txt"
$err = Join-Path $run "vm-$Mode-$stamp.err.txt"
$args = @('orbitvm.dll', 'boot', '--kernel', $kernel, '--initrd', (Join-Path $run "agent-test-$stamp.img"),
          '--cmdline', "`"$cmdline`"", '--ram', '1024', '--timeout', "$Timeout", '--name', 'agenttest',
          '--proxy-allow-loopback')
$p = Start-Process -FilePath $dotnet -ArgumentList $args -WorkingDirectory $run -WindowStyle Hidden `
     -RedirectStandardOutput $out -RedirectStandardError $err -PassThru
$null = $p.Handle  # keeps the exit code readable after the process ends
if ($Mode -eq 'selftest') {
    $null = $p.WaitForExit(($Timeout + 30) * 1000)
    Get-Content $out | Select-String -Pattern 'PASS|FAIL|SELFTEST|starx-agent' | ForEach-Object { $_.Line }
    "orbitvm exit code: $($p.ExitCode)  (80 = passed, 70 = failed)"
    wsl -d Ubuntu -- rm -f "$wslRun/agent-test-$stamp.img"
    exit 0
}
# link mode: wait for the guest agent, then drive it through the control pipe.
$reqn = 0
function Ctl([string] $json) {
    $script:reqn++
    $f = Join-Path $run "req-$stamp-$($script:reqn).json"
    [System.IO.File]::WriteAllText($f, $json)
    $o = & $dotnet (Join-Path $run 'orbitvm.dll') ctl --name agenttest "@$f" 2>&1
    return ($o -join "`n")
}
$deadline = (Get-Date).AddSeconds(60)
do {
    Start-Sleep -Milliseconds 1000
    $s = & $dotnet (Join-Path $run 'orbitvm.dll') ctl --name agenttest status 2>&1
} until (($s -join '') -match '"connected":\s*true' -or (Get-Date) -gt $deadline)
"status: $($s -join ' ')"
$results = @()
foreach ($req in @(
    '{"op":"hello"}',
    '{"op":"exec","cmd":"id; uname -r; cat /etc/os-release | head -2"}',
    '{"op":"exec","cmd":"echo hi > ~/vm.txt; ls -l ~/vm.txt"}',
    '{"op":"read_file","path":"~/vm.txt"}',
    '{"op":"list_dir","path":"/home/orbit"}',
    '{"op":"write_file","path":"/etc/evil","data_b64":"eA=="}',
    '{"op":"sysinfo"}',
    '{"op":"exec","cmd":"seq 1 30000 | wc -l; seq 1 30000 | sha256sum"}',
    '{"op":"exec","cmd":"seq 1 30000","timeout_s":20}',
    '{"op":"ui.windows"}',
    '{"op":"browser.read"}'
)) {
    $r = Ctl $req
    $short = if ($r.Length -gt 600) { $r.Substring(0, 600) + '...(' + $r.Length + ' chars)' } else { $r }
    "REQ $req`n  -> $short"
}
# The web proxy, end to end: guest curl -> agent proxy -> Orbit link channel ->
# orbitvm -> a web server on the host's loopback (allowed only with the test flag).
$port = 47090
# The harness's site folder (test pages + a 5 MB random big.bin); made by
# tests/run-tests.sh. Its checksum is compared with what arrives in the guest.
$site = '/home/stormblazer/.cache/starx/agent-test/run/site'
$web = Start-Process -FilePath 'wsl' -ArgumentList @('-d', 'Ubuntu', '--', 'python3', '-m', 'http.server', "$port", '--bind', '127.0.0.1', '--directory', $site) -WindowStyle Hidden -PassThru
"host big.bin: $(wsl -d Ubuntu -- sha256sum $site/big.bin)"
Start-Sleep -Seconds 3
# --noproxy '': the exec environment says no_proxy=127.0.0.1 (right for real
# use); this test wants a loopback address to go through the proxy anyway.
$r = Ctl ('{"op":"exec","cmd":"curl -s -m 20 --noproxy '''' -x http://127.0.0.1:3128 http://127.0.0.1:' + $port + '/page2.html | head -5; echo; curl -s -m 20 --noproxy '''' -p -x http://127.0.0.1:3128 -o /dev/null -w %{http_code} http://127.0.0.1:' + $port + '/index.html; echo; curl -s -m 120 --noproxy '''' -x http://127.0.0.1:3128 -o /tmp/big http://127.0.0.1:' + $port + '/big.bin -w ''%{size_download} bytes in %{time_total} s\n''; sha256sum /tmp/big","timeout_s":150}')
"PROXY -> $r"
$r = Ctl '{"op":"exec","cmd":"curl -s -m 20 -x http://127.0.0.1:3128 -o /dev/null -w %{http_code} http://192.168.1.1/"}'
"PROXY private address -> $r"
Stop-Process -Id $web.Id -ErrorAction SilentlyContinue
wsl -d Ubuntu -- pkill -f "http.server $port"
$r = Ctl '{"op":"power.shutdown"}'
"SHUTDOWN -> $r"
$null = $p.WaitForExit(30000)
if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force; "orbitvm did not exit; stopped" }
"orbitvm exit code: $($p.ExitCode)"
Get-Content $out | Select-String -Pattern 'starx-agent' | Select-Object -Last 15 | ForEach-Object { $_.Line }
Get-Content $err | Select-String -Pattern 'proxy opened' | ForEach-Object { "orbitvm says: " + $_.Line.Trim() }
wsl -d Ubuntu -- rm -f "$wslRun/agent-test-$stamp.img"
