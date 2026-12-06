# Launches the Slint build, splits the pane, clicks/right-clicks every pane and
# types a command; fails if the process dies. Run: powershell -File scripts/smoke-slint.ps1
Add-Type @"
using System; using System.Runtime.InteropServices;
public class Smoke {
 [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
 [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
 [DllImport("user32.dll")] public static extern bool SetCursorPos(int x,int y);
 [DllImport("user32.dll")] public static extern void mouse_event(uint f,int x,int y,uint d,int e);
 [StructLayout(LayoutKind.Sequential)] public struct RECT {public int L,T,R,B;}
}
"@
Add-Type -AssemblyName System.Windows.Forms
$exe = Join-Path $PSScriptRoot "..\target\debug\dashy-slint.exe"
$env:RUST_BACKTRACE = 1
$err = "$env:TEMP\dashy-smoke.txt"
$p = Start-Process $exe -PassThru -RedirectStandardError $err
Start-Sleep 3; $p.Refresh()
$r = New-Object Smoke+RECT; [Smoke]::GetWindowRect($p.MainWindowHandle, [ref]$r) | Out-Null
[Smoke]::SetForegroundWindow($p.MainWindowHandle) | Out-Null; Start-Sleep 1
$w = $r.R - $r.L; $fail = $false
function Click($x, $y, $right) {
  [Smoke]::SetCursorPos($r.L + $x, $r.T + $y) | Out-Null; Start-Sleep -m 250
  if ($right) { [Smoke]::mouse_event(8,0,0,0,0); [Smoke]::mouse_event(16,0,0,0,0) } else { [Smoke]::mouse_event(2,0,0,0,0); [Smoke]::mouse_event(4,0,0,0,0) }
  Start-Sleep -m 800
  if ($p.HasExited) { Write-Host "CRASH after click ($x,$y,right=$right)"; $script:fail = $true }
}
Click ($w-60) 60 $false      # Split
Click 600 400 $false; Click ($w-200) 400 $false
Click ($w-200) 400 $true; Click 500 400 $true
[System.Windows.Forms.SendKeys]::SendWait("echo hola{ENTER}"); Start-Sleep 2
if ($p.HasExited) { $fail = $true }
if (-not $p.HasExited) { Stop-Process $p.Id }
Get-Content $err | Select-Object -First 15
if ($fail) { exit 1 } else { Write-Host "smoke OK" }
