# The Windows side of the RDP bridge's drive test (src/rdp.rs, bridge_drive). Run it in the
# signed-in session the bridge connects to (an Interactive scheduled task): once the shared
# folder shows up as \\tsclient\Itda, it reads to-pc.txt and answers in from-pc.txt, copies
# big.bin back as back.bin, makes and deletes a folder (made\) and keeps one (kept\k.txt), and
# writes the SHA-256 it read into hash.txt (last), logging each step.
#   powershell -NoProfile -ExecutionPolicy Bypass -File rdp-drive.ps1 -Out C:\itda-drv\drive.log
param([Parameter(Mandatory)][string]$Out, [int]$Seconds = 120)
$ErrorActionPreference = 'Stop'
$utf8 = [Text.UTF8Encoding]::new($false)
function Log($s) { [IO.File]::AppendAllText($Out, ((Get-Date).ToString('HH:mm:ss.fff') + ' ' + $s + "`n"), $utf8) }
Log "start session $((Get-Process -Id $PID).SessionId)"
$d = '\\tsclient\Itda'
$end = (Get-Date).AddSeconds($Seconds)
while ((Get-Date) -lt $end) {
  try {
    if (Test-Path "$d\to-pc.txt") {
      $t = [IO.File]::ReadAllText("$d\to-pc.txt", $utf8)
      Log "read $t"
      [IO.File]::WriteAllText("$d\from-pc.txt", ($t -replace 'ITDA-TO-PC', 'PC-TO-ITDA'), $utf8)
      $h = (Get-FileHash "$d\big.bin" -Algorithm SHA256).Hash.ToLower()
      Copy-Item "$d\big.bin" "$d\back.bin"
      # Folders: one made and deleted again (with its file), one kept.
      New-Item -ItemType Directory "$d\made" | Out-Null
      [IO.File]::WriteAllText("$d\made\inner.txt", 'x', $utf8)
      Remove-Item -Recurse -Force "$d\made"
      New-Item -ItemType Directory "$d\kept" | Out-Null
      [IO.File]::WriteAllText("$d\kept\k.txt", 'kept', $utf8)
      Log "folders made: $(Test-Path "$d\made") $(Test-Path "$d\kept\k.txt")"
      [IO.File]::WriteAllText("$d\hash.txt", $h, $utf8)
      Log "done $h"
      break
    }
  } catch { Log ('error ' + $_.Exception.Message) }
  Start-Sleep 1
}
Log 'end'
