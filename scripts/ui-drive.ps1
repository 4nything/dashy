# Drive the Slint build for visual checks: launches it, runs steps, saves window-only screenshots (PrintWindow, never the desktop).
# -Steps "step;step;...". Steps: "click x y", "rclick x y", "type text", "shot name", "wait ms". Coordinates are relative to the window's top-left.
param([string]$Steps, [string]$OutDir = "$env:TEMP\dashy-shots", [switch]$NoKill)
Add-Type -AssemblyName System.Drawing, System.Windows.Forms
Add-Type @"
using System; using System.Runtime.InteropServices;
public class Drv {
 [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
 [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint f);
 [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
 [DllImport("user32.dll")] public static extern bool SetCursorPos(int x,int y);
 [DllImport("user32.dll")] public static extern void mouse_event(uint f,int x,int y,uint d,int e);
 [StructLayout(LayoutKind.Sequential)] public struct RECT {public int L,T,R,B;}
}
"@
New-Item -ItemType Directory -Force $OutDir | Out-Null
$exe = Join-Path $PSScriptRoot "..\target\debug\dashy-slint.exe"
$env:RUST_BACKTRACE = 1
$env:DASHY_CONFIG = "$env:TEMP\dashy-test-config.json"
Copy-Item (Join-Path $PSScriptRoot "test-config.json") $env:DASHY_CONFIG -Force
$err = "$env:TEMP\dashy-drive-err.txt"
$p = Start-Process $exe -PassThru -RedirectStandardError $err
Start-Sleep 3.5; $p.Refresh()
$r = New-Object Drv+RECT; [Drv]::GetWindowRect($p.MainWindowHandle, [ref]$r) | Out-Null
[Drv]::SetForegroundWindow($p.MainWindowHandle) | Out-Null; Start-Sleep -m 600
foreach ($s in ($Steps -split ";")) {
  if ($p.HasExited) { Write-Host "CRASHED before step: $s"; break }
  $a = $s -split ' ', 4
  switch ($a[0]) {
    "click"  { [Drv]::SetCursorPos($r.L + [int]$a[1], $r.T + [int]$a[2]) | Out-Null; Start-Sleep -m 250; [Drv]::mouse_event(2,0,0,0,0); [Drv]::mouse_event(4,0,0,0,0); Start-Sleep -m 700 }
    "rclick" { [Drv]::SetCursorPos($r.L + [int]$a[1], $r.T + [int]$a[2]) | Out-Null; Start-Sleep -m 250; [Drv]::mouse_event(8,0,0,0,0); [Drv]::mouse_event(16,0,0,0,0); Start-Sleep -m 700 }
    "type"   { [System.Windows.Forms.SendKeys]::SendWait($s.Substring(5)); Start-Sleep -m 700 }
    "wait"   { Start-Sleep -m ([int]$a[1]) }
    "shot"   {
      $bmp = New-Object System.Drawing.Bitmap ($r.R-$r.L), ($r.B-$r.T); $g = [System.Drawing.Graphics]::FromImage($bmp); $dc = $g.GetHdc()
      [Drv]::PrintWindow($p.MainWindowHandle, $dc, 2) | Out-Null; $g.ReleaseHdc($dc); $bmp.Save("$OutDir\$($a[1]).png"); Write-Host "saved $OutDir\$($a[1]).png"
    }
  }
}
$dead = $p.HasExited
Write-Host "alive=$(-not $dead)"
if (-not $p.HasExited -and -not $NoKill) { Stop-Process $p.Id }
Get-Content $err | Select-Object -First 15
if ($dead) { exit 1 }
