# Offline fixture: two Ninja installations, one exact selected native VS tool.
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'windows-native-build-tools.ps1')
$root = Join-Path ([IO.Path]::GetTempPath()) ('burncloud-native-tools-' + [guid]::NewGuid())
try {
    $vs = Join-Path $root 'VS with spaces'
    $other = Join-Path $root 'another Ninja'
    $relative = 'Common7/IDE/CommonExtensions/Microsoft/CMake/Ninja/ninja.exe'
    $expected = Join-Path $vs $relative
    New-Item -ItemType Directory -Path (Split-Path $expected), $other | Out-Null
    Set-Content -LiteralPath $expected -Value 'fixture'
    Set-Content -LiteralPath (Join-Path $other 'ninja.exe') -Value 'other fixture'
    $resolved = Resolve-NativeToolPath -Root $vs -Relative $relative
    if ($resolved -isnot [string] -or $resolved -cne (Get-Item -LiteralPath $expected).FullName) {
        throw 'Expected exactly one literal VS tool path'
    }
    foreach ($bad in @('not-found.exe', 'Common7')) {
        $rejected = $false
        try { $null = Resolve-NativeToolPath -Root $vs -Relative $bad }
        catch { $rejected = $true }
        if (-not $rejected) { throw 'Expected missing or directory path rejection' }
    }
    Write-Output 'PASS literal scalar Ninja path, spaces and two installations; missing/directory rejected'
} finally {
    if (Test-Path -LiteralPath $root) { Remove-Item -LiteralPath $root -Recurse -Force }
}
