# starx-publish-update.ps1 -- sign an update and hand it to a running Starx machine, which puts it in place without
# restarting or pausing anything.
#
#   starx-publish-update.ps1 -Stage C:\path\to\stage -Name shell-fix -Machine starx-win [-Note "..."] [-NoPush] [-WaitSeconds 120]
#   starx-publish-update.ps1 -Bundle C:\...\shell-fix-v3.starxup -Machine starx-win      (send one that was already signed)
#
# -Stage    a folder laid out like the machine's root: Stage\usr\bin\starx-shell becomes /usr/bin/starx-shell. Only
#           /usr, /opt, /etc/starx, /etc/xdg and /etc/fonts can be updated this way (the machine refuses anything else).
# -Name     letters, digits, . _ - ; the bundle is kept as <Name>-v<N>.starxup in OrbitPC\updates.
# -Machine  the orbitvm machine to send it to. No default, on purpose: this changes a running system.
# -NoPush   sign and keep the bundle, send nothing.
#
# The machine checks the signature against the public key in its own image, refuses anything older than what it has,
# copies each file in at idle priority and swaps it in with one atomic rename; programs that are running keep the version
# they started with, and the taskbar swaps over to its new version when nothing is open (see crates/starx-shell/src/keeper.rs).
# The kernel and the compositor's core wait for the machine's next restart. Nothing is restarted.
#
# The signing key lives in WSL (~/.starx-update/signing.key, mode 600); starx-update-pack.sh --init makes it once.
param(
    [string]$Stage,
    [string]$Name,
    [string]$Bundle,
    [Parameter(Mandatory = $true)][string]$Machine,
    [string]$Note = '',
    [switch]$NoPush,
    [int]$WaitSeconds = 120,
    [string]$Distro = 'Ubuntu',
    [string]$Runner = 'C:\Users\Stormblazer\Documents\Projects\OrbitPC\out\orbitvm.dll'
)
$ErrorActionPreference = 'Stop'

if (-not $Bundle) {
    if (-not $Stage -or -not $Name) { throw 'give -Stage and -Name (to sign a new bundle) or -Bundle (to send one already signed)' }
    $stageWsl = (& wsl.exe -d $Distro -- wslpath -a ((Resolve-Path $Stage).Path -replace '\\', '/')).Trim()
    $packWsl = (& wsl.exe -d $Distro -- wslpath -a ((Join-Path $PSScriptRoot 'starx-update-pack.sh') -replace '\\', '/')).Trim()
    $lines = & wsl.exe -d $Distro -- bash $packWsl $stageWsl $Name $Note 2>&1 | ForEach-Object { "$_" }
    $lines | ForEach-Object { Write-Host "  $_" }
    $b = ($lines | Where-Object { $_ -like 'BUNDLE *' } | Select-Object -First 1)
    if (-not $b) { throw 'the bundle was not made (see above)' }
    $Bundle = (& wsl.exe -d $Distro -- wslpath -w $b.Substring(7)).Trim()
    Write-Host "signed: $Bundle"
}
if ($NoPush) { return }
if (-not (Test-Path $Bundle)) { throw "no such bundle: $Bundle" }

$dn = Join-Path $env:USERPROFILE '.dotnet\dotnet.exe'
function Ctl([string[]]$a, [int]$timeout = 40) { (& $dn $Runner ctl --name $Machine --timeout $timeout @a 2>&1 | Out-String) }
function Op([hashtable]$h, [int]$timeout = 40) {
    $f = Join-Path $env:TEMP ('publish-op-' + [guid]::NewGuid().ToString('N') + '.json')
    [IO.File]::WriteAllText($f, ($h | ConvertTo-Json -Compress -Depth 6), (New-Object Text.UTF8Encoding($false)))
    try { $o = Ctl @("@$f") $timeout; try { $o | ConvertFrom-Json } catch { [pscustomobject]@{ ok = $false; error = "unparsable reply: $o" } } } finally { Remove-Item $f -ErrorAction SilentlyContinue }
}
function Sh([string]$script, [int]$timeout = 28) {
    $b64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes(($script -replace "`r`n", "`n")))
    Op @{ op = 'exec'; cmd = "echo $b64 | base64 -d | sh"; timeout_s = $timeout } ($timeout + 20)
}

if ((Ctl @('status') 10) -notmatch '"connected":\s*true') {
    throw "the machine '$Machine' is not up (its agent is not answering); the bundle is kept at $Bundle and can be sent later with -Bundle"
}
$file = [IO.Path]::GetFileName($Bundle)
if ($file -notmatch '^[A-Za-z0-9._-]+\.starxup$') { throw "odd bundle file name: $file" }

# gzip, then the agent's write_file (no network, no share). Written under a name the machine ignores, expanded under another it
# ignores, and renamed last, so it never sees a half-sent bundle.
$bytes = [IO.File]::ReadAllBytes($Bundle)
$ms = New-Object IO.MemoryStream
$gz = New-Object IO.Compression.GZipStream($ms, [IO.Compression.CompressionLevel]::Optimal)
$gz.Write($bytes, 0, $bytes.Length); $gz.Close()
$dir = '.local/state/starx-update/incoming'
$logBefore = [int](($(Sh 'wc -l < /var/log/starx-update.log 2>/dev/null || echo 0').stdout).Trim())
$w = Op @{ op = 'write_file'; path = "~/$dir/$file.gz"; data_b64 = [Convert]::ToBase64String($ms.ToArray()) } 180
if (-not $w.ok) { throw "the machine did not take the file: $($w | ConvertTo-Json -Compress)" }
$r = Sh ('cd "$HOME/' + $dir + '" && gunzip -c "' + $file + '.gz" > "' + $file + '.part" && mv "' + $file + '.part" "' + $file + '" && rm -f "' + $file + '.gz" && echo sent')
if ($r.stdout -notmatch 'sent') { throw "the machine could not unpack it: $($r.stdout) $($r.stderr)" }
Write-Host "sent $file ($($bytes.Length) bytes) to $Machine; waiting for it to be applied..."

$deadline = (Get-Date).AddSeconds($WaitSeconds)
$verdict = $null; $shown = @()
while ((Get-Date) -lt $deadline) {
    Start-Sleep -Seconds 2
    $log = (Sh ('tail -n +' + ($logBefore + 1) + ' /var/log/starx-update.log 2>/dev/null')).stdout
    $shown = @($log -split "`n" | Where-Object { $_.Trim() })
    $verdict = $shown | Where-Object { $_ -match [regex]::Escape($file) -and $_ -match 'applied version|refused' } | Select-Object -Last 1
    if ($verdict) { break }
}
$shown | ForEach-Object { Write-Host "  [machine] $_" }
if ($verdict -match 'applied version') { Write-Host 'applied.' }
elseif ($verdict -match 'refused') { throw "the machine refused the bundle: $verdict" }
else { Write-Host "no answer from the machine's updater within $WaitSeconds s (is it running with starx.update=1?)" }
