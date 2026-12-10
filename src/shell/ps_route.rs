use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use super::boundary::{merged_env, run_boundary_via, Env, Lookup};
use super::ps_host;
use super::exec::{is_builtin_name, lookup_env_ci};
use super::{CancelHandle, RunOutput};
use crate::runner_win;

const POWERSHELL: &str = r"System32\WindowsPowerShell\v1.0\powershell.exe";
const UTF8_STDOUT: &str = "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)\n";

fn first_word(cmd: &str) -> &str {
    let t = cmd.trim_start();
    let end = t
        .find(|c: char| c.is_whitespace() || "|;&()<>".contains(c))
        .unwrap_or(t.len());
    &t[..end]
}

/// Windows PowerShell 5.1 under the process's own `SystemRoot`, if it is installed.
pub(super) fn powershell_exe() -> Option<PathBuf> {
    lookup_env_ci(runner_win::cached_process_env_ref(), "SystemRoot")
        .map(|root| PathBuf::from(root).join(POWERSHELL))
        .filter(|exe| exe.is_file())
}

/// True when the first word has the cmdlet shape `Verb-Noun` and is not a fastsh built-in.
pub(super) fn should_route(cmd: &str, root: Option<&Path>) -> bool {
    if root.is_some() {
        return false;
    }
    let word = first_word(cmd);
    let Some((verb, noun)) = word.split_once('-') else {
        return false;
    };
    !verb.is_empty()
        && verb.bytes().all(|b| b.is_ascii_alphabetic())
        && noun.starts_with(|c: char| c.is_ascii_alphabetic())
        && noun.bytes().all(|b| b.is_ascii_alphanumeric())
        && !is_builtin_name(word)
}

/// Runs `cmd` as Windows PowerShell 5.1 source. `Ok(None)` means a program of that name
/// exists in `cwd` or on PATH, so the normal path runs it. Without PowerShell on the host the
/// result is the lookup's own "command not found" (127).
pub(super) async fn run(
    cmd: &str,
    cwd: &Path,
    extra_env: Option<&HashMap<OsString, OsString>>,
    ephemeral: bool,
    start: Instant,
    timeout_ms: Option<u64>,
    cancel: Option<&CancelHandle>,
) -> anyhow::Result<Option<RunOutput>> {
    let env = merged_env(extra_env);
    let lookup = {
        let cwd = cwd.to_path_buf();
        let word = first_word(cmd).to_string();
        move |env: &Env| match runner_win::resolve_executable(OsStr::new(&word), &cwd, env) {
            Ok(_) => Lookup::Decline,
            Err(msg) => powershell_exe().map_or_else(|| Lookup::failed(msg), Lookup::Exe),
        }
    };
    let args = ["-NoProfile", "-NonInteractive", "-Command"]
        .map(OsString::from)
        .into_iter()
        .chain([OsString::from(format!("{UTF8_STDOUT}{cmd}"))])
        .collect();
    let host = ps_host::global().filter(|_| extra_env.is_none_or(HashMap::is_empty));
    let script = cmd.to_string();
    let exec = move |exe: &Path, args: &[OsString], cwd: &Path, env: &HashMap<OsString, OsString>, deadline: Option<Instant>, abort: &AtomicBool, event: Option<&runner_win::OwnedHandle>| {
        host.and_then(|h| h.run(&script, cwd, deadline, abort)).map_or_else(
            || runner_win::run_external::<std::io::Empty>(exe, args, cwd, env, None, deadline, abort, event),
            Ok,
        )
    };
    run_boundary_via(
        exec,
        lookup,
        args,
        std::borrow::Cow::Owned(env),
        cwd.to_path_buf(),
        Some(cwd.to_path_buf()),
        ephemeral,
        start,
        timeout_ms,
        cancel,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::{canonicalize_clean, run_command, run_command_with_root};
    use crate::workspace_cache;
    use std::fs;

    #[test]
    fn should_route_table() {
        for routed in [
            "Get-ChildItem | Select -First 2",
            "  Get-Item x",
            "Get-Thing",
            "Write-Output hi && echo done",
        ] {
            assert!(should_route(routed, None), "{routed}");
        }
        for plain in [
            "echo hi; Get-ChildItem",
            "my_tool-x",
            "ls -la",
            "Get-Child-Item",
            "-Get",
            "git",
        ] {
            assert!(!should_route(plain, None), "{plain}");
        }
        assert!(!should_route("Get-ChildItem", Some(Path::new("C:/root"))));
    }

    #[tokio::test]
    async fn existing_program_declines_the_route() {
        let dir = std::env::temp_dir().join(format!("fastsh ps5 {}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Get-Thing.cmd"), "@echo hi\r\n").unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        let out = run_command("Get-Thing", Some(&cwd), None).await.unwrap();
        assert_eq!(
            (out.stdout.trim(), out.exit_code),
            ("hi", 0),
            "{}",
            out.stderr
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn batch_routes_report_stdout_stderr_and_exit_per_job() {
        let job = |id: &str, cmd: &str, after: &[&str]| crate::shell::BatchJob {
            id: Some(id.to_string()),
            cmd: cmd.to_string(),
            cwd: None,
            timeout_ms: None,
            after: after.iter().map(|s| s.to_string()).collect(),
            after_any: Vec::new(),
        };
        let absent = std::env::temp_dir().join(format!("fastsh-absent-{}", std::process::id()));
        let jobs = vec![
            job("a", "Write-Output x", &[]),
            job("b", &format!("Get-Item '{}'", absent.display()), &[]),
            job("c", "echo \"[$OUT_a]\"", &["a"]),
        ];
        let out = crate::shell::run_batch_with_opts(jobs, Some(2), None, false).await;
        let a = out.results[0].as_ref().unwrap();
        assert_eq!((a.stdout.as_str(), a.exit_code), ("x\r\n", 0), "{}", a.stderr);
        let b = out.results[1].as_ref().unwrap();
        assert_eq!((b.stdout.as_str(), b.exit_code), ("", 1));
        assert!(b.stderr.contains("Cannot find path"), "{}", b.stderr);
        assert_eq!(out.results[2].as_ref().unwrap().stdout, "[x]\n");
    }

    #[tokio::test]
    async fn root_keeps_the_baseline_not_found() {
        let dir = std::env::temp_dir().join(format!("fastsh ps6 {}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let root = canonicalize_clean(&dir).unwrap();
        let out = run_command_with_root("Get-ChildItem", None, None, Some(&root))
            .await
            .unwrap();
        assert_eq!(out.exit_code, 127);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn c1p_routed_command_invalidates_the_cwd_tree() {
        let dir = std::env::temp_dir().join(format!("fastsh c1p {}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        let data = dir.join("sub").join("data.txt");
        fs::write(&data, "initial_old\n").unwrap();
        let clean = canonicalize_clean(&dir).unwrap();
        let data_clean = canonicalize_clean(&data).unwrap();
        let cwd = clean.to_string_lossy().into_owned();

        let prime = run_command("rg initial_old .", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(prime.exit_code, 0, "{}", prime.stderr);
        assert!(workspace_cache::global()
            .get_cached_bytes(&data_clean)
            .is_some());

        let out = run_command("Write-Output x", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(
            (out.stdout.trim(), out.exit_code),
            ("x", 0),
            "{}",
            out.stderr
        );
        assert!(workspace_cache::global()
            .get_cached_bytes(&data_clean)
            .is_none());

        workspace_cache::global().unwatch_root(&clean);
        let _ = fs::remove_dir_all(&dir);
    }
}
