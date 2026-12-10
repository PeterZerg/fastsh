use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::boundary::{insert_ci, merged_env, run_boundary, Lookup};
use super::{CancelHandle, RunOutput};

const SCRIPT_VAR: &str = "FASTSH_SCRIPT";
macro_rules! check {
    () => {
        r#""$BASH" --noprofile --norc -O extglob -n -c "$FASTSH_SCRIPT""#
    };
}

/// Fast path: the script is parsed whole as a function body inside the running bash, which
/// defines a function and runs nothing. A script that fails there is checked again by the
/// authoritative `bash -n` child, whose status and message are the result; the EXIT trap does the
/// same when bash dies while parsing the body.
const WRAPPER: &str = concat!(
    "shopt -s extglob; trap 'trap - EXIT; ",
    check!(),
    " || exit $?' EXIT; ",
    r#"eval "__fastsh() { :"$'\n'"$FASTSH_SCRIPT"$'\n'"}" 2>/dev/null || { trap - EXIT; "#,
    check!(),
    " || exit $?; }; ",
    r#"trap - EXIT; shopt -u extglob; unset -f __fastsh; eval "$FASTSH_SCRIPT""#
);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Engine {
    Off,
    Bash(PathBuf),
    /// `FASTSH_BASH` names a file that does not exist.
    Missing(PathBuf),
}

/// Picks the bash used for syntax fastsh cannot run. Explicit paths only: never PATH, never WSL.
pub(super) fn select(
    get: impl Fn(&str) -> Option<OsString>,
    exists: impl Fn(&Path) -> bool,
) -> Engine {
    if let Some(v) = get("FASTSH_BASH") {
        if v == OsStr::new("none") {
            return Engine::Off;
        }
        let p = PathBuf::from(v);
        return if exists(&p) {
            Engine::Bash(p)
        } else {
            Engine::Missing(p)
        };
    }
    let claude = get("CLAUDE_CODE_GIT_BASH_PATH").map(PathBuf::from);
    let program_files = get("ProgramFiles").map(|d| Path::new(&d).join("Git/bin/bash.exe"));
    [claude, program_files]
        .into_iter()
        .flatten()
        .find(|p| exists(p))
        .map_or(Engine::Off, Engine::Bash)
}

pub(super) fn current() -> Engine {
    select(|k| std::env::var_os(k), |p| p.is_file())
}

