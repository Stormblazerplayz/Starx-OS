<#
  Kill the desktop N times (one boot each) and check, from a screenshot 18 s later, whether the
  desktop came back on screen or the machine was left showing the text console.

    powershell -File lite\test\crash-loop.ps1 -Runs 4 [-Tag a]

  The verdict reads two pixels: the bar's middle and the top-left corner. The text console is
  black at both; the desktop is not black at the bar.
#>
param([int]$Runs = 4, [string]$Tag = "a", [string]$Data = "C:\Users\Stormblazer\Documents\Projects\OrbitPC\run\guest-image\disks\m2-data.img")
Add-Type -AssemblyName System.Drawing
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$run = "C:\Users\Stormblazer\Documents\Projects\OrbitPC\run\guest-image"
$results = @()
for ($i = 1; $i -le $Runs; $i++) {
    $name = "cl$Tag$i"
    $job = Start-Job -ScriptBlock {
        param($here, $name, $Data)
        & "$here\boot.ps1" -Name $name -System C:\Users\Stormblazer\Documents\Projects\OrbitPC\guest\lite\starx-lite.sqfs -Data $Data `
            -Script "$here\crash-once.script" -Timeout 120 `
            -Cmdline "console=ttyS0,115200 acpi=off nolapic noapic pci=conf1 no_timer_check quiet loglevel=4 starx.lite=1 starx.data=/dev/vdb starx.shell=1 starx.desktops=Ace,Nova,Pebble,Lumen"
    } -ArgumentList $here, $name, $Data
    & "$here\shot-during.ps1" -Name $name -At 55 | Out-Null
    $png = Join-Path $run "$name\shot-55.png"
    $verdict = "no screenshot"
    if (Test-Path $png) {
        $bmp = [System.Drawing.Bitmap]::FromFile($png)
        $bar = $bmp.GetPixel(640, 784); $corner = $bmp.GetPixel(2, 790)
        $bmp.Dispose()
        $black = ($bar.R + $bar.G + $bar.B) -lt 12
        $verdict = if ($black) { "TEXT CONSOLE (desktop not on screen)" } else { "desktop on screen" }
    }
    Wait-Job $job -Timeout 200 | Out-Null; Remove-Job $job -Force
    $line = "run $i ($name): $verdict"
    $line
    $results += $line
}
$results | Set-Content (Join-Path $run "crash-loop-$Tag.txt")
