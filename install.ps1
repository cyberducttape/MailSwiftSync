# MailSwiftSync installer for Windows.
#
#   irm https://raw.githubusercontent.com/cyberducttape/MailSwiftSync/main/install.ps1 | iex
#
# Downloads the newest published MailSwiftSync build, checks its SHA-256
# checksum, installs it for the current user (no administrator rights), adds
# it to your PATH and Start menu, and offers to install the qualified imapsync
# migration engine.
#
# To pass options, download the script first:
#   & ([scriptblock]::Create((irm https://raw.githubusercontent.com/cyberducttape/MailSwiftSync/main/install.ps1))) -NoEngine
#
#   -InstallDir DIR   install into DIR (default: %LOCALAPPDATA%\Programs\MailSwiftSync)
#   -Version TAG      install a specific release tag instead of the newest
#   -Prerelease       prefer previews, falling back to stable if needed
#   -NoEngine         do not offer to install imapsync
#   -NoShortcut       do not add a Start menu shortcut
#   -Yes              answer yes to every question
[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Programs\MailSwiftSync'),
    [string]$Version = '',
    [switch]$Prerelease,
    [switch]$NoEngine,
    [switch]$NoShortcut,
    [switch]$Yes
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'Continue'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$Repo = 'cyberducttape/MailSwiftSync'
# Authenticode publisher (certificate subject), empty until a release signing
# identity is configured (docs/distribution/RELEASE_SIGNING.md). Once set, a
# stable release (vX.Y.Z) is refused unless its program carries a valid
# signature from this publisher; a present but invalid or foreign signature
# is refused on every channel.
$TrustedPublisher = ''
$Target = 'x86_64-pc-windows-msvc'
$ArchiveName = "mailswiftsync-$Target.zip"

function Write-Step([string]$Message) { Write-Host "`n==> $Message" -ForegroundColor Cyan }

function Confirm-Step([string]$Question) {
    if ($Yes) { return $true }
    $answer = Read-Host "$Question [Y/n]"
    return ($answer -eq '' -or $answer -match '^(y|yes)$')
}

function Test-StableTag([string]$Tag) { return $Tag -cmatch '^(v)?\d+\.\d+\.\d+$' }
function Test-PreviewTag([string]$Tag) { return $Tag -cmatch '^(v)?\d+\.\d+\.\d+-(alpha|beta|rc)\.\d+$' }
function Test-ReleaseMetadata($Release, [bool]$Explicit = $false) {
    if ($Release.draft -isnot [bool] -or $Release.prerelease -isnot [bool] -or
        $Release.tag_name -isnot [string] -or [string]::IsNullOrWhiteSpace($Release.tag_name)) {
        throw 'GitHub returned malformed release metadata; refusing to choose a verification policy.'
    }
    if ($Release.draft) { return $false }
    $stableTag = Test-StableTag $Release.tag_name
    $previewTag = Test-PreviewTag $Release.tag_name
    if (($stableTag -and $Release.prerelease) -or ($previewTag -and -not $Release.prerelease) -or
        (-not $stableTag -and -not $previewTag)) {
        if ($Explicit) { throw "GitHub returned conflicting or unsupported release metadata for $($Release.tag_name)." }
        return $false
    }
    return $true
}

function Enter-InstallLock([string]$Path) {
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    while ($true) {
        try {
            return [IO.File]::Open($Path, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
        } catch [IO.IOException] {
            if ([DateTime]::UtcNow -ge $deadline) {
                throw "Another MailSwiftSync installation is still active; could not acquire $Path."
            }
            Start-Sleep -Milliseconds 250
        }
    }
}

function Test-ExecutableVersion([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return $false }
    $probe = Join-Path ([IO.Path]::GetTempPath()) ("mailswiftsync-version-" + [Guid]::NewGuid())
    $stdout = "$probe.out"
    $stderr = "$probe.err"
    try {
        $process = Start-Process -FilePath $Path -ArgumentList '--version' -NoNewWindow -PassThru `
            -RedirectStandardOutput $stdout -RedirectStandardError $stderr
        if (-not $process.WaitForExit(15000)) {
            try { $process.Kill() } catch { }
            return $false
        }
        return $process.ExitCode -eq 0 -and (Test-Path -LiteralPath $stdout) -and
            -not [string]::IsNullOrWhiteSpace((Get-Content -Raw -LiteralPath $stdout))
    } catch {
        return $false
    } finally {
        Remove-Item -LiteralPath $stdout, $stderr -Force -ErrorAction SilentlyContinue
    }
}

function Recover-InterruptedInstall([string]$InstallDirectory, [string]$Executable) {
    Get-ChildItem -LiteralPath $InstallDirectory -Filter 'mailswiftsync.exe.new.*' -File -ErrorAction SilentlyContinue |
        Remove-Item -Force -ErrorAction SilentlyContinue
    $backups = @(Get-ChildItem -LiteralPath $InstallDirectory -Filter 'mailswiftsync.exe.backup.*' -File -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTimeUtc -Descending)
    if (Test-ExecutableVersion $Executable) {
        foreach ($backup in $backups) {
            Remove-Item -LiteralPath $backup.FullName -Force -ErrorAction SilentlyContinue
        }
        return
    }
    foreach ($backup in $backups) {
        if (-not (Test-ExecutableVersion $backup.FullName)) { continue }
        $failed = $null
        if (Test-Path -LiteralPath $Executable) {
            $failed = "$Executable.failed.$([Guid]::NewGuid())"
            try {
                Move-Item -LiteralPath $Executable -Destination $failed -Force -ErrorAction Stop
            } catch {
                throw "An interrupted install left a nonworking executable and a verified backup at $($backup.FullName), but the failed file could not be moved: $($_.Exception.Message)"
            }
        }
        try {
            Move-Item -LiteralPath $backup.FullName -Destination $Executable -Force -ErrorAction Stop
        } catch {
            throw "An interrupted install was found. The verified backup remains at $($backup.FullName), but recovery failed: $($_.Exception.Message)"
        }
        if (Test-ExecutableVersion $Executable) {
            if ($failed) { Remove-Item -LiteralPath $failed -Force -ErrorAction SilentlyContinue }
            foreach ($older in $backups | Where-Object { $_.FullName -ne $backup.FullName }) {
                Remove-Item -LiteralPath $older.FullName -Force -ErrorAction SilentlyContinue
            }
            Write-Host "    Recovered the previous MailSwiftSync installation from $($backup.Name)."
            return
        }
        try {
            Move-Item -LiteralPath $Executable -Destination $backup.FullName -Force -ErrorAction Stop
        } catch {
            throw "The backup at $($backup.FullName) failed verification after recovery and could not be moved back to its backup path ($($_.Exception.Message)). The unverified executable remains at $Executable; inspect both paths before retrying."
        }
        throw "The backup at $($backup.FullName) could not be verified after recovery; it has been preserved for manual recovery."
    }
}

function Install-VerifiedExecutable([string]$Source, [string]$Executable) {
    $staged = "$Executable.new.$([Guid]::NewGuid())"
    $previous = "$Executable.backup.$([DateTime]::UtcNow.ToString('yyyyMMddTHHmmssfffZ')).$([Guid]::NewGuid())"
    try {
        Copy-Item -LiteralPath $Source -Destination $staged -ErrorAction Stop
        $sourceHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $Source).Hash
        if ((Get-FileHash -Algorithm SHA256 -LiteralPath $staged).Hash -ne $sourceHash) {
            throw 'The staged copy of MailSwiftSync does not match the download; nothing was changed.'
        }
        if (-not (Test-ExecutableVersion $staged)) {
            throw 'The staged MailSwiftSync binary could not report its version; the existing installation was left unchanged.'
        }
        $hadPrevious = Test-Path -LiteralPath $Executable -PathType Leaf
        if ($hadPrevious) {
            try {
                Move-Item -LiteralPath $Executable -Destination $previous -Force -ErrorAction Stop
            } catch {
                throw "Could not move the installed MailSwiftSync aside ($($_.Exception.Message)); the existing installation was left unchanged."
            }
        }
        try {
            Move-Item -LiteralPath $staged -Destination $Executable -Force -ErrorAction Stop
            if (-not (Test-ExecutableVersion $Executable)) {
                throw 'The installed executable failed its version check.'
            }
        } catch {
            $installError = $_.Exception.Message
            if (Test-Path -LiteralPath $Executable) {
                Remove-Item -LiteralPath $Executable -Force -ErrorAction SilentlyContinue
            }
            if ($hadPrevious) {
                try {
                    Move-Item -LiteralPath $previous -Destination $Executable -Force -ErrorAction Stop
                } catch {
                    throw "Could not install the new MailSwiftSync ($installError). Rollback also failed ($($_.Exception.Message)); the previous version is preserved at $previous."
                }
                if (-not (Test-ExecutableVersion $Executable)) {
                    try {
                        Move-Item -LiteralPath $Executable -Destination $previous -Force -ErrorAction Stop
                    } catch {
                        throw "Could not install the new MailSwiftSync ($installError). The restored executable failed verification and could not be preserved at $($previous): $($_.Exception.Message)"
                    }
                    throw "Could not install the new MailSwiftSync ($installError). The previous executable failed verification and is preserved at $previous."
                }
                throw "Could not install the new MailSwiftSync ($installError); the previous version was restored and verified."
            }
            throw "Could not install the new MailSwiftSync ($installError); no previous installation was available."
        }
        if ($hadPrevious) {
            Remove-Item -LiteralPath $previous -Force -ErrorAction SilentlyContinue
        }
    } finally {
        Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
    }
}

function Assert-Publisher([string]$Path, [string]$Tag) {
    $stable = Test-StableTag $Tag
    if (-not $TrustedPublisher) {
        if ($stable) { throw "This installer has no pinned Authenticode publisher; stable release $Tag is blocked until publisher verification is configured." }
        return
    }
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($signature.Status -eq 'NotSigned') {
        if ($stable) { throw "Stable release $Tag is not Authenticode signed; nothing was installed." }
        Write-Host '    Preview build without a publisher signature (checksum verified only).'
        return
    }
    if ($signature.Status -ne 'Valid') {
        throw "The Authenticode signature of $Tag is $($signature.Status); nothing was installed."
    }
    if ($signature.SignerCertificate.Subject -ne $TrustedPublisher) {
        throw "$Tag is signed by '$($signature.SignerCertificate.Subject)', not '$TrustedPublisher'; nothing was installed."
    }
    Write-Host "    Publisher signature verified ($TrustedPublisher)."
}

function Find-AssetUrl([string]$Asset) {
    $headers = @{ 'User-Agent' = 'mailswiftsync-installer' }
    # Optional; avoids the anonymous API rate limit on shared CI runners.
    if ($env:GITHUB_TOKEN) { $headers['Authorization'] = "Bearer $($env:GITHUB_TOKEN)" }
    if ($Version) {
        $response = Invoke-RestMethod -Headers $headers -Uri "https://api.github.com/repos/$Repo/releases/tags/$Version"
    } else {
        $response = Invoke-RestMethod -Headers $headers -Uri "https://api.github.com/repos/$Repo/releases?per_page=30"
    }
    # Invoke-RestMethod can hand back a JSON array as one object, and @()
    # would then hold a single item; the pipeline enumerates it so each
    # release (and its draft flag and tag) is examined on its own.
    $releases = @($response | ForEach-Object { $_ })
    if ($Version) {
        $explicitRelease = @($releases | Where-Object { $_.tag_name -ceq $Version })
        if ($explicitRelease.Count -gt 0) { [void](Test-ReleaseMetadata $explicitRelease[0] $true) }
    }
    $published = @($releases | Where-Object { Test-ReleaseMetadata $_ })
    $stableReleaseExists = @($published | Where-Object {
        -not $_.prerelease -and (Test-StableTag $_.tag_name)
    }).Count -gt 0
    $previewFallback = -not $Prerelease -and -not $Version -and -not $stableReleaseExists
    if ($previewFallback) {
        Write-Host 'No stable release is published; selecting the newest preview build.'
    }
    if ($Version) {
        $requested = @($published | Where-Object { $_.tag_name -ceq $Version })
        if ($requested.Count -gt 0 -and -not $Prerelease -and $requested[0].prerelease) {
            $matchingAssets = @($requested[0].assets | Where-Object { $_.name -ceq $Asset })
            if ($matchingAssets.Count -gt 0) {
                throw "Release $Version is a preview. Re-run with -Version $Version -Prerelease to install it."
            }
        }
    }
    if ($Prerelease) {
        $candidateReleases = @($published | Where-Object { $_.prerelease }) +
            @($published | Where-Object { -not $_.prerelease })
    } elseif ($previewFallback) {
        $candidateReleases = @($published | Where-Object { $_.prerelease })
    } else {
        $candidateReleases = @($published | Where-Object { -not $_.prerelease -and (Test-StableTag $_.tag_name) })
    }
    foreach ($release in $candidateReleases) {
        if ($Version -and $release.tag_name -cne $Version) { continue }
        foreach ($item in $release.assets) {
            if ($item.name -ceq $Asset) {
                return [pscustomobject]@{ Url = $item.browser_download_url; Tag = $release.tag_name }
            }
        }
    }
    return $null
}

Write-Host 'MailSwiftSync installer'
if (-not [Environment]::Is64BitOperatingSystem) {
    throw 'MailSwiftSync needs 64-bit Windows.'
}

$asset = Find-AssetUrl $ArchiveName
if (-not $asset) {
    throw "No published MailSwiftSync build for Windows was found at https://github.com/$Repo/releases."
}

$work = Join-Path ([IO.Path]::GetTempPath()) ("mailswiftsync-install-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Force $work | Out-Null
try {
    Write-Step "Downloading $ArchiveName ($($asset.Tag))"
    Write-Host "    $($asset.Url)"
    $archive = Join-Path $work $ArchiveName
    Invoke-WebRequest -UseBasicParsing -Uri $asset.Url -OutFile $archive
    try {
        $checksumText = (Invoke-WebRequest -UseBasicParsing -Uri "$($asset.Url).sha256").Content
    } catch {
        throw "The release has no checksum for $ArchiveName; refusing to install it."
    }
    if ($checksumText -is [byte[]]) { $checksumText = [Text.Encoding]::ASCII.GetString($checksumText) }
    $expected = ($checksumText.Trim() -split '\s+')[0].ToLowerInvariant()
    $actual = (Get-FileHash -Algorithm SHA256 $archive).Hash.ToLowerInvariant()
    if (-not $expected -or $expected -ne $actual) {
        throw "Checksum mismatch for $ArchiveName (expected $expected, got $actual); nothing was installed."
    }
    Write-Host "    SHA-256 verified: $actual"

    $bundle = Join-Path $work 'bundle'
    Expand-Archive -Path $archive -DestinationPath $bundle -Force
    $binary = Get-ChildItem -Path $bundle -Recurse -File |
        Where-Object { $_.Name -in @("mailswiftsync-$Target.exe", 'mailswiftsync.exe') } |
        Select-Object -First 1
    if (-not $binary) { throw 'The archive does not contain the MailSwiftSync program.' }
    Assert-Publisher $binary.FullName $asset.Tag

    New-Item -ItemType Directory -Force $InstallDir | Out-Null
    $exe = Join-Path $InstallDir 'mailswiftsync.exe'
    if (Test-Path -LiteralPath $exe -PathType Container) {
        throw "$exe is a folder; move it away or choose another -InstallDir."
    }
    $lock = Enter-InstallLock (Join-Path $InstallDir '.mailswiftsync-install.lock')
    try {
        Recover-InterruptedInstall $InstallDir $exe
        Install-VerifiedExecutable $binary.FullName $exe
        foreach ($document in @('README.md', 'LICENSE', 'OFL-IBM-Plex.txt')) {
            $path = Join-Path $bundle $document
            if (Test-Path $path) { Copy-Item -Force $path $InstallDir }
        }
    } finally {
        $lock.Dispose()
    }
} finally {
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
Write-Step "Installed MailSwiftSync $($asset.Tag) to $InstallDir"

$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$entries = @($userPath -split ';' | Where-Object { $_ })
if ($entries -notcontains $InstallDir) {
    [Environment]::SetEnvironmentVariable('Path', (($entries + $InstallDir) -join ';'), 'User')
    Write-Host "    Added $InstallDir to your PATH (new terminals pick it up)."
}
if (@($env:Path -split ';') -notcontains $InstallDir) {
    $env:Path = if ([string]::IsNullOrWhiteSpace($env:Path)) { $InstallDir } else { "$env:Path;$InstallDir" }
    Write-Host "    Added $InstallDir to this PowerShell session's PATH."
}

if (-not $NoShortcut) {
    $programs = [Environment]::GetFolderPath('Programs')
    $shortcutPath = Join-Path $programs 'MailSwiftSync.lnk'
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($shortcutPath)
    $shortcut.TargetPath = $exe
    $shortcut.WorkingDirectory = $InstallDir
    $shortcut.Description = 'Plan, run, and verify IMAP mailbox migrations'
    # The program is a console application; keep its console out of the way.
    $shortcut.WindowStyle = 7
    $shortcut.Save()
    Write-Host '    Added MailSwiftSync to the Start menu.'
}

if (-not $NoEngine) {
    Write-Step 'Checking the migration engine'
    # An older build may open its window for unknown arguments; give the
    # help probe a deadline instead of waiting for that window to close.
    $helpFile = Join-Path ([IO.Path]::GetTempPath()) ("mailswiftsync-help-" + [Guid]::NewGuid() + '.txt')
    $probe = Start-Process -FilePath $exe -ArgumentList '--help' -NoNewWindow -PassThru -RedirectStandardOutput $helpFile
    if (-not $probe.WaitForExit(15000)) { $probe.Kill() }
    $help = if (Test-Path $helpFile) { Get-Content -Raw $helpFile } else { '' }
    Remove-Item -Force $helpFile -ErrorAction SilentlyContinue
    # The installed build resolves the engine as the app does (saved engine
    # path, then PATH), so an engine installed earlier is not offered again.
    $engineQualified = $false
    if ($help -match 'install-engine') {
        try {
            $report = (& $exe doctor --json 2>$null | Out-String) | ConvertFrom-Json
            $engineQualified = @($report.checks | Where-Object { $_.name -eq 'imapsync executable' -and $_.status -eq 'qualified' }).Count -gt 0
        } catch { $engineQualified = $false }
    }
    if ($engineQualified) {
        Write-Host '    imapsync 2.314 is already installed.'
    } elseif ($help -notmatch 'install-engine') {
        Write-Warning 'This MailSwiftSync build cannot install the engine itself; install imapsync 2.314 from https://imapsync.lamiral.info/#install.'
    } elseif (Confirm-Step 'Install imapsync 2.314, the engine that copies the mail?') {
        & $exe install-engine --yes
        if ($LASTEXITCODE -ne 0) {
            Write-Warning 'The engine was not installed. Retry later with: mailswiftsync install-engine'
        }
    } else {
        Write-Host '    Skipped. Install it later with: mailswiftsync install-engine'
    }
}

Write-Step 'Done'
Write-Host 'Start MailSwiftSync from the Start menu, or run:  mailswiftsync'
Write-Host 'Check your setup at any time with:  mailswiftsync doctor'
