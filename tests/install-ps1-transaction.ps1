$ErrorActionPreference = 'Stop'
$installer = Join-Path (Split-Path -Parent $PSScriptRoot) 'install.ps1'
$tokens = $null
$parseErrors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($installer, [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count -gt 0) { throw "install.ps1 parse failed: $($parseErrors[0].Message)" }
$wanted = @('Recover-InterruptedInstall', 'Install-VerifiedExecutable')
$definitions = $ast.FindAll({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $wanted -contains $node.Name }, $true)
foreach ($definition in $definitions) { . ([scriptblock]::Create($definition.Extent.Text)) }

$root = Join-Path ([IO.Path]::GetTempPath()) ("mailswiftsync-installer-test-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Force $root | Out-Null
try {
    function Test-ExecutableVersion([string]$Path) { return Test-Path -LiteralPath $Path -PathType Leaf }

    $case = Join-Path $root 'successful-swap'
    New-Item -ItemType Directory -Force $case | Out-Null
    $target = Join-Path $case 'mailswiftsync.exe'
    $source = Join-Path $case 'download.exe'
    Set-Content -LiteralPath $target -Value 'old version' -NoNewline
    Set-Content -LiteralPath $source -Value 'new version' -NoNewline
    Install-VerifiedExecutable $source $target
    if ((Get-Content -Raw -LiteralPath $target) -ne 'new version') { throw 'successful swap did not install the new binary' }
    if (Get-ChildItem -LiteralPath $case -Filter 'mailswiftsync.exe.backup.*') { throw 'successful swap left a backup' }

    $case = Join-Path $root 'locked-existing-file'
    New-Item -ItemType Directory -Force $case | Out-Null
    $target = Join-Path $case 'mailswiftsync.exe'
    $source = Join-Path $case 'download.exe'
    Set-Content -LiteralPath $target -Value 'old version' -NoNewline
    Set-Content -LiteralPath $source -Value 'new version' -NoNewline
    function Move-Item {
        param([string]$LiteralPath, [string]$Destination, [switch]$Force, [string]$ErrorAction)
        if ($LiteralPath -eq $script:target -and $Destination -like '*.backup.*') { throw 'injected locked executable' }
        Microsoft.PowerShell.Management\Move-Item -LiteralPath $LiteralPath -Destination $Destination -Force:$Force -ErrorAction Stop
    }
    try { Install-VerifiedExecutable $source $target; throw 'locked-file fault was not reported' }
    catch { if ($_.Exception.Message -notmatch 'existing installation was left unchanged') { throw } }
    if ((Get-Content -Raw -LiteralPath $target) -ne 'old version') { throw 'locked-file fault damaged the old executable' }
    Remove-Item Function:\Move-Item

    $case = Join-Path $root 'denied-staging-write'
    New-Item -ItemType Directory -Force $case | Out-Null
    $target = Join-Path $case 'mailswiftsync.exe'
    $source = Join-Path $case 'download.exe'
    Set-Content -LiteralPath $target -Value 'old version' -NoNewline
    Set-Content -LiteralPath $source -Value 'new version' -NoNewline
    function Copy-Item {
        param([string]$LiteralPath, [string]$Destination, [string]$ErrorAction)
        if ($Destination -like '*.new.*') { throw 'injected denied write' }
        Microsoft.PowerShell.Management\Copy-Item -LiteralPath $LiteralPath -Destination $Destination -ErrorAction Stop
    }
    try { Install-VerifiedExecutable $source $target; throw 'denied-write fault was not reported' }
    catch { if ($_.Exception.Message -notmatch 'injected denied write') { throw } }
    if ((Get-Content -Raw -LiteralPath $target) -ne 'old version') { throw 'denied staging write damaged the old executable' }
    Remove-Item Function:\Copy-Item

    $case = Join-Path $root 'failed-rollback'
    New-Item -ItemType Directory -Force $case | Out-Null
    $target = Join-Path $case 'mailswiftsync.exe'
    $source = Join-Path $case 'download.exe'
    Set-Content -LiteralPath $target -Value 'old version' -NoNewline
    Set-Content -LiteralPath $source -Value 'new version' -NoNewline
    function Test-ExecutableVersion([string]$Path) {
        if ($Path -eq $script:target) { return $false }
        return Test-Path -LiteralPath $Path -PathType Leaf
    }
    function Move-Item {
        param([string]$LiteralPath, [string]$Destination, [switch]$Force, [string]$ErrorAction)
        if ($LiteralPath -like '*.backup.*' -and $Destination -eq $script:target) { throw 'injected rollback failure' }
        Microsoft.PowerShell.Management\Move-Item -LiteralPath $LiteralPath -Destination $Destination -Force:$Force -ErrorAction Stop
    }
    try { Install-VerifiedExecutable $source $target; throw 'rollback fault was not reported' }
    catch {
        if ($_.Exception.Message -notmatch 'Rollback also failed' -or $_.Exception.Message -notmatch 'preserved at') { throw }
    }
    if (-not (Get-ChildItem -LiteralPath $case -Filter 'mailswiftsync.exe.backup.*')) { throw 'failed rollback did not preserve the previous executable' }
    Remove-Item Function:\Move-Item
    Remove-Item Function:\Test-ExecutableVersion

    $case = Join-Path $root 'interrupted-install'
    New-Item -ItemType Directory -Force $case | Out-Null
    $target = Join-Path $case 'mailswiftsync.exe'
    $backup = Join-Path $case 'mailswiftsync.exe.backup.interrupted'
    Set-Content -LiteralPath $backup -Value 'old version' -NoNewline
    function Test-ExecutableVersion([string]$Path) { return Test-Path -LiteralPath $Path -PathType Leaf }
    Recover-InterruptedInstall $case $target
    if ((Get-Content -Raw -LiteralPath $target) -ne 'old version') { throw 'interrupted install did not recover its backup' }

    $case = Join-Path $root 'failed-recovery-preservation'
    New-Item -ItemType Directory -Force $case | Out-Null
    $target = Join-Path $case 'mailswiftsync.exe'
    $backup = Join-Path $case 'mailswiftsync.exe.backup.unverified'
    Set-Content -LiteralPath $backup -Value 'old version' -NoNewline
    function Test-ExecutableVersion([string]$Path) { return $Path -eq $script:backup }
    function Move-Item {
        param([string]$LiteralPath, [string]$Destination, [switch]$Force, [string]$ErrorAction)
        if ($LiteralPath -eq $script:target -and $Destination -eq $script:backup) { throw 'injected preservation failure' }
        Microsoft.PowerShell.Management\Move-Item -LiteralPath $LiteralPath -Destination $Destination -Force:$Force -ErrorAction Stop
    }
    try { Recover-InterruptedInstall $case $target; throw 'recovery preservation fault was not reported' }
    catch {
        if ($_.Exception.Message -notmatch 'could not be moved back to its backup path' -or
            $_.Exception.Message -notmatch [regex]::Escape($target)) { throw }
    }
    if (-not (Test-Path -LiteralPath $target)) { throw 'unverified executable location was not reported and preserved' }
    Remove-Item Function:\Move-Item
    Remove-Item Function:\Test-ExecutableVersion

    Write-Host 'Windows installer transaction tests passed.'
} finally {
    Remove-Item -Recurse -Force -LiteralPath $root -ErrorAction SilentlyContinue
}
