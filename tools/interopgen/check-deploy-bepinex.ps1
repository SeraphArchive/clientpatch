#Requires -Version 7.0
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$fixture = Join-Path ([IO.Path]::GetTempPath()) ('clientpatch-deploy-test-' + [Guid]::NewGuid().ToString('N'))
$game = Join-Path $fixture 'game'
$payload = Join-Path $fixture 'payload'
$buildId = '0123456789abcdef'
$generated = Join-Path $game "clientpatch/interop/$buildId/interop"
$deploy = Join-Path $PSScriptRoot 'deploy_bepinex.ps1'
$global:ClientpatchDeployTestRunning = $false
function Get-Process { if ($global:ClientpatchDeployTestRunning) { [pscustomobject]@{ ProcessName = 'HeavenBurnsRed' } } }
function Write-Fixture([string]$Path, [string]$Text) {
    [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($Path)) | Out-Null
    [IO.File]::WriteAllText($Path, $Text)
}
function Assert-File([string]$Path, [string]$Expected) {
    if ([IO.File]::ReadAllText($Path).Trim() -ne $Expected) { throw "Unexpected content at $Path" }
}
$markerPath = Join-Path $game 'BepInEx/interop/clientpatch-interop.json'
function Get-MarkerDigest {
    if (-not (Test-Path -LiteralPath $markerPath -PathType Leaf)) { throw 'Deployment left no interop marker.' }
    $marker = Get-Content -LiteralPath $markerPath -Raw | ConvertFrom-Json
    if ($marker.build_id -ne $buildId) { throw 'Marker build id drifted from the dump.' }
    $property = $marker.PSObject.Properties['assemblyListSha256']
    if (-not $property) { throw 'Marker carries no assembly list digest.' }
    if ($property.Value -notmatch '^[0-9a-f]{64}$') { throw 'Marker assembly list digest is missing or malformed.' }
    return $property.Value
}
# Expected digests are frozen literals over the fixture's own bytes, derived
# independently of the implementation (sha256sum and openssl agree). Each wrong
# literal names the wrong implementation it would indicate.
function Assert-MarkerDigest([string]$Expected, [string[]]$Wrong, [string]$Label) {
    $actual = Get-MarkerDigest
    if ($actual -cne $Expected) { throw "$Label digest mismatch: $actual" }
    foreach ($bad in $Wrong) {
        if ($actual -ceq $bad) { throw "$Label digest matched a wrong implementation." }
    }
}
try {
    foreach ($relative in @('winhttp.dll', 'doorstop_config.ini', '.doorstop_version', 'BepInEx/core/BepInEx.Core.dll', 'BepInEx/core/BepInEx.Unity.IL2CPP.dll', 'dotnet/runtime.dll')) {
        Write-Fixture (Join-Path $payload $relative) 'old payload'
    }
    foreach ($name in @('alpha.dll', 'Assembly-CSharp.dll', 'UnityEngine.CoreModule.dll', 'xref.db')) { Write-Fixture (Join-Path $generated $name) 'old interop' }
    # A nested source assembly proves only top-level interop entries are promoted.
    Write-Fixture (Join-Path $generated 'nested/deep.dll') 'old interop'
    Write-Fixture (Join-Path $generated 'DONE') (@{ build_id = $buildId } | ConvertTo-Json)
    Write-Fixture (Join-Path $game 'clientpatch/interop/latest.json') (@{ build_id = $buildId } | ConvertTo-Json)
    & $deploy -GameDir $game -BepInExSource $payload
    # Phase 1: alpha.dll + Assembly-CSharp.dll + UnityEngine.CoreModule.dll, all 'old interop'.
    # xref.db, the nested assembly, and every payload DLL are outside the digest; the
    # nested file is covered by the promotion assertion after the update below.
    Assert-MarkerDigest '2cabb1a5ea37a81ddb0942252610e224a33bf309a5dad589b0f7245e82db940a' @(
        'd7e4ad5d52ed64175fb4c0840525eb96bcb0ba31e8113e0d1265c90dd73a6d46'  # ordinal, not case-insensitive, order
        'eb6eb87a48d7c319cb5c4e310cd3246a8c8f54303acff64b85af78e4abbb400b'  # xref.db counted as an assembly
    ) 'Install'
    Assert-File (Join-Path $game 'doorstop.dll') 'old payload'
    Assert-File (Join-Path $game 'BepInEx/interop/Assembly-CSharp.dll') 'old interop'
    if (Test-Path -LiteralPath (Join-Path $game 'winhttp.dll')) { throw 'Deployed an autoload Doorstop copy.' }
    $cfg = Join-Path $game 'BepInEx/config/BepInEx.cfg'
    Write-Fixture $cfg "[IL2CPP]`nUpdateInteropAssemblies = true`nKeep = yes`n[Other]`nUpdateInteropAssemblies = true`n"
    Write-Fixture (Join-Path $game 'BepInEx/interop/stale.dll') 'stale'
    Write-Fixture (Join-Path $payload 'winhttp.dll') 'new payload'
    foreach ($name in @('Assembly-CSharp.dll', 'UnityEngine.CoreModule.dll', 'xref.db')) { Write-Fixture (Join-Path $generated $name) 'new interop' }
    Write-Fixture (Join-Path $generated 'alpha.dll') 'alpha new'
    Write-Fixture (Join-Path $generated 'nested/deep.dll') 'new interop'

    $lockedTarget = Join-Path $game 'BepInEx/interop/UnityEngine.CoreModule.dll'
    $held = [IO.File]::Open($lockedTarget, 'Open', 'Read', 'Read')
    try {
        $failed = $false
        try { & $deploy -GameDir $game -BepInExSource $payload -Update } catch { $failed = $true }
        if (-not $failed) { throw 'Locked destination was accepted.' }
        if (Test-Path -LiteralPath (Join-Path $game 'BepInEx/interop/clientpatch-interop.json')) { throw 'Failed recovery retained a current marker.' }
        Assert-File (Join-Path $game 'doorstop.dll') 'old payload'
        Assert-File (Join-Path $game 'BepInEx/interop/Assembly-CSharp.dll') 'old interop'
        if (-not (Test-Path -LiteralPath (Join-Path $game 'clientpatch/.native-install-backup/journal.json'))) { throw 'Interrupted recovery lost its journal.' }
    } finally { $held.Dispose() }
    # A hidden stale DLL is invisible to Get-ChildItem without -Force, but the
    # manager's Directory.GetFiles would still find it, so it must be removed and
    # must not enter the digest.
    $hiddenStale = Join-Path $game 'BepInEx/interop/hidden.dll'
    Write-Fixture $hiddenStale 'hidden stale'
    [IO.File]::SetAttributes($hiddenStale, [IO.FileAttributes]::Hidden)
    # A generated lowercase mid.dll must overwrite the existing MID.DLL in place
    # while keeping the destination's recorded casing in the digest.
    Write-Fixture (Join-Path $game 'BepInEx/interop/MID.DLL') 'mid old'
    Write-Fixture (Join-Path $generated 'mid.dll') 'mid new'
    & $deploy -GameDir $game -BepInExSource $payload -Update
    Assert-File (Join-Path $game 'doorstop.dll') 'new payload'
    Assert-File (Join-Path $game 'BepInEx/interop/Assembly-CSharp.dll') 'new interop'
    Assert-File (Join-Path $game 'BepInEx/interop/MID.DLL') 'mid new'
    if (Test-Path -LiteralPath (Join-Path $game 'BepInEx/interop/stale.dll')) { throw 'Stale interop was retained.' }
    if (Test-Path -LiteralPath $hiddenStale) { throw 'Hidden stale interop was retained.' }
    if (Test-Path -LiteralPath (Join-Path $game 'BepInEx/interop/nested')) { throw 'Nested interop was promoted.' }
    # Each wrong literal below names one defect this fixture can actually
    # distinguish, so a green run rules those implementations out. Stale and hidden
    # removals carry no bytes, so they are covered by the existence assertions above
    # rather than by a digest literal.
    Assert-MarkerDigest 'bf2557c1d75b3ab994809a3a5a5c9d6ac4ceab15e0e37c4bea3ffbb64630eb90' @(
        'a89c3bfc8ffb690102827fdf67a2a074ccc4584623ad2d5297c160d1443886c8'  # ordinal, not case-insensitive, order
        '7a5582f3b11b1f584e1c939e0d0385e17a1951f958c07cc18d0bed7074c7ff2b'  # source casing mid.dll, not the destination key's
        '67911d01bd922a78eba0647c069ddc2ab69dd3ca35d1780e20d779e941dbbae4'  # xref.db counted as an assembly
    ) 'Update'
    if (Test-Path -LiteralPath (Join-Path $game 'BepInEx/BepInEx')) { throw 'Payload directories were nested.' }
    $text = [IO.File]::ReadAllText($cfg)
    if (-not $text.Contains("[Other]`nUpdateInteropAssemblies = true") -or -not $text.Contains('Keep = yes') -or -not $text.Contains('UpdateInteropAssemblies = false')) { throw 'Config preservation failed.' }
    $global:ClientpatchDeployTestRunning = $true
    $failed = $false
    try { & $deploy -GameDir $game -BepInExSource $payload -Update } catch { $failed = $true }
    if (-not $failed) { throw 'Deployment accepted a running game.' }
    $global:ClientpatchDeployTestRunning = $false
    $lock = [IO.File]::Open((Join-Path $game 'clientpatch/.manager-operation.lock'), 'Open', 'ReadWrite', 'None')
    try {
        $failed = $false
        try { & $deploy -GameDir $game -BepInExSource $payload -Update } catch { $failed = $true }
        if (-not $failed) { throw 'Deployment ignored the manager lock.' }
    } finally { $lock.Dispose() }
    $original = Join-Path $game 'BepInEx'
    $outside = Join-Path $fixture 'outside'
    [IO.Directory]::Move($original, $outside)
    cmd /c mklink /J $original $outside | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Cannot create junction fixture.' }
    try {
        $failed = $false
        try { & $deploy -GameDir $game -BepInExSource $payload -Update } catch { $failed = $true }
        if (-not $failed) { throw 'Deployment followed a junction.' }
        Assert-File (Join-Path $outside 'interop/Assembly-CSharp.dll') 'new interop'
    } finally { [IO.Directory]::Delete($original) }
    Write-Host 'BepInEx deploy passed: install/update, locked rollback and recovery, marker ordering, config preservation, game/manager locks, and junction rejection.'
} finally {
    $global:ClientpatchDeployTestRunning = $false
    $resolved = [IO.Path]::GetFullPath($fixture)
    $tempPrefix = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd([IO.Path]::DirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
    if (-not $resolved.StartsWith($tempPrefix, [StringComparison]::OrdinalIgnoreCase)) { throw 'Unsafe fixture cleanup.' }
    Remove-Item -LiteralPath $resolved -Recurse -Force
}