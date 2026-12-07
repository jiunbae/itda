# The Windows side of the RDP bridge's sound test (src/rdp.rs, bridge_audio). Run it in the
# signed-in session the bridge connects to (an Interactive scheduled task): it writes a
# 440 Hz tone (48 kHz stereo 16-bit WAV) and plays it over and over, logging each play.
#   powershell -NoProfile -ExecutionPolicy Bypass -File rdp-tone.ps1 -Out C:\itda-snd\tone.log
param([Parameter(Mandatory)][string]$Out, [int]$Seconds = 120)
$ErrorActionPreference = 'Stop'
$utf8 = [Text.UTF8Encoding]::new($false)
function Log($s) { [IO.File]::AppendAllText($Out, ((Get-Date).ToString('HH:mm:ss.fff') + ' ' + $s + "`n"), $utf8) }
$rate = 48000; $n = $rate * 2
$ms = [IO.MemoryStream]::new(); $w = [IO.BinaryWriter]::new($ms)
$w.Write([Text.Encoding]::ASCII.GetBytes('RIFF')); $w.Write([int](36 + $n * 4)); $w.Write([Text.Encoding]::ASCII.GetBytes('WAVEfmt '))
$w.Write([int]16); $w.Write([int16]1); $w.Write([int16]2); $w.Write([int]$rate); $w.Write([int]($rate * 4)); $w.Write([int16]4); $w.Write([int16]16)
$w.Write([Text.Encoding]::ASCII.GetBytes('data')); $w.Write([int]($n * 4))
for ($i = 0; $i -lt $n; $i++) { $v = [int16]([Math]::Sin(2 * [Math]::PI * 440 * $i / $rate) * 12000); $w.Write($v); $w.Write($v) }
$w.Flush()
$wav = Join-Path (Split-Path $Out) 'tone.wav'
[IO.File]::WriteAllBytes($wav, $ms.ToArray())
Log "start session $((Get-Process -Id $PID).SessionId)"
$end = (Get-Date).AddSeconds($Seconds)
while ((Get-Date) -lt $end) {
  # A new player each time (a reused one returns at once after its first play); a play that
  # returns at once (no audio device yet) waits a little before the next.
  $t = [Diagnostics.Stopwatch]::StartNew()
  try { [Media.SoundPlayer]::new($wav).PlaySync() } catch { Log ('error ' + $_.Exception.Message) }
  if ($t.ElapsedMilliseconds -lt 1000) { Start-Sleep -Milliseconds 500 } else { Log "played $($t.ElapsedMilliseconds) ms" }
}
Log 'end'
