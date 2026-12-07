<#
Native Windows viewer clipboard policy on a real desktop (Windows test VM 220).

Run inside the signed-in user's session (an Interactive scheduled task), never over the guest
agent's session 0. The viewer connects to scripts/fixtures/rfb-clipboard-server.py, which sends
"ITDA-SRV-<n>" every 3 s; afterwards run `rfb-clipboard-server.py verify <log>` for the other
direction. Uses an isolated data folder and the test bridge, so the real profile is untouched.
Windows' clipboard is changed during the run.

  powershell -File windows-vm-clipboard-check.ps1 -Exe C:\itda-test\itda.exe -Server 192.168.32.100:5999 -Out C:\itda-test\clip.json
#>
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$Server,
    [Parameter(Mandatory)][string]$Out,
    [int]$Port = 18782
)
$ErrorActionPreference = 'Stop'
Add-Type @"
using System; using System.Runtime.InteropServices;
public static class ItdaClipW {
 [DllImport("user32.dll")] public static extern IntPtr FindWindowEx(IntPtr parent, IntPtr after, string c, string t);
 [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
 [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
 [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
 [DllImport("user32.dll")] public static extern void keybd_event(byte k, byte s, uint f, UIntPtr e);
 [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int c);
}
"@
$WM_SYSCOMMAND = 0x112; $M_VIEWONLY = 0x150; $M_CLIP = 0x190   # src/ui.rs
$checks = [System.Collections.Generic.List[object]]::new()
function Check($name, $pass, $detail) { $checks.Add([ordered]@{ check = $name; result = $(if ($pass) { 'PASS' } else { 'FAIL' }); detail = $detail }) }
function Front($h) {
    # A tap of Alt lifts the foreground lock so the viewer can come forward.
    [ItdaClipW]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [ItdaClipW]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
    [ItdaClipW]::ShowWindow($h, 9) | Out-Null; [ItdaClipW]::SetForegroundWindow($h) | Out-Null
    Start-Sleep -Milliseconds 400
    if ([ItdaClipW]::GetForegroundWindow() -ne $h) { throw 'viewer could not come to the front' }
}
# The viewer may hold the clipboard for a moment while it writes the server's text.
function Retry($op) {
    for ($i = 0; ; $i++) { try { return & $op } catch [Runtime.InteropServices.ExternalException] { if ($i -ge 25) { throw }; Start-Sleep -Milliseconds 200 } }
}
function SetClip($t) { Retry { Set-Clipboard $t } }
# The viewer window of this run's own Itda (its --session child), never another Itda's.
function Viewer($parent) {
    $kids = @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$($parent.Id) AND Name='itda.exe'" | ForEach-Object { [uint32]$_.ProcessId })
    $w = [IntPtr]::Zero
    # [NullString]: a plain $null would reach the API as "" and match nothing.
    while (($w = [ItdaClipW]::FindWindowEx([IntPtr]::Zero, $w, 'itda_session', [NullString]::Value)) -ne [IntPtr]::Zero) {
        $owner = [uint32]0; [ItdaClipW]::GetWindowThreadProcessId($w, [ref]$owner) | Out-Null
        if ($kids -contains $owner) { return $w }
    }
    [IntPtr]::Zero
}
function GetClip { Retry { Get-Clipboard } }
function Menu($h, $id) { [ItdaClipW]::PostMessage($h, $WM_SYSCOMMAND, [IntPtr]$id, [IntPtr]::Zero) | Out-Null; Start-Sleep 1 }

$data = Join-Path ([IO.Path]::GetTempPath()) "itda-clip-$PID"
$p = $null
try {
    New-Item -ItemType Directory -Force "$data\Itda" | Out-Null
    # Windows PowerShell 5.1: -InputObject keeps the one-host array, and the file is written without a BOM (serde_json rejects one).
    $hosts = ConvertTo-Json -Depth 4 -InputObject @(@{ id = 'cliptest'; name = 'Itda clipboard test'; host = $Server; kind = ''; os = 'linux'; opts = @{ clipboard = $true; reconnect = $false } })
    [IO.File]::WriteAllText("$data\Itda\hosts.json", $hosts, [Text.UTF8Encoding]::new($false))
    # A viewer offers what is already on the clipboard when it connects: start from a neutral value
    # so text left by an earlier run can't be mistaken for a leak.
    SetClip 'seed'
    $env:ITDA_DATA_DIR = $data; $env:ITDA_TEST_HTTP = "$Port"
    $p = Start-Process $Exe -PassThru
    $u = "http://127.0.0.1:$Port"
    for ($i = 0; $i -lt 30; $i++) { try { Invoke-WebRequest "$u/" -UseBasicParsing -TimeoutSec 2 | Out-Null; break } catch { Start-Sleep 1 } }
    foreach ($m in @{ cmd = 'ready' }, @{ cmd = 'connect'; id = 'cliptest'; password = 'unused' }) {
        Invoke-WebRequest "$u/ipc?client=clipcheck" -Method Post -Body ($m | ConvertTo-Json -Compress) -UseBasicParsing | Out-Null
    }
    $h = [IntPtr]::Zero
    for ($i = 0; $i -lt 30 -and $h -eq [IntPtr]::Zero; $i++) { Start-Sleep 1; $h = Viewer $p }
    if ($h -eq [IntPtr]::Zero) { throw 'no viewer window' }
    Start-Sleep 2; Front $h; Start-Sleep 7
    $c = GetClip; Check 'sharing on: server text reaches Windows' ($c -like 'ITDA-SRV-*') $c
    SetClip 'ITDA-VM-ON'; Start-Sleep 3

    Menu $h $M_CLIP; Front $h
    SetClip 'ITDA-VM-OFF'; Start-Sleep 8
    $c = GetClip; Check 'sharing off: server text stays out' ($c -eq 'ITDA-VM-OFF') $c

    Menu $h $M_CLIP; Front $h; Start-Sleep 7
    $c = GetClip; Check 'sharing back on: server text reaches Windows again' ($c -like 'ITDA-SRV-*') $c
    SetClip 'ITDA-VM-ON2'; Start-Sleep 3

    Menu $h $M_VIEWONLY; Front $h
    SetClip 'ITDA-VM-VIEWONLY'; Start-Sleep 8
    $c = GetClip; Check 'View Only: server text stays out' ($c -eq 'ITDA-VM-VIEWONLY') $c

    # Leaving View Only must bring it back: proves the connection was alive throughout.
    Menu $h $M_VIEWONLY; Front $h; Start-Sleep 7
    $c = GetClip; Check 'View Only off: server text reaches Windows again' ($c -like 'ITDA-SRV-*') $c
} catch {
    Check 'run' $false "$($_.Exception.GetType().Name): $_ at $($_.ScriptStackTrace -replace '\s+', ' ')"
} finally {
    if ($p) {
        Get-CimInstance Win32_Process -Filter "Name='itda.exe'" | Where-Object { $_.ProcessId -eq $p.Id -or $_.ParentProcessId -eq $p.Id } |
            ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    }
    for ($i = 0; $i -lt 10 -and (Test-Path $data); $i++) { Start-Sleep 1; Remove-Item -Recurse -Force $data -ErrorAction SilentlyContinue }
}
[ordered]@{ exe_sha256 = "$((Get-FileHash $Exe -ErrorAction SilentlyContinue).Hash)".ToLower(); version = (Get-Item $Exe -ErrorAction SilentlyContinue).VersionInfo.ProductVersion; session = (Get-Process -Id $PID).SessionId; checks = $checks } |
    ConvertTo-Json -Depth 4 | ForEach-Object { [IO.File]::WriteAllText($Out, $_, [Text.UTF8Encoding]::new($false)) }
if ($checks | Where-Object result -ne 'PASS') { exit 1 }
