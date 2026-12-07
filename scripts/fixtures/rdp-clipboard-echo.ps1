# The Windows side of the RDP bridge's clipboard test (src/rdp.rs, bridge_clipboard).
# Run it in the signed-in session the bridge connects to (an Interactive scheduled task):
# each time the clipboard changes to "ITDA-TO-PC <rest>" (the same text again included, after
# its answer), it copies "PC-TO-ITDA <rest>" and logs both.
#   powershell -NoProfile -ExecutionPolicy Bypass -File rdp-clipboard-echo.ps1 -Out C:\itda-clip\echo.log
param([Parameter(Mandatory)][string]$Out, [int]$Seconds = 300)
$ErrorActionPreference = 'Stop'
$utf8 = [Text.UTF8Encoding]::new($false)
function Log($s) { [IO.File]::AppendAllText($Out, ((Get-Date).ToString('HH:mm:ss.fff') + ' ' + $s + "`n"), $utf8) }
function Retry($f) {
  # The clipboard may be held by another program for a moment.
  for ($i = 0; ; $i++) {
    try { return & $f } catch { if ($i -ge 25) { throw } ; Start-Sleep -Milliseconds 200 }
  }
}
Log "start session $((Get-Process -Id $PID).SessionId)"
$end = (Get-Date).AddSeconds($Seconds)
$last = $null
while ((Get-Date) -lt $end) {
  $t = Retry { Get-Clipboard -Raw }
  if ($t -ne $last -and $t -and $t.StartsWith('ITDA-TO-PC ')) {
    Log ('got ' + ($t -replace "`r`n", '\r\n' -replace "`n", '\n'))
    $reply = 'PC-TO-ITDA ' + $t.Substring(11)
    Retry { Set-Clipboard -Value $reply }
    Log 'answered'
    $t = $reply
  }
  $last = $t
  Start-Sleep -Milliseconds 300
}
Log 'end'
