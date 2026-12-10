# Fork changes

This fork adds four behaviours on top of upstream fastsh. Each lives in its own
file under `src/shell/`, with one-line hooks in upstream code.

| Feature | File | Hook |
|---|---|---|
| Shared external-process boundary | `boundary.rs` | `try_direct_external`, env merge in `run_command` |
| Syntax probe and heredoc lexer | `syntax.rs` | `parse_chain` in `run_command`; one line in `install.rs` |
| Git Bash fallback | `fallback.rs` | trigger in `run_command` |
| `/tmp` and `/mnt/<d>` mapping | `pathmap.rs` | `normalize_windows_path`, unquoted branch of `preprocess_command` |
| PowerShell route | `ps_route.rs` | first step in `run_command` |

## Decisions

**D1 Hook.** For Claude Code's Bash tool, a command that fastsh cannot parse gets `{}`
(normal permission flow) instead of deny. Every other command, and every other host, is unchanged.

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
never scanned. Order in `run_command`: PowerShell route, then heredoc to the engine (complexity scan
skipped), then the upstream chain. Only a parser error falls back; complexity, `${}` and `$(( ))`
errors stay errors.

**D3 Engine selection**, read on every call:

1. `FASTSH_BASH=none` turns fallback off.
2. `FASTSH_BASH=<path>` uses that file, or appends ` (FASTSH_BASH not found: <path>)` to the parse error.
3. Unset: `CLAUDE_CODE_GIT_BASH_PATH`, then `%ProgramFiles%\Git\bin\bash.exe`, else none.

Never PATH, never WSL. Under `--root` there is no fallback and the parse error ends with
` (bash fallback disabled under --root)`.

**D4 Wrapper contract.** The unchanged command text goes in env `FASTSH_SCRIPT` and runs as
`bash -n` (with `-O extglob`), then `eval`.

- A script rejected by `-n` runs nothing; bash's status is returned (2 for an unfinished `if`, 127 for a malformed `$(...)` in double quotes).
- A script that passes runs with ordinary bash semantics. Errors that appear only at expansion time (arithmetic in an expanding heredoc) happen after earlier commands ran.
- An inherited `BASH_ENV` runs before the check.
- The environment block limits a script to 32,767 characters.

**D5 Boundary.** `run_boundary` owns cancel, timeout, Job Object kill, cache invalidation of the cwd (or
root) tree, raw-byte capture and lossy-decode accounting for direct externals, the fallback and the
PowerShell route alike.

**D7 Paths.** `/tmp[/...]` maps to `%TEMP%` (else `%TMP%`); `/mnt/<d>[/...]` maps to `<D>:/` when the drive
exists. Operands go through `normalize_windows_path`. In command text only an unquoted word start is
rewritten (never after `=` or `,`), with TEMP inserted double-quoted and `\ " $` and backtick escaped.
Quoted words and quoted external-program arguments are not mapped.

**D8 PowerShell route.** The first word has the `Verb-Noun` shape, is not a built-in, and no program of
that name resolves on PATH or in cwd. The whole command runs as Windows PowerShell 5.1 source through
`-NoProfile -NonInteractive -Command` with UTF-8 stdout. Stdout keeps PowerShell's CRLF.

**D9 PowerShell exit status.** `exit N` gives N; otherwise 0 when the last statement succeeded and 1 when
it failed. An earlier error does not change the status. A native command's code is kept only with
`exit $LASTEXITCODE`.

## Path differences between engines

`/tmp` resolves to the same TEMP in fastsh and in Git Bash. `/mnt/<d>` works only on the fastsh path,
because Git Bash has no `/mnt`. There is no `/home` mapping.

## Limitations

- The `session` tool has no fallback.
- No WSL engine, no warm PowerShell host, no hook rewrite; each returns only with the triggers in the plan.
- Path mapping and the PowerShell route have no switch.
- Linux-only tools are unavailable inside Git Bash.

## Rollback

| Goal | Action |
|---|---|
| Turn fallback off | `FASTSH_BASH=none`, then restart the MCP clients |
| Turn the hook off | `FASTSH_DISABLE_HOOK=1` (also drops upstream's deny enforcement) |
| Undo path mapping or the PowerShell route | swap back `fastsh.prev.exe`, restart the clients, and confirm every recorded process id and start time is gone |

Check a rollback with a fresh client: `for i in 1; do echo x; done` must give the baseline parse error.
