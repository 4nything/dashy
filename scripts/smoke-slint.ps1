# Smoke test for the Slint build (uses scripts/test-config.json, never the real config).
# Exercises: start/split, clicks and right-clicks on panes, row menus, every dialog, group view, start/stop all.
# Run: powershell -File scripts/smoke-slint.ps1   (needs a built target\debug\dashy-slint.exe)
$steps = @(
  "click 842 57", "wait 2000",            # Start pinger
  "click 1113 57", "wait 500",            # Split
  "click 500 400", "rclick 500 400", "click 600 300",   # focus pane, pane menu, dismiss
  "type echo hi{ENTER}", "wait 500",
  "click 1000 400", "rclick 1000 400", "click 600 100", # second pane + its menu
  "rclick 80 243", "click 130 262",       # row menu -> first item
  "type {ESC}",                           # close whatever dialog opened
  "click 244 56", "type {ESC}",           # New group dialog
  "click 244 182", "type {ESC}",          # New app dialog
  "click 80 88", "wait 800",              # group view
  "click 1090 57", "wait 2500",           # Start all
  "click 1160 57", "wait 2000",           # Stop all
  "click 80 243", "wait 500"              # back to a service
) -join ";"
& "$PSScriptRoot\ui-drive.ps1" -Steps $steps
if ($LASTEXITCODE) { Write-Host "SMOKE FAILED"; exit 1 } else { Write-Host "smoke OK" }
