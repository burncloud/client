# Native WDDM PID-correlated observation only; never claims GPU inference by itself.
[CmdletBinding()]
param(
    [Parameter(Mandatory=$true)][ValidateRange(1,2147483647)][int]$TargetProcessId,
    [Parameter(Mandatory=$true)][string]$ExpectedBinary,
    [Parameter(Mandatory=$true)][long]$ExpectedStartUtcTicks
)
$ErrorActionPreference = 'Stop'
if (-not $IsWindows -and $env:OS -ne 'Windows_NT') { throw 'Native Windows required' }
$expected = (Resolve-Path -LiteralPath $ExpectedBinary).ProviderPath
if ([IO.Path]::GetFileName($expected) -ine 'burncloud.exe') { throw 'Expected an isolated BurnCloud candidate executable' }

function Assert-CandidateProcess {
    $p = Get-Process -Id $TargetProcessId -ErrorAction Stop
    if (-not $p.Path -or [IO.Path]::GetFullPath($p.Path) -ine $expected -or
        $p.StartTime.ToUniversalTime().Ticks -ne $ExpectedStartUtcTicks) {
        throw 'Candidate process identity changed or is inaccessible'
    }
}

Assert-CandidateProcess
# Filter at the provider and again locally. Avoid collecting or returning other
# applications' PID-associated observations from the user's business machine.
$filter = "Name LIKE 'pid_${TargetProcessId}_%'"
$prefix = '^pid_' + [regex]::Escape([string]$TargetProcessId) + '_'
$rootClass = 'Win32_PerfFormattedData_GPUPerformanceCounters_'
$engine = @(Get-CimInstance -ClassName ($rootClass + 'GPUEngine') -Filter $filter -Property Name,UtilizationPercentage,RunningTime,Timestamp_Sys100NS -OperationTimeoutSec 5 |
    Where-Object { $_.Name -cmatch $prefix } |
    Select-Object Name,UtilizationPercentage,RunningTime,Timestamp_Sys100NS)
$memory = @(Get-CimInstance -ClassName ($rootClass + 'GPUProcessMemory') -Filter $filter -Property Name,DedicatedUsage,SharedUsage,TotalCommitted,Timestamp_Sys100NS -OperationTimeoutSec 5 |
    Where-Object { $_.Name -cmatch $prefix } |
    Select-Object Name,DedicatedUsage,SharedUsage,TotalCommitted,Timestamp_Sys100NS)
Assert-CandidateProcess
# Distinguish a missing counter instance from a real zero-valued observation.
# A separate actual inference harness must bind EXE/GGUF hashes, request outcome,
# device/backend offload, adapter LUID and load/inference/unload time series.
[ordered]@{
    scope = 'native WDDM process counters; no standalone GPU acceptance claim'
    process_id = $TargetProcessId
    start_utc_ticks = $ExpectedStartUtcTicks
    sampled_utc = [DateTime]::UtcNow.ToString('o')
    engine_rows = $engine
    memory_rows = $memory
    engine_observed = ($engine.Count -gt 0)
    memory_observed = ($memory.Count -gt 0)
} | ConvertTo-Json -Depth 5 -Compress
