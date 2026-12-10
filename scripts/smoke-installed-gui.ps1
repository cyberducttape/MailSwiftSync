# Launch the installed MailSwiftSync on Windows through its Start menu
# shortcut, wait for its main window, close it through the window (as a person
# would) and require a clean exit. State and settings go to a private
# temporary directory so the smoke never touches a real workspace.
param(
    [Parameter(Mandatory = $true)][string]$Executable,
    [string]$Shortcut = (Join-Path ([Environment]::GetFolderPath('Programs')) 'MailSwiftSync.lnk'),
    [int]$WindowTimeoutSeconds = 60
)
$ErrorActionPreference = 'Stop'

if (-not (Test-Path $Executable)) { throw "installed executable is missing: $Executable" }
if (-not (Test-Path $Shortcut)) { throw "Start menu shortcut is missing: $Shortcut" }

$link = (New-Object -ComObject WScript.Shell).CreateShortcut($Shortcut)
$target = [IO.Path]::GetFullPath($link.TargetPath)
if ($target -ne [IO.Path]::GetFullPath($Executable)) {
    throw "Start menu shortcut points to '$target', expected '$Executable'"
}
Write-Host "Shortcut $Shortcut -> $target"

$root = Join-Path $env:RUNNER_TEMP ('mailswiftsync-gui-smoke-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $root | Out-Null
$env:MAILSWIFTSYNC_STATE_PATH = Join-Path $root 'smoke.db'
$env:APPDATA = Join-Path $root 'roaming'
$env:LOCALAPPDATA = Join-Path $root 'local'
New-Item -ItemType Directory -Path $env:APPDATA, $env:LOCALAPPDATA | Out-Null

$before = @(Get-Process -Name mailswiftsync -ErrorAction SilentlyContinue | ForEach-Object Id)
# Open the shortcut the way Explorer does, so its target, working directory
# and window style are what a person clicking it gets.
Start-Process -FilePath $Shortcut

$process = $null
$deadline = (Get-Date).AddSeconds($WindowTimeoutSeconds)
while ((Get-Date) -lt $deadline) {
    $process = Get-Process -Name mailswiftsync -ErrorAction SilentlyContinue |
        Where-Object { $before -notcontains $_.Id } | Select-Object -First 1
    if ($process) {
        # Open the process handle now: a process found with Get-Process
        # reports no ExitCode unless its handle was held before it exited.
        $null = $process.Handle
        $process.Refresh()
        if ($process.HasExited) { throw "MailSwiftSync exited with code $($process.ExitCode) before its first window appeared" }
        if ($process.MainWindowHandle -ne [IntPtr]::Zero -and $process.MainWindowTitle -like '*MailSwiftSync*') { break }
    }
    Start-Sleep -Seconds 1
}
if (-not $process -or $process.MainWindowHandle -eq [IntPtr]::Zero) {
    if ($process) { Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue }
    throw "MailSwiftSync did not show its first window within $WindowTimeoutSeconds seconds"
}
Write-Host "Native first-run window opened: $($process.MainWindowTitle)"

# WM_CLOSE through the main window, the same request as clicking its close button.
if (-not $process.CloseMainWindow()) { throw 'could not send a close request to the main window' }
if (-not $process.WaitForExit(30000)) {
    Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
    throw 'MailSwiftSync did not exit within 30 seconds after its window was closed'
}
if ($process.ExitCode -ne 0) { throw "MailSwiftSync exited with code $($process.ExitCode) after its window was closed" }
Write-Host 'MailSwiftSync closed cleanly.'
Remove-Item -Recurse -Force $root -ErrorAction SilentlyContinue
