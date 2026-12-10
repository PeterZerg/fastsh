<#
.SYNOPSIS
    Black-box acceptance rows for the fork features (Git Bash fallback, path mapping,
    PowerShell route). Drives the CLI of a built fastsh.exe and reads exact bytes: Invoke-Run
    copies stdout and stderr from the process BaseStreams (FX-RAW), waits for exit and both
    EOFs, and exposes them as Bytes/ErrBytes plus UTF-8 decodes Out/Err. Rows on fastsh-defined
    output compare Out exactly; rows whose bytes come from another program use Norm.
    Compatible with Windows PowerShell 5.1 and PowerShell 7+.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$ExePath,

    [ValidateSet('none', 'gb')]
    [string[]]$Lanes = @('none', 'gb'),

    [int]$TimeoutMs = 30000
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$ExePath = (Resolve-Path -LiteralPath $ExePath).Path
$nonce = [guid]::NewGuid().ToString('N').Substring(0, 8)
$FxDir = Join-Path ([IO.Path]::GetTempPath()) "fastsh fork $nonce"
$FxSub = Join-Path $FxDir 'sub'
$FxPs = Join-Path $FxDir 'ps'
$FxTemp = Join-Path $FxDir 't mp'
$FxRoot = Join-Path $FxDir 'root'
$FxTmp = Join-Path $FxDir 'tmp first'
$Uuml = [string][char]0xFC
$Han = [string][char]0x6F22
$Tick = [string][char]96
$NL = [string][char]10
$CR = [string][char]13

$script:Failures = New-Object System.Collections.ArrayList
$script:GitBash = $null

function Quote-Arg([string]$s) {
    if ($s -ne '' -and $s -notmatch '[\s"]') { return $s }
    $sb = New-Object System.Text.StringBuilder
    [void]$sb.Append('"')
    $bs = 0
    foreach ($c in $s.ToCharArray()) {
        if ($c -eq [char]92) {
            $bs++
        } elseif ($c -eq [char]34) {
            [void]$sb.Append(([string][char]92 * ($bs * 2 + 1)))
            [void]$sb.Append('"')
            $bs = 0
        } else {
            if ($bs -gt 0) { [void]$sb.Append(([string][char]92 * $bs)) }
            $bs = 0
            [void]$sb.Append($c)
        }
    }
    if ($bs -gt 0) { [void]$sb.Append(([string][char]92 * ($bs * 2))) }
    [void]$sb.Append('"')
    return $sb.ToString()
}

function Find-GitBash {
    $candidates = @($env:CLAUDE_CODE_GIT_BASH_PATH, (Join-Path $env:ProgramFiles 'Git\bin\bash.exe'))
    foreach ($c in $candidates) {
        if ($c -and (Test-Path -LiteralPath $c -PathType Leaf)) { return $c }
    }
    return $null
}

