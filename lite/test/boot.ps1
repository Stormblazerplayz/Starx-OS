<#
  Boot Starx Lite in orbitvm, hidden, and keep everything it said.

    powershell -File lite\test\boot.ps1 -Name t1 [-Cmdline "..."] [-Script file] [-Timeout 120]
                                        [-System path.sqfs] [-Data path.img] [-Shot end.png] [-Fresh]

  orbitvm is copied from OrbitPC\out to OrbitPC\run\guest-image first (with -Fresh, or when
  missing), because the main session rebuilds out\ while this runs. Serial output lands in
  OrbitPC\run\guest-image\<Name>\out.txt, VM diagnostics in err.txt.

  Exit code of this script = orbitvm's exit code (the byte the guest wrote to port 0xF4 on a
  clean power-off), or 124 on timeout.
#>
param(
    [Parameter(Mandatory = $true)][string]$Name,
    [string]$Cmdline = "console=ttyS0,115200 acpi=off nolapic noapic pci=conf1 no_timer_check loglevel=4 starx.lite=1 starx.data=/dev/vdb",
    [string]$Kernel = "C:\Users\Stormblazer\Documents\Projects\OrbitPC\guest\lite\vmlinuz",
    [string]$Initrd = "C:\Users\Stormblazer\Documents\Projects\OrbitPC\guest\lite\initrd.img",
    [string]$System = "",
    [string]$Data = "",
    [string]$Script = "",
    [string]$Shot = "",
    [string]$Screen = "",
    [int]$Ram = 1024,
    [int]$Timeout = 120,
    [string[]]$Extra = @(),
    [switch]$Fresh
)
$ErrorActionPreference = "Stop"
$run = "C:\Users\Stormblazer\Documents\Projects\OrbitPC\run\guest-image"
if ($Fresh -or -not (Test-Path "$run\orbitvm.dll")) {
    New-Item -ItemType Directory -Force $run | Out-Null
    Copy-Item C:\Users\Stormblazer\Documents\Projects\OrbitPC\out\* $run -Recurse -Force
}
$dir = Join-Path $run $Name
New-Item -ItemType Directory -Force $dir | Out-Null

function Q([string]$s) { '"' + $s + '"' }
$a = @("orbitvm.dll", "boot", "--name", "gi-$Name", "--kernel", (Q $Kernel), "--initrd", (Q $Initrd),
       "--cmdline", (Q $Cmdline), "--ram", "$Ram", "--timeout", "$Timeout")
if ($System) { $a += @("--cdrom", (Q $System)) }
if ($Data) { $a += @("--disk", (Q $Data)) }
if ($Script) { $a += @("--script", (Q $Script)) }
if ($Shot) { $a += @("--shot", (Q $Shot)) }
if ($Screen) { $a += @("--screen", $Screen) }
if ($Extra) { $a += $Extra }

$p = Start-Process -FilePath "$env:USERPROFILE\.dotnet\dotnet.exe" -ArgumentList $a -WorkingDirectory $run `
    -WindowStyle Hidden -RedirectStandardOutput "$dir\out.txt" -RedirectStandardError "$dir\err.txt" -PassThru
# Touching the handle now is what makes ExitCode readable after the process is gone.
$null = $p.Handle
$done = $p.WaitForExit(($Timeout + 30) * 1000)
if (-not $done) { try { $p.Kill() } catch {} ; "TIMEOUT (killed)"; exit 124 }
$p.WaitForExit()
"orbitvm exit code: $($p.ExitCode)"
exit $p.ExitCode