#[cfg(test)]
thread_local! {
    static FALLBACK_LAUNCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn fallback_launches() -> usize {
    FALLBACK_LAUNCHES.with(|n| n.get())
}

#[cfg(test)]
pub(super) fn reset_fallback_launches() {
    FALLBACK_LAUNCHES.with(|n| n.set(0));
}

/// Runs `cmd` unchanged in `bash`; a script that fails `bash -n` runs nothing.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run(
    bash: PathBuf,
    cmd: &str,
    cwd: &Path,
    extra_env: Option<&HashMap<OsString, OsString>>,
    ephemeral: bool,
    start: Instant,
    timeout_ms: Option<u64>,
    cancel: Option<&CancelHandle>,
) -> anyhow::Result<RunOutput> {
    #[cfg(test)]
    FALLBACK_LAUNCHES.with(|n| n.set(n.get() + 1));

    let mut env = merged_env(extra_env);
    insert_ci(&mut env, OsStr::new(SCRIPT_VAR), OsString::from(cmd));
    let args = ["--noprofile", "--norc", "-c", WRAPPER]
        .map(OsString::from)
        .to_vec();
    run_boundary(
        move |_| Lookup::Exe(bash),
        args,
        std::borrow::Cow::Owned(env),
        cwd.to_path_buf(),
        Some(cwd.to_path_buf()),
        ephemeral,
        start,
        timeout_ms,
        cancel,
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("bash fallback declined"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick(vars: &[(&str, &str)], files: &[&str]) -> Engine {
        select(
            |k| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            },
            |p| files.iter().any(|f| Path::new(f) == p),
        )
    }

    const CLAUDE: &str = "C:/c/bash.exe";
    const PF_DIR: &str = "C:/PF";
    const PF: &str = "C:/PF/Git/bin/bash.exe";
    const EXPLICIT: &str = "C:/x/bash.exe";

    #[test]
    fn sel_none_beats_discovery() {
        let vars = [
            ("FASTSH_BASH", "none"),
            ("CLAUDE_CODE_GIT_BASH_PATH", CLAUDE),
            ("ProgramFiles", PF_DIR),
        ];
        assert_eq!(pick(&vars, &[CLAUDE, PF]), Engine::Off);
    }

    #[test]
    fn sel_explicit_path_beats_discovery() {
        let vars = [
            ("FASTSH_BASH", EXPLICIT),
            ("CLAUDE_CODE_GIT_BASH_PATH", CLAUDE),
            ("ProgramFiles", PF_DIR),
        ];
        assert_eq!(
            pick(&vars, &[EXPLICIT, CLAUDE, PF]),
            Engine::Bash(PathBuf::from(EXPLICIT))
        );
    }

    #[test]
    fn sel_missing_explicit_path_does_not_fall_through() {
        let vars = [
            ("FASTSH_BASH", EXPLICIT),
            ("CLAUDE_CODE_GIT_BASH_PATH", CLAUDE),
        ];
        assert_eq!(
            pick(&vars, &[CLAUDE]),
            Engine::Missing(PathBuf::from(EXPLICIT))
        );
    }

    #[test]
    fn sel_missing_claude_path_uses_program_files() {
        let vars = [
            ("CLAUDE_CODE_GIT_BASH_PATH", CLAUDE),
            ("ProgramFiles", PF_DIR),
        ];
        assert_eq!(pick(&vars, &[PF]), Engine::Bash(PathBuf::from(PF)));
    }

    #[test]
    fn sel_nothing_present_is_off() {
        let vars = [
            ("CLAUDE_CODE_GIT_BASH_PATH", CLAUDE),
            ("ProgramFiles", PF_DIR),
        ];
        assert_eq!(pick(&vars, &[]), Engine::Off);
    }

    use std::fs;
    use std::time::Duration;

    use crate::shell::{canonicalize_clean, run_command, run_command_with_root, CancelHandle};
    use crate::workspace_cache;

    static LANE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct Lane(Option<OsString>);

    impl Lane {
        fn set(value: &OsStr) -> Self {
            let prev = std::env::var_os("FASTSH_BASH");
            std::env::set_var("FASTSH_BASH", value);
            Lane(prev)
        }
    }

    impl Drop for Lane {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("FASTSH_BASH", v),
                None => std::env::remove_var("FASTSH_BASH"),
            }
        }
    }

    fn git_bash() -> Option<PathBuf> {
        match select(
            |k| std::env::var_os(k).filter(|_| k != "FASTSH_BASH"),
            |p| p.is_file(),
        ) {
            Engine::Bash(p) => Some(p),
            _ => None,
        }
    }

    /// GB lane. Returns None, and the test passes vacuously, on hosts without Git Bash.
    async fn gb() -> Option<(Lane, tokio::sync::MutexGuard<'static, ()>)> {
        let guard = LANE.lock().await;
        let bash = git_bash()?;
        reset_fallback_launches();
        Some((Lane::set(bash.as_os_str()), guard))
    }

    async fn none_lane() -> (Lane, tokio::sync::MutexGuard<'static, ()>) {
        let guard = LANE.lock().await;
        reset_fallback_launches();
        (Lane::set(OsStr::new("none")), guard)
    }

    fn fx(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fastsh fb {tag} {}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn fb1_for_loop_runs_in_bash() {
        let Some(_lane) = gb().await else { return };
        let out = run_command("for i in 1 2 3; do echo $i; done", None, None)
            .await
            .unwrap();
        assert_eq!((out.stdout.as_str(), out.exit_code), ("1\n2\n3\n", 0));
        assert_eq!(fallback_launches(), 1);
    }

    #[tokio::test]
    async fn fb1_none_lane_keeps_the_parse_error() {
        let _lane = none_lane().await;
        let err = run_command("for i in 1 2 3; do echo $i; done", None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("shell parse error"), "{err}");
        assert_eq!(fallback_launches(), 0);
    }

    #[tokio::test]
    async fn fb2_if_and_fb3_exit_status() {
        let Some(_lane) = gb().await else { return };
        let out = run_command(
            "if [ 1 -eq 1 ]; then echo yes; else echo no; fi",
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.stdout, "yes\n");
        let out = run_command("for i in 1; do exit 3; done", None, None)
            .await
            .unwrap();
        assert_eq!(out.exit_code, 3);
    }

    #[tokio::test]
    async fn fb4_quoted_heredoc_body_is_literal() {
        let Some(_lane) = gb().await else { return };
        let out = run_command(
            "cat <<'EOF'\n${arr[0]} $((1+)) $HOME don't\nEOF",
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.stdout, "${arr[0]} $((1+)) $HOME don't\n");
    }

    #[tokio::test]
    async fn fb5_unquoted_heredoc_expands() {
        let Some(_lane) = gb().await else { return };
        let out = run_command("x=5; cat <<EOF\nv=$x\nEOF", None, None)
            .await
            .unwrap();
        assert_eq!(out.stdout, "v=5\n");
    }

    #[tokio::test]
    async fn hd_c_heredoc_skips_complexity_scan() {
        let Some(_lane) = gb().await else { return };
        let body = format!("{}{}", "a|".repeat(100), "{".repeat(30));
        let out = run_command(&format!("cat <<'EOF'\n{body}\nEOF"), None, None)
            .await
            .unwrap();
        assert_eq!(out.stdout, format!("{body}\n"));
    }

    #[tokio::test]
    async fn fb6_git_commit_with_heredoc_message() {
        let Some(_lane) = gb().await else { return };
        let dir = fx("fb6");
        let empty = dir.join("empty");
        fs::create_dir_all(&empty).unwrap();
        let gitconfig = dir.join("gitconfig");
        fs::write(&gitconfig, "").unwrap();
        let env: HashMap<OsString, OsString> = [
            ("GIT_CONFIG_GLOBAL", s(&gitconfig)),
            ("GIT_CONFIG_NOSYSTEM", "1".into()),
            ("GIT_AUTHOR_NAME", "fx".into()),
            ("GIT_AUTHOR_EMAIL", "fx@example.invalid".into()),
            ("GIT_COMMITTER_NAME", "fx".into()),
            ("GIT_COMMITTER_EMAIL", "fx@example.invalid".into()),
        ]
        .into_iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
        let hooks = s(&empty).replace('\\', "/");
        let cmd = format!(
            "git init -q . && git -c commit.gpgsign=false -c core.hooksPath=\"{hooks}\" commit -q --allow-empty -m \"$(cat <<'EOF'\nsubject\n\nbody ${{PATH}}\nEOF\n)\" && git log -1 --format=%B"
        );
        let out = super::super::exec::run_command_with_root_env_and_files_cancel(
            &cmd,
            Some(&s(&dir)),
            None,
            None,
            Some(&env),
            Vec::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.stdout, "subject\n\nbody ${PATH}\n\n", "{}", out.stderr);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fb8_root_disables_fallback() {
        let Some(_lane) = gb().await else { return };
        let dir = fx("fb8");
        let root = canonicalize_clean(&dir).unwrap();
        let err = run_command_with_root(
            "for i in 1; do echo x > m.txt; done",
            None,
            None,
            Some(&root),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .ends_with("(bash fallback disabled under --root)"),
            "{err}"
        );
        assert!(!dir.join("m.txt").exists());
        assert_eq!(fallback_launches(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_explicit_bash_is_named_in_the_error() {
        let _guard = LANE.lock().await;
        let _lane = Lane::set(OsStr::new("C:/no/such/bash.exe"));
        let err = run_command("for i in 1; do :; done", None, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .ends_with("(FASTSH_BASH not found: C:/no/such/bash.exe)"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn sx_wrapper_contract() {
        let Some(_lane) = gb().await else { return };
        let dir = fx("sx");
        let cwd = s(&dir);

        let out = run_command("echo FIRST > m.txt\nif true; then", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(out.exit_code, 2, "{}", out.stderr);
        assert!(!dir.join("m.txt").exists());

        let out = run_command("echo FIRST\necho \"$(if true; then)\"", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(out.stdout, "");
        assert_ne!(out.exit_code, 0);

        let out = run_command("echo FIRST\ncat <<EOF\n$((1+))\nEOF", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!((out.stdout.as_str(), out.exit_code), ("FIRST\n", 1));

        let out = run_command("shopt -s extglob\nfor i in 1; do echo @(a|b); done", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!((out.stdout.as_str(), out.exit_code), ("@(a|b)\n", 0));

        let env = HashMap::from([(OsString::from("BASH_ENV"), OsString::from("$(echo S >&2)"))]);
        let out = super::super::exec::run_command_with_root_env_and_files_cancel(
            "echo FIRST > m.txt\nif true; then",
            Some(&cwd),
            None,
            None,
            Some(&env),
            Vec::new(),
            None,
        )
        .await
        .unwrap();
        assert!(out.stderr.starts_with('S'), "{}", out.stderr);
        assert_eq!(out.exit_code, 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sx_slow_path_reports_what_bash_n_reports() {
        let Some(_lane) = gb().await else { return };

        let out = run_command("echo FIRST\necho \"$(if true; then)\"", None, None).await.unwrap();
        assert_eq!((out.stdout.as_str(), out.exit_code), ("", 127), "{}", out.stderr);
        assert!(out.stderr.contains("-c: line 2: syntax error near unexpected token"), "{}", out.stderr);

        let out = run_command("echo FIRST\nif true; then", None, None).await.unwrap();
        assert_eq!((out.stdout.as_str(), out.exit_code), ("", 2), "{}", out.stderr);
        assert!(out.stderr.contains("-c: line 3: syntax error: unexpected end of file"), "{}", out.stderr);

        let out = run_command("cat <<EOF\nabc", None, None).await.unwrap();
        assert_eq!((out.stdout.as_str(), out.exit_code), ("abc\n", 0), "{}", out.stderr);

        let out = run_command("echo a \\", None, None).await.unwrap();
        assert_eq!((out.stdout.as_str(), out.exit_code), ("a \\\n", 0), "{}", out.stderr);

        let probe = "for i in 1; do echo [$r][$e][$1]; declare -F __fastsh; echo $?; shopt -q extglob; echo $?; done";
        let out = run_command(probe, None, None).await.unwrap();
        assert_eq!(out.stdout, "[][][]\n1\n1\n", "{}", out.stderr);
    }

    #[tokio::test]
    async fn tr1_script_bytes_survive_transport() {
        let Some(_lane) = gb().await else { return };
        let dir = fx("tr1");
        fs::write(dir.join("a.txt"), "").unwrap();
        let cmd = "for i in 1; do printf '%s\\n' 'a\"b' \"c'd\" 'e\\f' '*' 'ü漢' \"$(printf 'x\\ty')\"; done; exit 7";
        let out = run_command(cmd, Some(&s(&dir)), None).await.unwrap();
        assert_eq!(
            out.stdout, "a\"b\nc'd\ne\\f\n*\nü漢\nx\ty\n",
            "{}",
            out.stderr
        );
        assert_eq!(out.exit_code, 7);
        assert!(!out.stderr.contains("[encoding"), "{}", out.stderr);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn tr2_script_variable_wins_case_insensitively() {
        let Some(_lane) = gb().await else { return };
        let env = HashMap::from([(OsString::from("fastsh_script"), OsString::from("evil"))]);
        let out = super::super::exec::run_command_with_root_env_and_files_cancel(
            "for i in 1 2 3; do echo $i; done",
            None,
            None,
            None,
            Some(&env),
            Vec::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.stdout, "1\n2\n3\n");
    }

    #[tokio::test]
    async fn c1_fallback_invalidates_the_cwd_tree() {
        let Some(_lane) = gb().await else { return };
        let dir = fx("c1");
        fs::create_dir_all(dir.join("sub")).unwrap();
        let data = dir.join("sub").join("data.txt");
        fs::write(&data, "initial_old\n").unwrap();
        let clean = canonicalize_clean(&dir).unwrap();
        let data_clean = canonicalize_clean(&data).unwrap();
        let cwd = s(&clean);

        let prime = run_command("rg initial_old .", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(prime.exit_code, 0, "{}", prime.stderr);
        assert!(workspace_cache::global()
            .get_cached_bytes(&data_clean)
            .is_some());

        run_command("for i in 1; do :; done", Some(&cwd), None)
            .await
            .unwrap();
        assert!(workspace_cache::global()
            .get_cached_bytes(&data_clean)
            .is_none());

        workspace_cache::global().unwatch_root(&clean);
        let _ = fs::remove_dir_all(&dir);
    }

    fn job(id: &str, cmd: &str, after: &[&str], after_any: &[&str]) -> crate::shell::BatchJob {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
        crate::shell::BatchJob {
            id: Some(id.to_string()),
            cmd: cmd.to_string(),
            cwd: None,
            timeout_ms: None,
            after: ids(after),
            after_any: ids(after_any),
        }
    }

    #[tokio::test]
    async fn ep3_fallback_output_feeds_out_and_file_variables() {
        let Some(_lane) = gb().await else { return };
        let jobs = vec![
            job("a", "for i in 1; do echo hello; done", &[], &[]),
            job("b", "echo \"[$OUT_a]\"", &["a"], &[]),
            job("c", "cat \"$FILE_a\"", &["a"], &[]),
        ];
        let out = crate::shell::run_batch_with_opts(jobs, Some(2), None, false).await;
        let stdout = |i: usize| out.results[i].as_ref().unwrap().stdout.clone();
        assert_eq!(stdout(0), "hello\n");
        assert_eq!(stdout(1), "[hello]\n");
        assert_eq!(stdout(2), "hello\n");
        assert_eq!(fallback_launches(), 1);
    }

    #[tokio::test]
    async fn ep4_failed_fallback_skips_after_and_still_feeds_after_any() {
        let Some(_lane) = gb().await else { return };
        let jobs = vec![
            job("p", "for i in 1; do echo out; echo err >&2; exit 3; done", &[], &[]),
            job("s", "echo should_not_run", &["p"], &[]),
            job("t", "echo \"[$OUT_p][$FILE_p]\"", &[], &["p"]),
        ];
        let out = crate::shell::run_batch_with_opts(jobs, Some(2), None, false).await;
        let p = out.results[0].as_ref().unwrap();
        assert_eq!((p.stdout.as_str(), p.stderr.as_str(), p.exit_code), ("out\n", "err\n", 3));
        assert!(out.results[1]
            .as_ref()
            .unwrap_err()
            .contains("skipped: dependency 'p' failed"));
        assert_eq!(out.results[2].as_ref().unwrap().stdout, "[out][]\n");
    }

    const WINPID_SCRIPT: &str = "cat /proc/$$/winpid > p; sleep 30 & cat /proc/$!/winpid >> p; sh -c 'cat /proc/$$/winpid >> p; exec sleep 30'";

    fn pid_alive(pid: &str) -> bool {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }

    fn recorded_pids(dir: &Path) -> Vec<String> {
        fs::read_to_string(dir.join("p"))
            .unwrap()
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    #[tokio::test]
    async fn fb10_timeout_kills_the_whole_tree() {
        let Some(_lane) = gb().await else { return };
        let dir = fx("fb10");
        let start = Instant::now();
        let out = run_command(WINPID_SCRIPT, Some(&s(&dir)), Some(4000))
            .await
            .unwrap();
        assert_eq!(out.exit_code, 124);
        assert!(start.elapsed() < Duration::from_secs(15));
        let pids = recorded_pids(&dir);
        assert_eq!(pids.len(), 3, "{pids:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(pids.iter().all(|p| !pid_alive(p)), "{pids:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fb11_cancel_kills_the_tree_and_pre_cancel_runs_nothing() {
        let Some(_lane) = gb().await else { return };
        let dir = fx("fb11");
        let cancel = CancelHandle::new();
        let later = cancel.clone();
        let watched = dir.clone();
        tokio::spawn(async move {
            while fs::read_to_string(watched.join("p")).map_or(true, |t| t.split_whitespace().count() < 3) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            later.cancel();
        });
        let out = crate::shell::run_command_with_root_cancel(
            WINPID_SCRIPT,
            Some(&s(&dir)),
            None,
            None,
            Some(cancel),
        )
        .await
        .unwrap();
        assert_eq!(out.exit_code, 124);
        let pids = recorded_pids(&dir);
        assert_eq!(pids.len(), 3, "{pids:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(pids.iter().all(|p| !pid_alive(p)), "{pids:?}");

        fs::remove_file(dir.join("p")).unwrap();
        let pre = CancelHandle::new();
        pre.cancel();
        let out = crate::shell::run_command_with_root_cancel(
            WINPID_SCRIPT,
            Some(&s(&dir)),
            None,
            None,
            Some(pre),
        )
        .await
        .unwrap();
        assert_eq!(out.exit_code, 124);
        assert!(!dir.join("p").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
