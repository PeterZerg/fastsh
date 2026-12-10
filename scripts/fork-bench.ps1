<#
.SYNOPSIS
    Repeatable latency medians for fastsh against PowerShell and Git Bash.
    Mode Cli: one process per measurement (fastsh run -q), baselines included.
    Mode Mcp: one resident fastsh mcp server, one tools/call per measurement.
    Compatible with Windows PowerShell 5.1 and PowerShell 7+.
.EXAMPLE
    .\fork-bench.ps1 -ExePath .\target\release\fastsh.exe -Mode Both -Runs 12
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$ExePath,
    [ValidateSet('Cli', 'Mcp', 'Both')]
    [string]$Mode = 'Both',
    [int]$Runs = 12,
    [int]$Warmup = 2,
    [string]$GitBash = $(if ($env:CLAUDE_CODE_GIT_BASH_PATH) { $env:CLAUDE_CODE_GIT_BASH_PATH } else { Join-Path $env:ProgramFiles 'Git\bin\bash.exe' })
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ExePath = (Resolve-Path -LiteralPath $ExePath).Path
$Cwd = [IO.Path]::GetTempPath().TrimEnd('\')
$Loop = 'for i in 1 2 3; do echo $i; done'
$PsExe = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'

function Quote-Arg([string]$s) {
    if ($s -ne '' -and $s -notmatch '[\s"]') { return $s }
    return '"' + ($s -replace '(\\*)"', '$1$1\"' -replace '(\\+)$', '$1$1') + '"'
}

function Median([double[]]$v) {
    $s = $v | Sort-Object
    $n = $s.Count
    if ($n % 2) { return $s[($n - 1) / 2] }
    return ($s[$n / 2 - 1] + $s[$n / 2]) / 2
}

function New-Psi([string]$File, [string]$Arguments) {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $File
    $psi.Arguments = $Arguments
    $psi.WorkingDirectory = $Cwd
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.EnvironmentVariables.Remove('FASTSH_BASH')
    if (Test-Path -LiteralPath $GitBash) { $psi.EnvironmentVariables['CLAUDE_CODE_GIT_BASH_PATH'] = $GitBash }
    return $psi
}

function Time-Process([string]$File, [string]$Arguments) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $p = [Diagnostics.Process]::Start((New-Psi $File $Arguments))
    $o = $p.StandardOutput.ReadToEndAsync()
    $e = $p.StandardError.ReadToEndAsync()
    $p.WaitForExit()
    [void]$o.Result
    [void]$e.Result
    $sw.Stop()
    return $sw.Elapsed.TotalMilliseconds
}

$results = New-Object System.Collections.ArrayList
$script:id = 0
function Report([string]$Mode, [string]$Row, [double[]]$Ms) {
    $med = [math]::Round((Median $Ms), 1)
    $min = [math]::Round(($Ms | Measure-Object -Minimum).Minimum, 1)
    $max = [math]::Round(($Ms | Measure-Object -Maximum).Maximum, 1)
    [void]$results.Add([pscustomobject]@{ Mode = $Mode; Row = $Row; MedianMs = $med; MinMs = $min; MaxMs = $max; Runs = $Ms.Count })
}

function Bench-Cli {
    $rows = [ordered]@{
        'powershell -NoProfile echo'  = @($PsExe, '-NoProfile -NonInteractive -Command echo hi')
        'powershell -NoProfile Get-Date' = @($PsExe, '-NoProfile -NonInteractive -Command Get-Date')
        'git bash direct loop'        = @($GitBash, ('--noprofile --norc -c ' + (Quote-Arg $Loop)))
        'fastsh builtin echo'         = @($ExePath, ('run -q --cwd ' + (Quote-Arg $Cwd) + ' echo hi'))
        'fastsh cmdlet Get-Date'      = @($ExePath, ('run -q --cwd ' + (Quote-Arg $Cwd) + ' Get-Date'))
        'fastsh fallback loop'        = @($ExePath, ('run -q --cwd ' + (Quote-Arg $Cwd) + ' ' + (Quote-Arg $Loop)))
    }
    foreach ($name in $rows.Keys) {
        $file = $rows[$name][0]
        $args0 = $rows[$name][1]
        for ($i = 0; $i -lt $Warmup; $i++) { [void](Time-Process $file $args0) }
        $ms = for ($i = 0; $i -lt $Runs; $i++) { Time-Process $file $args0 }
        Report 'Cli' $name $ms
    }
}

function Bench-Mcp {
    $psi = New-Psi $ExePath 'mcp'
    $psi.RedirectStandardInput = $true
    $p = [Diagnostics.Process]::Start($psi)
    $null = $p.StandardError.ReadToEndAsync()
    $call = {
        param($method, $params, [bool]$expectReply)
        $script:id++
        $msg = [ordered]@{ jsonrpc = '2.0'; method = $method; params = $params }
        if ($expectReply) { $msg['id'] = $script:id }
        $p.StandardInput.WriteLine(($msg | ConvertTo-Json -Depth 6 -Compress))
        $p.StandardInput.Flush()
        if (-not $expectReply) { return }
        while ($true) {
            $t = $p.StandardOutput.ReadLineAsync()
            if (-not $t.Wait(60000)) { throw "no MCP reply for $method" }
            if ($t.Result -match ('"id":' + $script:id + '[,}]')) { return $t.Result }
        }
    }
    try {
        [void](& $call 'initialize' @{ protocolVersion = '2025-06-18'; capabilities = @{}; clientInfo = @{ name = 'bench'; version = '0' } } $true)
        [void](& $call 'notifications/initialized' @{} $false)
        $rows = [ordered]@{
            'mcp builtin echo'    = 'echo hi'
            'mcp cmdlet Get-Date' = 'Get-Date'
            'mcp fallback loop'   = $Loop
        }
        foreach ($name in $rows.Keys) {
            $args0 = @{ name = 'run'; arguments = @{ cmd = $rows[$name]; cwd = $Cwd } }
            for ($i = 0; $i -lt $Warmup; $i++) { [void](& $call 'tools/call' $args0 $true) }
            $ms = for ($i = 0; $i -lt $Runs; $i++) {
                $sw = [Diagnostics.Stopwatch]::StartNew()
                [void](& $call 'tools/call' $args0 $true)
                $sw.Elapsed.TotalMilliseconds
            }
            Report 'Mcp' $name $ms
        }
    } finally {
        if (-not $p.HasExited) { $p.Kill() }
    }
}

if ($Mode -in 'Cli', 'Both') { Bench-Cli }
if ($Mode -in 'Mcp', 'Both') { Bench-Mcp }
$results | Format-Table Mode, Row, MedianMs, MinMs, MaxMs, Runs -AutoSize | Out-String -Width 200
