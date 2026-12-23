# Runs the self-test build on the signed-in user's desktop and prints its result.
# It can be started over SSH: a GUI program needs the desktop session, so a one-off scheduled
# task starts it there and is removed afterwards. Only for throwaway servers on this machine
# (or tunnelled to it); the user name is always "tester".
# -Hold: see src/app/selftest.rs. With it, a picture of the program's own window is saved to <Work>\<Hold>.png
param([string]$Exe, [int]$Port, [string]$PasswordFile, [string]$Fingerprint, [string]$Hold = '',
      [string]$Work = 'C:\ssh-tool-build\selftest', [int]$Seconds = 80, [switch]$OnDesktop)
$log = "$Work\out-$Hold.txt"

if ($OnDesktop) {
    $data = "$Work\data-$PID"; New-Item -ItemType Directory -Force $data | Out-Null
    $env:SSH_TOOL_DATA_DIR = $data; $env:SSH_TOOL_SELFTEST = $Port; $env:SSH_TOOL_SELFTEST_PW = $PasswordFile
    $env:SSH_TOOL_SELFTEST_FP = $Fingerprint; $env:SSH_TOOL_SELFTEST_HOLD = $Hold
    $app = Start-Process $Exe -PassThru -RedirectStandardOutput $log -RedirectStandardError "$log.err"
    $null = $app.Handle
    $until = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $until -and -not $app.HasExited -and -not (Select-String -Quiet '^RESULT' $log)) { Start-Sleep -Milliseconds 300 }
    if ($Hold -and -not $app.HasExited) {
        Start-Sleep -Seconds $(if ($Hold -eq 'idle') { 12 } else { 3 })
        $app.Refresh()
        $private = (Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -Filter "IDProcess=$($app.Id)").WorkingSetPrivate
        Add-Type -AssemblyName System.Drawing
        Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices;
public static class Win {
    [StructLayout(LayoutKind.Sequential)] public struct Rect { public int L, T, R, B; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr w, out Rect r);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr w, IntPtr dc, uint flags);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
}
'@
        [void][Win]::SetProcessDPIAware()
        $r = New-Object Win+Rect; [void][Win]::GetWindowRect($app.MainWindowHandle, [ref]$r)
        $picture = New-Object Drawing.Bitmap ($r.R - $r.L), ($r.B - $r.T)
        $g = [Drawing.Graphics]::FromImage($picture); $dc = $g.GetHdc()
        [void][Win]::PrintWindow($app.MainWindowHandle, $dc, 2); $g.ReleaseHdc($dc)
        $picture.Save("$Work\$Hold.png")
        Add-Content "$log.mem" "MEMORY task-manager $([math]::Round($private/1MB,1)) MB, private bytes $([math]::Round($app.PrivateMemorySize64/1MB,1)) MB, working set $([math]::Round($app.WorkingSet64/1MB,1)) MB"
    }
    if ($app.HasExited) { Add-Content "$log.mem" "EXITED code $($app.ExitCode)" } else { $app.Kill(); $app.WaitForExit() }
    Remove-Item $data -Recurse -Force
    Set-Content "$log.done" ok
    exit
}

New-Item -ItemType Directory -Force $Work | Out-Null
Remove-Item "$log*" -Force -ErrorAction SilentlyContinue
$name = "ssh-tool-selftest-$PID"
$arguments = "-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File `"$PSCommandPath`" -OnDesktop -Exe `"$Exe`" -Port $Port -PasswordFile `"$PasswordFile`" -Fingerprint $Fingerprint -Work `"$Work`" -Seconds $Seconds"
if ($Hold) { $arguments += " -Hold $Hold" }
$me = [Security.Principal.WindowsIdentity]::GetCurrent().Name
Register-ScheduledTask -TaskName $name -Action (New-ScheduledTaskAction -Execute powershell.exe -Argument $arguments) `
    -Principal (New-ScheduledTaskPrincipal -UserId $me -LogonType Interactive -RunLevel Limited) | Out-Null
try {
    Start-ScheduledTask -TaskName $name
    $until = (Get-Date).AddSeconds($Seconds + 30)
    while ((Get-Date) -lt $until -and -not (Test-Path "$log.done")) { Start-Sleep -Milliseconds 500 }
    if (-not (Test-Path "$log.done")) { 'TIMEOUT: nothing came back from the desktop session' }
    foreach ($f in $log, "$log.mem", "$log.err") { if (Test-Path $f) { Get-Content $f -Encoding UTF8 } }
} finally {
    Unregister-ScheduledTask -TaskName $name -Confirm:$false
}
