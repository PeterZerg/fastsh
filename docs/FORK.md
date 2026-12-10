# Fork changes

This fork adds five behaviours on top of upstream fastsh. Each lives in its own
file under `src/shell/`, with one-line hooks in upstream code.

| Feature | File | Hook |
|---|---|---|
| Shared external-process boundary | `boundary.rs` | `try_direct_external`, env merge in `run_command` |
| Syntax probe and heredoc lexer | `syntax.rs` | `parse_chain` in `run_command`; one line in `install.rs` |
| Git Bash fallback | `fallback.rs` | trigger in `run_command` |
| `/tmp` and `/mnt/<d>` mapping | `pathmap.rs` | `normalize_windows_path`, unquoted branch of `preprocess_command` |
| PowerShell route | `ps_route.rs` | first step in `run_command` |
| Warm PowerShell host | `ps_host.rs`, `ps_host.ps1` | `run_boundary_via` executor in `ps_route.rs`; `enable_warm_powershell` in the `mcp` arm of `main.rs` |

## Decisions

**D1 Hook.** For Claude Code's Bash tool, a command that fastsh cannot parse gets `{}`
(no hook decision; Claude Code's own permission flow applies, so it is not a guaranteed allow)
instead of deny. Claude Code and Zcode payloads need `tool_name` exactly `Bash`; any other value, or none, is neutral.
Every other command, and every other host, is unchanged. The pass-through covers the whole Bash
invocation, so `echo a; cat <<EOF ...` is passed as one unit. Return order: hook disabled, host
unconfigured, invalid input, other tool, empty command, native-shell exemption (upstream token match
anywhere in the text), unparseable command (Claude Code only), deny.

| Host and tool | Unparseable command |
|---|---|
| Claude Code, Bash | `{}` |
| Claude Code, PowerShell | hook does not fire (matcher is `Bash`) |
| Antigravity `run_command` | deny; fastsh runs it through the fallback once the agent retries |
| Zcode | deny |
| Codex | no hook; uses the MCP `run` tool |

`FASTSH_DISABLE_HOOK=1` makes the whole hook neutral (upstream switch).

**D2 Heredoc and fallback trigger.** `has_heredoc` is one linear pass: escapes, single and double
quotes, `$(` and backtick contexts, arithmetic, comments and here-strings are understood; bodies are
never scanned (ANSI-C `$'...'` strings and `#` after `<`/`>` follow bash). Order in `run_command`: PowerShell route, then heredoc to the engine (complexity scan
skipped), then the upstream chain. Only a parser error falls back; complexity, `${}` and `$(( ))`
errors stay errors.

**D3 Engine selection**, read on every call:

1. `FASTSH_BASH=none` turns fallback off.
2. `FASTSH_BASH=<path>` uses that file, or appends ` (FASTSH_BASH not found: <path>)` to the parse error.
3. Unset: `CLAUDE_CODE_GIT_BASH_PATH`, then `%ProgramFiles%\Git\bin\bash.exe`, else none.

Never PATH, never WSL. Under `--root` there is no fallback and the parse error ends with
` (bash fallback disabled under --root)`.

**D4 Wrapper contract.** The unchanged command text goes in env `FASTSH_SCRIPT`. It is checked, then run with
`eval`. The check parses the script as the body of a function inside the running bash (`extglob` on), which
defines `__fastsh` and executes nothing. Only a script that fails that parse is checked again by a
`bash -n -O extglob` child, and that child's status and message are the result. The EXIT trap hands a bash that
dies during the parse (malformed `$(...)`) to the same child.

- A script rejected by `-n` runs nothing; bash's status is returned (2 for an unfinished `if`, 127 for a malformed `$(...)` in double quotes).
- A script that passes runs with ordinary bash semantics. Errors that appear only at expansion time (arithmetic in an expanding heredoc) happen after earlier commands ran.
- An inherited `BASH_ENV` runs before the check, once on the fast path and twice when the child check runs.
- `extglob` is on only during the check; the script runs with it off unless it turns it on.
- A script with an unbalanced `}` followed by a later `{` (`echo A`, `}`, `echo B`, `{` on separate lines) closes the function early and passes the fast parse; the text between the two braces runs during the check and the child then rejects the script with status 2. No other script shape was found that differs from `bash -n` (24 probe scripts).
- The environment block limits a script to 32,767 characters.

**D5 Boundary.** `run_boundary` owns cancel, timeout, Job Object kill, cache invalidation of the cwd (or
root) tree, raw-byte capture and lossy-decode accounting for direct externals, the fallback and the
PowerShell route alike. The deadline is `start + timeout_ms` for every caller. The lookup runs on the
blocking worker with the same environment the child is spawned with, and `run_external` re-checks the
deadline and abort flag right before process creation, so a lookup that outlives a 124 starts nothing.
Cancel and zero timeout are answered before any lookup. A declined lookup is `Worker::Declined`.

**D7 Paths.** `/tmp[/...]` maps to `%TMP%` (else `%TEMP%`, empty values skipped), the order Git Bash uses; `/mnt/<d>[/...]` maps to `<D>:/` when the drive
exists. Operands go through `normalize_windows_path`. In command text only an unquoted word start is
rewritten (never after `=` or `,`), with TEMP inserted double-quoted and `\ " $` and backtick escaped.
Quoted words and quoted external-program arguments are not mapped. The mapping reads fastsh's own
process environment; a request-level `TEMP`/`TMP` is seen by the child, not by the mapping.

**D8 PowerShell route.** The first word has the `Verb-Noun` shape, is not a built-in, and no program of
that name resolves in cwd or on PATH (`resolve_executable`, same environment as the child). The whole command runs as Windows PowerShell 5.1 source through
`-NoProfile -NonInteractive -Command` with UTF-8 stdout. Stdout keeps PowerShell's CRLF.

**D9 PowerShell exit status.** `exit N` gives N; otherwise 0 when the last statement succeeded and 1 when
it failed. An earlier error does not change the status. A native command's code is kept only with
`exit $LASTEXITCODE`.

**D10 Warm PowerShell host.** `fastsh mcp` keeps one Windows PowerShell 5.1 resident for routed cmdlets. The
CLI (`run`, `batch`) is one process per command and never starts it, so only the long-lived MCP server benefits.

- The first routed command starts the host in the background and runs through the one-shot path, as does every
  command while the host is starting, busy with another request, dead, or inside the 60-second retry pause after a failed start.
- The host lives in a kill-on-close Job Object and exits after 10 minutes without a request; the next command
  after that, after `exit`, and after a timeout or cancel runs one-shot while a new host starts.
- Requests are serialized. A request is one stdin line (nonce, base64 cwd, base64 command); the host answers on
  stdout with `0x1E nonce b 0x1E` before the command, `0x1E nonce 0x1F status 0x1E` after it, and on stderr with
  `0x1E nonce 0x1E`. The nonce is 128 random bits per request, so command output cannot end a request.
- Each request runs in a fresh runspace on the host's console, with the same UTF-8 prefix line as the one-shot
  path, so variables, functions, aliases and preferences never carry over and message text matches the one-shot bytes.
  Environment variables the command set are restored, and the working directory is set for both PowerShell and .NET.
- Status follows D9: `$?` of the last statement, read at the end of the pipeline; `exit N` ends the host with N.
- A command is refused before it runs, and then runs one-shot, on a syntax error (the one-shot path renders the
  canonical message), a missing cwd, a request over 48 KiB, or a request that sets environment variables.
- Deadline and cancel terminate the host's Job Object, wait up to 500 ms for it to exit and return 124 with the
  output captured so far. Output past 16 MiB stops the host and adds a note to stderr.

Differences from the one-shot path: a native child that reads standard input blocks until the deadline (stdin is
the request channel; `[Console]::In` is empty); processes a command leaves running live until the host exits
(one-shot reaps them when the command ends); the process id, loaded .NET assemblies and modules persist.
`scripts/fork-bench.ps1` measures both paths.

## Path differences between engines

`/tmp` resolves to the same directory in fastsh and in Git Bash. `/mnt/<d>` works only on the fastsh path,
because Git Bash has no `/mnt`. There is no `/home` mapping.

## Limitations

- The `session` tool has no fallback.
- Without `powershell.exe` under the process `SystemRoot`, a `Verb-Noun` command gives the ordinary "command not found" (127).
- Claude Code's own PowerShell tool is not covered by the hook (the matcher is `Bash`).
- No WSL engine and no hook rewrite; each returns only with the triggers in the plan.
- Path mapping and the PowerShell route have no switch.
- Linux-only tools are unavailable inside Git Bash.

## Rollback

| Goal | Action |
|---|---|
| Turn fallback off | `FASTSH_BASH=none`, then restart the MCP clients |
| Turn the hook off | `FASTSH_DISABLE_HOOK=1` (also drops upstream's deny enforcement) |
| Undo path mapping, the PowerShell route or the warm host | swap back `fastsh.prev.exe`, restart the clients, and confirm every recorded process id and start time is gone |

Check a rollback with a fresh client: `for i in 1; do echo x; done` must give the baseline parse error.

## Git Bash probes (PortableGit 5.3.20, `C:\Users\peterzerg\tools\PortableGit\bin\bash.exe`)

Run through a `.cmd` and a script file, with no PowerShell environment transport.

| Probe | Result |
|---|---|
| `/tmp` with TMP=a, TEMP=b | `cd /tmp && pwd -W` gives a; `mount` shows `/tmp ... usertemp` |
| TMP unset, TEMP=b | b |
| TMP=a, TEMP unset | a |
| Wrapper, unfinished `if` after `echo FIRST > m.txt` | exit 2, nothing written |
| Wrapper, `echo FIRST` then `echo "$(if true; then)"` | exit 127, no `FIRST` |
| Wrapper, `echo FIRST` then heredoc with `$((1+))` | `FIRST`, then exit 1 |
| Wrapper, `shopt -s extglob` then `echo @(a\|b)` | `@(a\|b)`, exit 0 |
| Wrapper, `exit 7` in a loop | exit 7 |
| Wrapper, quoted heredoc with `${arr[0]} $((1+)) $HOME don't` | printed literally |
| Wrapper with `BASH_ENV` set | startup code runs before the check |
| Check cost, 20 runs of a 3-line loop (loaded host) | eval only 91.8 ms; `bash -n` child wrapper 152.0 ms; function-parse wrapper 94.0 ms |
| Rejected: `( set -n; eval "$S" ) && eval "$S"` | `set -n` does not stop `eval`: `echo FIRST > m.txt` then `if true; then` wrote `m.txt` and printed `FIRST` for a malformed `$(...)`; 128.2 ms |
