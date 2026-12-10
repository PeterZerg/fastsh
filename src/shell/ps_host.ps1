[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$__fs_u = [Text.UTF8Encoding]::new($false)
$__fs_in = [IO.StreamReader]::new([Console]::OpenStandardInput(), $__fs_u)
[Console]::SetIn([IO.StringReader]::new(''))
$__fs_iss = [Management.Automation.Runspaces.InitialSessionState]::CreateDefault()
$__fs_iss.Commands.Add([Management.Automation.Runspaces.SessionStateFunctionEntry]::new('FsOut', @'
[CmdletBinding()] param([Parameter(ValueFromPipeline = $true)] $o)
begin { $sp = { Out-Default }.GetSteppablePipeline(); $sp.Begin($true) }
process { $sp.Process($o) }
end { $global:FsQ = $?; $sp.End() }
'@))
$__fs_bf = [Reflection.BindingFlags]'NonPublic,Public,Instance'
$__fs_ext = $host.GetType().GetProperty('ExternalHost', $__fs_bf).GetValue($host)
$__fs_ended = $__fs_ext.GetType().GetProperty('ShouldEndSession', $__fs_bf)
$__fs_exit = $__fs_ext.GetType().GetField('exitCodeFromRunspace', $__fs_bf)
$__fs_env = [Environment]::GetEnvironmentVariables()
$__fs_prefix = "[Console]::OutputEncoding=[Text.UTF8Encoding]::new(`$false)`n"
$__fs_mark = [string][char]30
$__fs_sep = [string][char]31
$__fs_rt = [Management.Automation.Runspaces.PipelineResultTypes]
$__fs_line = 'warm ' + [Convert]::ToBase64String($__fs_u.GetBytes([IO.Path]::GetTempPath())) + ' ' + [Convert]::ToBase64String($__fs_u.GetBytes('$null'))
while ($null -ne $__fs_line) {
    $__fs_f = $__fs_line.Split(' ')
    $__fs_n = $__fs_f[0]
    $__fs_code = -1
    $__fs_done = $false
    $__fs_cwd = $__fs_u.GetString([Convert]::FromBase64String($__fs_f[1]))
    $__fs_text = $__fs_prefix + $__fs_u.GetString([Convert]::FromBase64String($__fs_f[2]))
    $__fs_toks = $null
    $__fs_errs = $null
    $null = [Management.Automation.Language.Parser]::ParseInput($__fs_text, [ref]$__fs_toks, [ref]$__fs_errs)
    if ($__fs_errs.Count -eq 0 -and (Test-Path -LiteralPath $__fs_cwd -PathType Container)) {
        $__fs_rs = [RunspaceFactory]::CreateRunspace($host, $__fs_iss)
        $__fs_rs.Open()
        $null = $__fs_rs.SessionStateProxy.Path.SetLocation($__fs_cwd)
        [Environment]::CurrentDirectory = $__fs_cwd
        $__fs_ps = [powershell]::Create()
        $__fs_ps.Runspace = $__fs_rs
        $null = $__fs_ps.AddScript($__fs_text, $false)
        $__fs_ps.Commands.Commands[0].MergeMyResults($__fs_rt::Error, $__fs_rt::Output)
        $null = $__fs_ps.AddCommand('FsOut')
        $__fs_code = 1
        if ($__fs_n -ne 'warm') { [Console]::Out.Write($__fs_mark + $__fs_n + 'b' + $__fs_mark) }
        try {
            $null = $__fs_ps.Invoke()
            if ($__fs_rs.SessionStateProxy.PSVariable.GetValue('FsQ')) { $__fs_code = 0 }
        } catch {
            $__fs_e = $_.Exception.InnerException.ErrorRecord
            [Console]::Error.Write(($(if ($__fs_e) { $__fs_e } else { $_ }) | Out-String))
        }
        if ($__fs_ended.GetValue($__fs_ext)) {
            $__fs_code = $__fs_exit.GetValue($__fs_ext)
            $__fs_done = $true
        }
    }
    if ($__fs_n -eq 'warm') {
        [Console]::Out.Write($__fs_mark + 'ready' + $__fs_mark)
    } else {
        [Console]::Out.Write($__fs_mark + $__fs_n + $__fs_sep + $__fs_code + $(if ($__fs_done) { 'x' }) + $__fs_mark)
        [Console]::Error.Write($__fs_mark + $__fs_n + $__fs_mark)
    }
    if ($__fs_done) { break }
    if ($__fs_rs) {
        $__fs_ps.Dispose()
        $__fs_rs.Dispose()
        $__fs_rs = $null
        foreach ($__fs_k in @([Environment]::GetEnvironmentVariables().Keys)) {
            if (-not $__fs_env.Contains($__fs_k)) { [Environment]::SetEnvironmentVariable($__fs_k, $null) }
        }
        foreach ($__fs_k in $__fs_env.Keys) {
            if ([Environment]::GetEnvironmentVariable($__fs_k) -ne $__fs_env[$__fs_k]) { [Environment]::SetEnvironmentVariable($__fs_k, $__fs_env[$__fs_k]) }
        }
    }
    $__fs_line = $__fs_in.ReadLine()
}
