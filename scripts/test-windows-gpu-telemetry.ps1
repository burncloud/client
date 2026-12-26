# Offline test of the observation boundary. All process and CIM rows are mocks.
$ErrorActionPreference = 'Stop'
$work = Join-Path ([IO.Path]::GetTempPath()) ("burncloud-wddm-guard-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $work | Out-Null
$priorOS = $env:OS
try {
    $env:OS = 'Windows_NT'
    $candidate = Join-Path $work 'burncloud.exe'
    New-Item -ItemType File -Path $candidate | Out-Null
    $start = [DateTime]::UtcNow
    $mockState = [pscustomobject]@{Case='normal';Checks=0}
    function Get-Process {
        param([int]$Id)
        if ($Id -ne 1234) { throw 'unexpected process ID' }
        $mockState.Checks++
        $time = if ($mockState.Case -eq 'changed' -and $mockState.Checks -gt 1) { $start.AddSeconds(1) } else { $start }
        [pscustomobject]@{Path=$candidate;StartTime=$time}
    }
    function Get-CimInstance {
        param([string]$ClassName,[string]$Filter,[string[]]$Property,[uint32]$OperationTimeoutSec)
        if ($Filter -ne "Name LIKE 'pid_1234_%'" -or $OperationTimeoutSec -ne 5) { throw 'unbounded observation' }
        if ($mockState.Case -eq 'empty') { return }
        if ($ClassName -eq 'Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine') {
            [pscustomobject]@{Name='pid_1234_luid_0x0_0x1_phys_0_eng_0_engtype_Compute_0';UtilizationPercentage=7;RunningTime=100;Timestamp_Sys100NS=300}
            [pscustomobject]@{Name='pid_12345_luid_0x0_0x1_phys_0_eng_0_engtype_Compute_0';UtilizationPercentage=99;RunningTime=999;Timestamp_Sys100NS=300}
        } elseif ($ClassName -eq 'Win32_PerfFormattedData_GPUPerformanceCounters_GPUProcessMemory') {
            [pscustomobject]@{Name='pid_1234_luid_0x0_0x1_phys_0';DedicatedUsage=500;SharedUsage=10;TotalCommitted=510;Timestamp_Sys100NS=300}
            [pscustomobject]@{Name='pid_12345_luid_0x0_0x1_phys_0';DedicatedUsage=999;SharedUsage=99;TotalCommitted=1098;Timestamp_Sys100NS=300}
        } else { throw 'unexpected CIM class' }
    }
    $sampler = Join-Path $PSScriptRoot 'windows-gpu-telemetry.ps1'
    $r = & $sampler -TargetProcessId 1234 -ExpectedBinary $candidate -ExpectedStartUtcTicks $start.Ticks | ConvertFrom-Json
    if (-not $r.engine_observed -or -not $r.memory_observed -or
        @($r.engine_rows).Count -ne 1 -or @($r.memory_rows).Count -ne 1 -or
        $r.engine_rows[0].UtilizationPercentage -ne 7 -or $r.memory_rows[0].DedicatedUsage -ne 500) {
        throw 'own PID projection or other PID exclusion failed'
    }
    $mockState.Case = 'empty'; $mockState.Checks = 0
    $r = & $sampler -TargetProcessId 1234 -ExpectedBinary $candidate -ExpectedStartUtcTicks $start.Ticks | ConvertFrom-Json
    if ($r.engine_observed -or $r.memory_observed -or @($r.engine_rows).Count -ne 0 -or @($r.memory_rows).Count -ne 0) {
        throw 'missing observations were confused with real zero values'
    }
    $mockState.Case = 'changed'; $mockState.Checks = 0
    $rejected = $false
    try { & $sampler -TargetProcessId 1234 -ExpectedBinary $candidate -ExpectedStartUtcTicks $start.Ticks | Out-Null }
    catch { $rejected = $_.Exception.Message -match 'identity changed' }
    if (-not $rejected) { throw 'PID identity change should fail closed' }
    Write-Output 'PASS three offline mocked PID observations; no GPU runtime evidence.'
} finally {
    $env:OS = $priorOS
    Remove-Item -LiteralPath $work -Recurse -Force
}
