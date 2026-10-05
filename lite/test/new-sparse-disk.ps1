<#
  Make an all-zero sparse disk image for testing Starx Lite's data disk, the same way orbitvm
  makes the real one (FSCTL_SET_SPARSE, then set the length): it costs only what the guest writes.

    powershell -File lite\test\new-sparse-disk.ps1 -Path C:\...\data.img -GB 60

  Refuses to touch a file that already exists.
#>
param([Parameter(Mandatory = $true)][string]$Path, [int]$GB = 60)
$ErrorActionPreference = "Stop"
if (Test-Path $Path) { throw "$Path already exists; not touching it" }
Add-Type -Namespace StarxLite -Name Sparse -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true)]
public static extern bool DeviceIoControl(Microsoft.Win32.SafeHandles.SafeFileHandle h, uint code,
    System.IntPtr inBuf, uint inLen, System.IntPtr outBuf, uint outLen, out uint ret, System.IntPtr ov);
'@
$fs = [System.IO.File]::Open($Path, [System.IO.FileMode]::CreateNew, [System.IO.FileAccess]::ReadWrite)
try {
    $ret = 0
    if (-not [StarxLite.Sparse]::DeviceIoControl($fs.SafeFileHandle, 0x000900C4, [IntPtr]::Zero, 0, [IntPtr]::Zero, 0, [ref]$ret, [IntPtr]::Zero)) {
        throw "could not make $Path sparse"
    }
    $fs.SetLength([long]$GB * 1GB)
} finally { $fs.Close() }
"$Path : $GB GB sparse"
