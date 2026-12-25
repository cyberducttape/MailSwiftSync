$ErrorActionPreference = 'Stop'
$installer = Join-Path (Split-Path -Parent $PSScriptRoot) 'install.ps1'
$tokens = $null
$parseErrors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($installer, [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count -gt 0) { throw "install.ps1 parse failed: $($parseErrors[0].Message)" }
$wanted = @('Test-StableTag', 'Test-PreviewTag', 'Test-ReleaseMetadata')
$definitions = $ast.FindAll({
    param($node)
    $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $wanted -contains $node.Name
}, $true)
if ($definitions.Count -ne $wanted.Count) { throw 'Could not load all installer release classifiers.' }
foreach ($definition in $definitions) { . ([scriptblock]::Create($definition.Extent.Text)) }

$fixturesPath = Join-Path $PSScriptRoot 'release-metadata-fixtures.json'
$fixtures = @(Get-Content -Raw -LiteralPath $fixturesPath | ConvertFrom-Json)
foreach ($fixture in $fixtures) {
    $tagChannel = if (Test-StableTag ([string]$fixture.tag_name)) { 'stable' }
        elseif (Test-PreviewTag ([string]$fixture.tag_name)) { 'preview' }
        else { 'invalid' }
    if ($tagChannel -ne $fixture.tag_channel) {
        throw "PowerShell tag classifier disagrees with shared tag policy for $($fixture.tag_name)."
    }
    $metadata = [pscustomobject]@{
        tag_name = $fixture.tag_name
        draft = $fixture.draft
        prerelease = $fixture.prerelease
    }
    $threw = $false
    $accepted = $false
    try { $accepted = [bool](Test-ReleaseMetadata $metadata) } catch { $threw = $true }
    if ($fixture.expected -eq 'malformed') {
        if (-not $threw) { throw "PowerShell accepted malformed shared release metadata for $($fixture.tag_name)." }
        continue
    }
    if ($threw) { throw "PowerShell rejected shared $($fixture.expected) fixture $($fixture.tag_name)." }
    $shouldBeAccepted = $fixture.expected -in @('stable', 'preview')
    if ($accepted -ne $shouldBeAccepted) {
        throw "PowerShell classified shared $($fixture.expected) fixture $($fixture.tag_name) incorrectly."
    }
    if ($fixture.expected -eq 'unsupported') {
        $explicitThrew = $false
        try { [void](Test-ReleaseMetadata $metadata $true) } catch { $explicitThrew = $true }
        if (-not $explicitThrew) { throw "PowerShell accepted explicitly requested unsupported fixture $($fixture.tag_name)." }
    }
}
Write-Host 'Shared release metadata fixtures passed in PowerShell.'
