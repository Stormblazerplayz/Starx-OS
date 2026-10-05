<#
  Take screenshots of a running test VM through orbitvm's control pipe.

    powershell -File lite\test\shot-during.ps1 -Name m4 -At 60,90 [-Out dir]

  -Name is the boot.ps1 test name (the machine is "gi-<Name>"); -At is seconds after this
  script starts. PNGs land in OrbitPC\run\guest-image\<Name>\shot-<s>.png.
#>
param([Parameter(Mandatory = $true)][string]$Name, [int[]]$At = @(60), [string]$Out = "")
$run = "C:\Users\Stormblazer\Documents\Projects\OrbitPC\run\guest-image"
if (-not $Out) { $Out = Join-Path $run $Name }
New-Item -ItemType Directory -Force $Out | Out-Null
$t0 = Get-Date
foreach ($s in ($At | Sort-Object)) {
    $wait = $s - ((Get-Date) - $t0).TotalSeconds
    if ($wait -gt 0) { [System.Threading.Thread]::Sleep([int]($wait * 1000)) }
    $png = Join-Path $Out "shot-$s.png"
    $p = Start-Process -FilePath "$env:USERPROFILE\.dotnet\dotnet.exe" -ArgumentList @("orbitvm.dll", "ctl", "--name", "gi-$Name", "shot", ('"' + $png + '"')) `
        -WorkingDirectory $run -WindowStyle Hidden -RedirectStandardOutput "$Out\ctl-$s.txt" -RedirectStandardError "$Out\ctl-$s.err" -PassThru
    $null = $p.WaitForExit(30000)
    "shot at ${s}s -> $png ($(if (Test-Path $png) { (Get-Item $png).Length } else { 'missing' }))"
}