function Invoke-Run {
    param(
        [string]$Cmd,
        [string]$Cwd,
        [string]$Lane,
        [string]$Root = '',
        [string]$Temp = $FxTemp,
        [string]$Tmp = ''
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $ExePath
    $psi.Arguments = 'run -q --cwd ' + (Quote-Arg $Cwd) + ' ' + (Quote-Arg $Cmd)
    $psi.WorkingDirectory = $FxDir
    if ($Root) { $psi.WorkingDirectory = $Root }
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $e = $psi.EnvironmentVariables
    $e['TEMP'] = $Temp
    $e['TMP'] = if ($Tmp) { $Tmp } else { $Temp }
    if ($Lane -eq 'gb') { $e['FASTSH_BASH'] = $script:GitBash } else { $e['FASTSH_BASH'] = 'none' }
    if ($Root) { $e['FASTSH_ROOT'] = $Root } elseif ($e.ContainsKey('FASTSH_ROOT')) { $e.Remove('FASTSH_ROOT') }

    $p = [System.Diagnostics.Process]::Start($psi)
    $ms = New-Object System.IO.MemoryStream
    $ems = New-Object System.IO.MemoryStream
    $copy = $p.StandardOutput.BaseStream.CopyToAsync($ms)
    $errCopy = $p.StandardError.BaseStream.CopyToAsync($ems)
    if (-not $p.WaitForExit($TimeoutMs)) {
        $p.Kill()
        throw "timeout after $TimeoutMs ms: $Cmd"
    }
    $copy.Wait()
    $errCopy.Wait()
    $bytes = $ms.ToArray()
    $errBytes = $ems.ToArray()
    return [pscustomobject]@{
        Bytes    = $bytes
        ErrBytes = $errBytes
        Out      = [Text.Encoding]::UTF8.GetString($bytes)
        Err      = [Text.Encoding]::UTF8.GetString($errBytes)
        Code     = $p.ExitCode
    }
}

function Start-Mcp([string]$Lane) {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $ExePath
    $psi.Arguments = 'mcp'
    $psi.WorkingDirectory = $FxDir
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.EnvironmentVariables['FASTSH_BASH'] = if ($Lane -eq 'gb') { $script:GitBash } else { 'none' }
    [void]$psi.EnvironmentVariables.Remove('FASTSH_ROOT')
    $p = [System.Diagnostics.Process]::Start($psi)
    [void]$p.StandardError.ReadToEndAsync()
    $srv = [pscustomobject]@{ Proc = $p; Id = 0 }
    [void](Send-Mcp $srv 'initialize' @{ protocolVersion = '2025-06-18'; capabilities = @{}; clientInfo = @{ name = 'fx'; version = '0' } } $true)
    [void](Send-Mcp $srv 'notifications/initialized' @{} $false)
    return $srv
}

function Send-Mcp($Srv, [string]$Method, $Params, [bool]$Reply) {
    $Srv.Id++
    $msg = [ordered]@{ jsonrpc = '2.0'; method = $Method; params = $Params }
    if ($Reply) { $msg['id'] = $Srv.Id }
    $Srv.Proc.StandardInput.WriteLine(($msg | ConvertTo-Json -Depth 6 -Compress))
    $Srv.Proc.StandardInput.Flush()
    if (-not $Reply) { return $null }
    while ($true) {
        $t = $Srv.Proc.StandardOutput.ReadLineAsync()
        if (-not $t.Wait($TimeoutMs)) { throw "no MCP reply to $Method" }
        $j = $t.Result | ConvertFrom-Json
        if ($j.PSObject.Properties['id'] -and $j.id -eq $Srv.Id) { return $j }
    }
}

function Invoke-Mcp($Srv, [string]$Cmd, [string]$Cwd) {
    $j = Send-Mcp $Srv 'tools/call' @{ name = 'run'; arguments = @{ cmd = $Cmd; cwd = $Cwd } } $true
    return [pscustomobject]@{ Text = $j.result.content[0].text; IsError = [bool]$j.result.isError }
}

function Get-HostPids($Srv) {
    return @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$($Srv.Proc.Id) AND Name='powershell.exe'" | ForEach-Object { [int]$_.ProcessId })
}

function Check([string]$Id, [bool]$Ok, [string]$Detail = '') {
    if ($Ok) {
        Write-Host "PASS $Id"
    } else {
        Write-Host "FAIL $Id $Detail"
        [void]$script:Failures.Add($Id)
    }
}

function Norm([string]$s) { return $s.Replace($CR + $NL, $NL) }
function PathKey([string]$s) { return (($s.Trim() -replace '\\', '/').TrimEnd('/')).ToLowerInvariant() }
function Hex([byte[]]$b) { return (($b | ForEach-Object { $_.ToString('X2') }) -join ' ') }

function Test-Lane([string]$Lane) {
    Write-Host "== lane $Lane"
    $gb = ($Lane -eq 'gb')

    $r = Invoke-Run -Cmd 'for i in 1 2 3; do echo $i; done' -Cwd $FxDir -Lane $Lane
    if ($gb) {
        Check "$Lane/EP-1" ((Norm $r.Out) -eq ('1' + $NL + '2' + $NL + '3' + $NL) -and $r.Code -eq 0) "out=[$($r.Out)] code=$($r.Code) err=[$($r.Err)]"
    } else {
        Check "$Lane/EP-1" ($r.Err -match 'shell parse error' -and $r.Code -ne 0) "err=[$($r.Err)] code=$($r.Code)"
    }

    $body = '$' + '{arr[0]} $((1+)) $HOME ' + "don't"
    $r = Invoke-Run -Cmd ("cat <<'EOF'" + $NL + $body + $NL + 'EOF') -Cwd $FxDir -Lane $Lane
    if ($gb) {
        Check "$Lane/FB-4" ((Norm $r.Out) -eq ($body + $NL)) "out=[$($r.Out)] err=[$($r.Err)]"
    } else {
        Check "$Lane/FB-4" ($r.Code -ne 0 -and $r.Out -eq '') "code=$($r.Code) out=[$($r.Out)]"
    }

    $r = Invoke-Run -Cmd 'for i in 1; do echo x > m.txt; done' -Cwd $FxRoot -Lane $Lane -Root $FxRoot
    Check "$Lane/FB-8" ($r.Code -ne 0 -and $r.Err.TrimEnd().EndsWith('(bash fallback disabled under --root)') -and -not (Test-Path -LiteralPath (Join-Path $FxRoot 'm.txt'))) "code=$($r.Code) err=[$($r.Err)]"

    $r = Invoke-Run -Cmd 'cd /tmp && pwd' -Cwd $FxDir -Lane $Lane
    Check "$Lane/PM-I1" ((PathKey $r.Out) -eq (PathKey $FxTemp)) "out=[$($r.Out)] err=[$($r.Err)]"

    $r = Invoke-Run -Cmd 'cd /tmp && pwd' -Cwd $FxDir -Lane $Lane -Tmp $FxTmp
    Check "$Lane/PM-I1b" ((PathKey $r.Out) -eq (PathKey $FxTmp)) "out=[$($r.Out)] err=[$($r.Err)]"

    foreach ($q in @('cat /tmp/q.txt', "cat '/tmp/q.txt'")) {
        $r = Invoke-Run -Cmd $q -Cwd $FxDir -Lane $Lane
        Check "$Lane/PM-I2 $q" ($r.Out.Trim() -eq 'q' -and $r.Code -eq 0) "out=[$($r.Out)] err=[$($r.Err)]"
    }

    $argv = Join-Path $FxDir 'argv.ps1'
    $ps = 'powershell -NoProfile -ExecutionPolicy Bypass -File ' + (Quote-Arg $argv)
    $r = Invoke-Run -Cmd "$ps /tmp/q.txt" -Cwd $FxDir -Lane $Lane
    $want = '<' + ($FxTemp -replace '\\', '/') + '/q.txt>' + $NL + 'q' + $NL
    Check "$Lane/PM-I3" ((Norm $r.Out) -eq $want -and $r.Code -eq 0) "out=[$($r.Out)] err=[$($r.Err)]"
    $r = Invoke-Run -Cmd "$ps '/tmp/q.txt'" -Cwd $FxDir -Lane $Lane
    Check "$Lane/PM-I3b" ((Norm $r.Out) -eq ('</tmp/q.txt>' + $NL) -and $r.Err.Length -gt 0) "out=[$($r.Out)] err=[$($r.Err)]"

    $r = Invoke-Run -Cmd 'pwd' -Cwd '/tmp' -Lane $Lane
    Check "$Lane/PM-I4" ((PathKey $r.Out) -eq (PathKey $FxTemp)) "out=[$($r.Out)] err=[$($r.Err)]"

    $sys = $env:SystemDrive.TrimEnd(':').ToLowerInvariant()
    $r = Invoke-Run -Cmd "ls /mnt/$sys/Windows/System32/drivers/etc" -Cwd $FxDir -Lane $Lane
    Check "$Lane/PM-I5" ($r.Out -match 'hosts') "out=[$($r.Out)] err=[$($r.Err)]"
    $used = [IO.DriveInfo]::GetDrives() | ForEach-Object { $_.Name.Substring(0, 1).ToLowerInvariant() }
    $absent = [char[]](122..100) | Where-Object { $used -notcontains ([string]$_) } | Select-Object -First 1
    $r = Invoke-Run -Cmd "ls /mnt/$absent/x" -Cwd $FxDir -Lane $Lane
    Check "$Lane/PM-I5b" ($r.Code -ne 0) "code=$($r.Code)"

    $r = Invoke-Run -Cmd 'cat /tmp/q.txt' -Cwd $FxRoot -Lane $Lane -Root $FxRoot
    Check "$Lane/PM-I6" ($r.Err -match '\[blocked by --root') "err=[$($r.Err)]"
    $r = Invoke-Run -Cmd 'cat /tmp/q.txt' -Cwd $FxRoot -Lane $Lane -Root $FxRoot -Temp (Join-Path $FxRoot 'tmp')
    Check "$Lane/PM-I6b" ($r.Out.Trim() -eq 'q') "out=[$($r.Out)] err=[$($r.Err)]"

    $r = Invoke-Run -Cmd 'Get-ChildItem -Name | Sort-Object | Select -First 2' -Cwd $FxPs -Lane $Lane
    Check "$Lane/PS-2" ($r.Out -eq ('a.txt' + $CR + $NL + 'b.txt' + $CR + $NL) -and $r.Err -eq '' -and $r.Code -eq 0) "out=[$($r.Out)] err=[$($r.Err)] code=$($r.Code)"

    $r = Invoke-Run -Cmd 'Write-Output x; exit 5' -Cwd $FxDir -Lane $Lane
    Check "$Lane/PS-3a" ($r.Out -eq ('x' + $CR + $NL) -and $r.Err -eq '' -and $r.Code -eq 5) "out=[$($r.Out)] err=[$($r.Err)] code=$($r.Code)"

    $r = Invoke-Run -Cmd ("Get-Item '" + (Join-Path $FxDir "absent-$nonce") + "'") -Cwd $FxDir -Lane $Lane
    Check "$Lane/PS-3b" ($r.Out -eq '' -and $r.Err -match 'Cannot find path' -and $r.Code -eq 1) "out=[$($r.Out)] err=[$($r.Err)] code=$($r.Code)"

    $r = Invoke-Run -Cmd 'Write-Output s; cmd /c exit 7; Write-Output ok' -Cwd $FxDir -Lane $Lane
    Check "$Lane/PS-3c" ($r.Out -eq ('s' + $CR + $NL + 'ok' + $CR + $NL) -and $r.Code -eq 0) "out=[$($r.Out)] code=$($r.Code)"

    $r = Invoke-Run -Cmd 'Write-Output s; cmd /c exit 7' -Cwd $FxDir -Lane $Lane
    Check "$Lane/PS-3d" ($r.Out -eq ('s' + $CR + $NL) -and $r.Code -eq 1) "out=[$($r.Out)] code=$($r.Code)"

    $r = Invoke-Run -Cmd "Get-NoSuch$nonce" -Cwd $FxDir -Lane $Lane
    Check "$Lane/PS-3e" ($r.Err -match 'is not recognized as the name of a cmdlet' -and $r.Code -eq 1) "err=[$($r.Err)] code=$($r.Code)"

    $r = Invoke-Run -Cmd 'Get-Item absent; Write-Output ok' -Cwd $FxDir -Lane $Lane
    Check "$Lane/PS-3f" ($r.Out -eq ('ok' + $CR + $NL) -and $r.Err -ne '' -and $r.Code -eq 0) "out=[$($r.Out)] err=[$($r.Err)] code=$($r.Code)"

    $r = Invoke-Run -Cmd "Write-Output $Uuml$Han; Write-Error $Uuml$Han" -Cwd $FxDir -Lane $Lane
    $hex = Hex $r.Bytes
    Check "$Lane/PS-4" ($hex -eq 'C3 BC E6 BC A2 0D 0A' -and $r.Err.Contains("$Uuml$Han") -and -not $r.Err.Contains('#< CLIXML')) "hex=[$hex] err=[$($r.Err)]"

    $r = Invoke-Run -Cmd 'Get-Thing' -Cwd $FxSub -Lane $Lane
    Check "$Lane/PS-5" ($r.Out.Trim() -eq 'hi' -and $r.Code -eq 0) "out=[$($r.Out)] err=[$($r.Err)]"

    $r = Invoke-Run -Cmd 'Get-ChildItem' -Cwd $FxRoot -Lane $Lane -Root $FxRoot
    Check "$Lane/PS-6" ($r.Code -eq 127) "code=$($r.Code)"

    $r = Invoke-Run -Cmd 'Write-Output hi && echo done' -Cwd $FxDir -Lane $Lane
    Check "$Lane/PS-7" ($r.Out -eq '' -and $r.Err -match 'is not a valid statement separator' -and $r.Code -eq 1) "out=[$($r.Out)] err=[$($r.Err)] code=$($r.Code)"

    $cmd = 'Write-Output ''a"b'' "c' + $Tick + '"d" ''$x'' ''' + $Uuml + ''''
    $r = Invoke-Run -Cmd $cmd -Cwd $FxDir -Lane $Lane
    Check "$Lane/TR-PS" ($r.Out -eq ('a"b' + $CR + $NL + 'c"d' + $CR + $NL + '$x' + $CR + $NL + $Uuml + $CR + $NL)) "out=[$($r.Out)] err=[$($r.Err)]"

    $srv = Start-Mcp $Lane
    try {
        $first = Invoke-Mcp $srv 'Write-Output h1' $FxDir
        Check "$Lane/PS-H1a" ($first.Text -match '^h1\r\n' -and -not $first.IsError) "text=[$($first.Text)]"
        $deadline = [DateTime]::UtcNow.AddSeconds(30)
        while (@(Get-HostPids $srv).Count -eq 0 -and [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 200 }
        $resident = @(Get-HostPids $srv)
        $pa = ''
        for ($i = 0; $i -lt 40 -and $resident.Count -eq 1 -and $pa -ne [string]$resident[0]; $i++) {
            $pa = ((Invoke-Mcp $srv 'Write-Output $PID' $FxDir).Text -split "\r\n")[0]
            if ($pa -ne [string]$resident[0]) { Start-Sleep -Milliseconds 250 }
        }
        $b = Invoke-Mcp $srv 'Write-Output $PID' $FxDir
        Check "$Lane/PS-H1b" ($resident.Count -eq 1 -and $pa -eq [string]$resident[0] -and ($b.Text -split "\r\n")[0] -eq $pa) "resident=[$resident] a=[$pa] b=[$($b.Text)]"

        $r1 = Invoke-Mcp $srv 'Get-Location | Select-Object -ExpandProperty Path' $FxSub
        $r2 = Invoke-Mcp $srv 'Get-Location | Select-Object -ExpandProperty Path' $FxPs
        Check "$Lane/PS-H2" ((PathKey ($r1.Text -split "\r\n")[0]) -eq (PathKey $FxSub) -and (PathKey ($r2.Text -split "\r\n")[0]) -eq (PathKey $FxPs)) "r1=[$($r1.Text)] r2=[$($r2.Text)]"

        $m = [string][char]30
        $forged = Invoke-Mcp $srv ('Write-Output ([char]30 + ''ready'' + [char]30); Write-Output real') $FxDir
        Check "$Lane/PS-H3" ($forged.Text -match ('^' + $m + 'ready' + $m + '\r\nreal\r\n') -and -not $forged.IsError) "text=[$($forged.Text)]"

        $ex = Invoke-Mcp $srv 'Write-Output x; exit 5' $FxDir
        Check "$Lane/PS-H4a" ($ex.IsError -and $ex.Text -match '^x\r\n' -and $ex.Text -match 'exit 5\]$') "text=[$($ex.Text)]"
        $after = Invoke-Mcp $srv 'Write-Output after' $FxDir
        Check "$Lane/PS-H4b" ($after.Text -match '^after\r\n' -and -not $after.IsError) "text=[$($after.Text)]"

        $deadline = [DateTime]::UtcNow.AddSeconds(30)
        while (@(Get-HostPids $srv).Count -eq 0 -and [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 200 }
        $stale = @(Get-HostPids $srv)
        $srv.Proc.StandardInput.Close()
        [void]$srv.Proc.WaitForExit(10000)
        $deadline = [DateTime]::UtcNow.AddSeconds(10)
        while (@($stale | Where-Object { Get-Process -Id $_ -ErrorAction SilentlyContinue }).Count -gt 0 -and [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 200 }
        Check "$Lane/PS-H5" ($stale.Count -eq 1 -and $srv.Proc.HasExited -and @($stale | Where-Object { Get-Process -Id $_ -ErrorAction SilentlyContinue }).Count -eq 0) "stale=[$stale] exited=$($srv.Proc.HasExited)"
    } finally {
        if (-not $srv.Proc.HasExited) { $srv.Proc.Kill() }
    }

    if ($gb) {
        $r = Invoke-Run -Cmd "for i in 1; do printf '\000\377\001\n'; done" -Cwd $FxDir -Lane $Lane
        Check "$Lane/RO-1" ((Hex $r.Bytes) -eq '00 FF 01 0A') "hex=[$(Hex $r.Bytes)] err=[$($r.Err)]"
        $printf = Join-Path (Split-Path -Parent (Split-Path -Parent $script:GitBash)) 'usr\bin\printf.exe'
        $d = Invoke-Run -Cmd ('"' + $printf + '" ' + "'\000\377\001\n'") -Cwd $FxDir -Lane $Lane
        Check "$Lane/RO-1 direct" ((Hex $d.Bytes) -eq (Hex $r.Bytes)) "hex=[$(Hex $d.Bytes)]"
    }
}

try {
    if ($Lanes -contains 'gb') {
        $script:GitBash = Find-GitBash
        if (-not $script:GitBash) { throw 'lane gb requested but Git Bash was not found' }
    }
    New-Item -ItemType Directory -Force -Path $FxSub, $FxPs, $FxTemp, $FxTmp, (Join-Path $FxRoot 'tmp') | Out-Null
    foreach ($n in 'a', 'b', 'c') { Set-Content -LiteralPath (Join-Path $FxPs "$n.txt") -Value $n }
    Set-Content -LiteralPath (Join-Path $FxSub 'data.txt') -Value 'initial_old'
    Set-Content -LiteralPath (Join-Path $FxSub 'Get-Thing.cmd') -Value '@echo hi'
    Set-Content -LiteralPath (Join-Path $FxTemp 'q.txt') -Value 'q' -NoNewline
    Set-Content -LiteralPath (Join-Path $FxRoot 'tmp\q.txt') -Value 'q' -NoNewline
    Set-Content -LiteralPath (Join-Path $FxDir 'argv.ps1') -Value ('param($p) [Console]::Out.Write("<$p>' + $Tick + 'n"); Get-Content -LiteralPath $p')
    foreach ($lane in $Lanes) { Test-Lane $lane }
} finally {
    Remove-Item -LiteralPath $FxDir -Recurse -Force -ErrorAction SilentlyContinue
}

if ($script:Failures.Count -gt 0) {
    Write-Host ('FAILED: ' + ($script:Failures -join ', '))
    exit 1
}
Write-Host 'all acceptance rows passed'
