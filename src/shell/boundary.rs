use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::exec::direct_run_output;
use super::{CancelHandle, ExecStats, RunOutput};
use crate::{runner_win, workspace_cache};

/// Outcome of the executable lookup that runs inside the boundary's deadline.
pub(super) enum Lookup {
    Exe(PathBuf),
    Fail(i32, String),
    Decline,
}

impl Lookup {
    /// A failed lookup: "command not found" exits 127, any other error exits 1.
    pub(super) fn failed(msg: String) -> Self {
        let code = if msg.contains("command not found") { 127 } else { 1 };
        Self::Fail(code, msg)
    }
}

pub(super) type Env = Cow<'static, HashMap<OsString, OsString>>;

type Outcome = (i32, String, String);

enum Worker {
    Declined,
    Done(Outcome),
}

/// Inserts `key`, removing any existing entry whose name differs only in case.
pub(super) fn insert_ci(env: &mut HashMap<OsString, OsString>, key: &OsStr, val: OsString) {
    let name = key.to_string_lossy();
    env.retain(|k, _| !k.to_string_lossy().eq_ignore_ascii_case(&name));
    env.insert(key.to_owned(), val);
}

pub(super) fn sync_live_env_var(env: &mut HashMap<OsString, OsString>, name: &str) {
    env.retain(|k, _| !k.to_string_lossy().eq_ignore_ascii_case(name));
    if let Some(live) = std::env::var_os(name) {
        env.insert(OsString::from(name), live);
    }
}

/// Process environment snapshot with live fastsh switches and `extra` applied.
pub(super) fn merged_env(
    extra: Option<&HashMap<OsString, OsString>>,
) -> HashMap<OsString, OsString> {
    let mut env = runner_win::cached_process_env();
    if std::env::var_os("FASTSH_NO_BUILTIN").is_some() {
        sync_live_env_var(&mut env, "FASTSH_NO_BUILTIN");
    }
    sync_live_env_var(&mut env, "FASTSH_FALLBACK_ENCODING");
    for (k, v) in extra.into_iter().flatten() {
        insert_ci(&mut env, k, v.clone());
    }
    env
}

#[allow(clippy::too_many_arguments)]
fn spawn_and_wait(
    exe: &Path,
    args: &[OsString],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    deadline: Option<Instant>,
    abort: &AtomicBool,
    abort_event: Option<&runner_win::OwnedHandle>,
) -> Result<runner_win::ExternalResult, String> {
    runner_win::run_external::<std::io::Empty>(exe, args, cwd, env, None, deadline, abort, abort_event)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_boundary(
    lookup: impl FnOnce(&Env) -> Lookup + Send + 'static,
    args: Vec<OsString>,
    env: Env,
    cwd: PathBuf,
    invalidate_root: Option<PathBuf>,
    ephemeral: bool,
    start: Instant,
    timeout_ms: Option<u64>,
    cancel: Option<&CancelHandle>,
) -> anyhow::Result<Option<RunOutput>> {
    run_boundary_via(spawn_and_wait, lookup, args, env, cwd, invalidate_root, ephemeral, start, timeout_ms, cancel).await
}

/// Runs one external process under the shared cancel, timeout, cache-invalidation
/// and decoding rules. `lookup` sees the same `env` the child is spawned with;
/// `Lookup::Decline` yields `Ok(None)`. The deadline is `start + timeout_ms`
/// for every caller, and `exec` (`runner_win::run_external` unless a caller supplies its own)
/// must re-check the deadline and the abort flag right before it creates a process,
/// so a lookup that outlives a 124 starts nothing.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_boundary_via(
    exec: impl FnOnce(
            &Path,
            &[OsString],
            &Path,
            &HashMap<OsString, OsString>,
            Option<Instant>,
            &AtomicBool,
            Option<&runner_win::OwnedHandle>,
        ) -> Result<runner_win::ExternalResult, String>
        + Send
        + 'static,
    lookup: impl FnOnce(&Env) -> Lookup + Send + 'static,
    args: Vec<OsString>,
    env: Env,
    cwd: PathBuf,
    invalidate_root: Option<PathBuf>,
    ephemeral: bool,
    start: Instant,
    timeout_ms: Option<u64>,
    cancel: Option<&CancelHandle>,
) -> anyhow::Result<Option<RunOutput>> {
    let stats = Arc::new(ExecStats::default());
    stats.used_external.store(true, Ordering::Relaxed);

    if cancel.is_some_and(CancelHandle::is_cancelled) {
        return Ok(Some(direct_run_output(
            start,
            124,
            String::new(),
            String::new(),
            &stats,
        )));
    }
    if timeout_ms == Some(0) {
        stats.timed_out.store(true, Ordering::Release);
        stats.abort_flag.store(true, Ordering::Release);
        return Ok(Some(direct_run_output(
            start,
            124,
            String::new(),
            String::new(),
            &stats,
        )));
    }

    let watch = cancel.is_some() || timeout_ms.is_some();
    let abort_event = if watch {
        runner_win::create_manual_reset_event().ok().map(Arc::new)
    } else {
        None
    };
    let deadline = timeout_ms.map(|ms| start + Duration::from_millis(ms));
    let stats_for_ext = stats.clone();
    let abort_ev_for_ext = abort_event.clone();

    let mut handle = tokio::task::spawn_blocking(move || -> Worker {
        let exe = match lookup(&env) {
            Lookup::Exe(p) => p,
            Lookup::Fail(code, msg) => {
                return Worker::Done((code, String::new(), format!("{msg}\n")))
            }
            Lookup::Decline => return Worker::Declined,
        };
        let res = exec(
            &exe,
            &args,
            &cwd,
            &env,
            deadline,
            &stats_for_ext.abort_flag,
            abort_ev_for_ext.as_deref(),
        );
        if let Some(root) = &invalidate_root {
            workspace_cache::global().invalidate_tree(root);
        }
        Worker::Done(match res {
            Ok(ext) => {
                if ext.reaped_helpers > 0 {
                    stats_for_ext
                        .reaped_helpers
                        .fetch_add(ext.reaped_helpers, Ordering::Relaxed);
                }
                if ext.timed_out {
                    stats_for_ext.timed_out.store(true, Ordering::Relaxed);
                }
                let pref = crate::encoding::fallback_preference_from_env_map(None);
                let (dec_out, raw_bin) = crate::encoding::decode_vec_smart_preserving_binary(
                    ext.stdout, pref, true, ephemeral,
                );
                if let Ok(mut g) = stats_for_ext.raw_stdout_bytes.lock() {
                    *g = raw_bin;
                }
                let dec_err = crate::encoding::decode_vec_smart(ext.stderr, pref, true);
                let lost = dec_out.invalid_sequences + dec_err.invalid_sequences;
                if lost > 0 {
                    stats_for_ext
                        .lossy_replacements
                        .fetch_add(lost, Ordering::Relaxed);
                }
                (ext.exit_code, dec_out.text, dec_err.text)
            }
            Err(msg) => (1, String::new(), format!("{msg}\n")),
        })
    });

    let joined = if !watch {
        handle
            .await
            .map_err(|e| anyhow::anyhow!("direct external task failed: {e}"))?
    } else {
        enum RaceOutcome {
            Done(Result<Worker, tokio::task::JoinError>),
            Cancelled,
            TimedOut,
        }
        let cancel_fut = async {
            match cancel {
                Some(c) => c.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let timeout_fut = async {
            match timeout_ms {
                Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                None => std::future::pending::<()>().await,
            }
        };
        let outcome = tokio::select! {
            res = &mut handle => RaceOutcome::Done(res),
            _ = cancel_fut => RaceOutcome::Cancelled,
            _ = timeout_fut => RaceOutcome::TimedOut,
        };
        match outcome {
            RaceOutcome::Done(res) => {
                res.map_err(|e| anyhow::anyhow!("direct external task failed: {e}"))?
            }
            aborted @ (RaceOutcome::Cancelled | RaceOutcome::TimedOut) => {
                if matches!(aborted, RaceOutcome::TimedOut) {
                    stats.timed_out.store(true, Ordering::Release);
                }
                stats.abort_flag.store(true, Ordering::Release);
                if let Some(ref ev) = abort_event {
                    runner_win::signal_event(ev);
                }
                match tokio::time::timeout(Duration::from_millis(120), &mut handle).await {
                    Ok(Ok(Worker::Done((_, out, err)))) => Worker::Done((124, out, err)),
                    Ok(Ok(Worker::Declined)) | Err(_) => {
                        Worker::Done((124, String::new(), String::new()))
                    }
                    Ok(Err(join_err)) => return Err(join_err.into()),
                }
            }
        }
    };
    let Worker::Done((exit_code, stdout, stderr)) = joined else {
        return Ok(None);
    };

    let exit_code =
        if stats.timed_out.load(Ordering::Relaxed) || stats.abort_flag.load(Ordering::Relaxed) {
            124
        } else {
            exit_code
        };
    Ok(Some(direct_run_output(
        start, exit_code, stdout, stderr, &stats,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn missing(_: &Env) -> Lookup {
        Lookup::failed("nonexistent_zz: command not found".to_string())
    }

    async fn run(
        lookup: impl FnOnce(&Env) -> Lookup + Send + 'static,
        timeout_ms: Option<u64>,
        cancel: Option<&CancelHandle>,
    ) -> anyhow::Result<Option<RunOutput>> {
        run_boundary(
            lookup,
            Vec::new(),
            Cow::Owned(HashMap::new()),
            std::env::temp_dir(),
            None,
            false,
            Instant::now(),
            timeout_ms,
            cancel,
        )
        .await
    }

    fn tripwire() -> (Arc<std::sync::atomic::AtomicBool>, impl FnOnce(&Env) -> Lookup + Send) {
        let hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = hit.clone();
        (hit, move |_: &Env| {
            seen.store(true, Ordering::SeqCst);
            Lookup::Decline
        })
    }

    #[tokio::test]
    async fn bd1_pre_cancelled_is_124_before_lookup() {
        let cancel = CancelHandle::new();
        cancel.cancel();
        let (hit, lookup) = tripwire();
        let out = run(lookup, None, Some(&cancel)).await.unwrap().unwrap();
        assert_eq!(out.exit_code, 124);
        assert!(!hit.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn bd2_zero_timeout_is_124_before_lookup() {
        let (hit, lookup) = tripwire();
        let out = run(lookup, Some(0), None).await.unwrap().unwrap();
        assert_eq!(out.exit_code, 124);
        assert!(out.timed_out);
        assert!(!hit.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn bd3_decline_yields_none_with_and_without_a_timeout() {
        assert!(run(|_| Lookup::Decline, None, None).await.unwrap().is_none());
        assert!(run(|_| Lookup::Decline, Some(5_000), None)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn bd5_no_child_starts_after_the_deadline_passed_during_lookup() {
        let marker = std::env::temp_dir().join(format!("fastsh_bd5_{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let env = merged_env(None);
        let comspec = runner_win::resolve_executable(OsStr::new("cmd"), &std::env::temp_dir(), &env).unwrap();
        let name = marker.file_name().unwrap().to_string_lossy().into_owned();
        let args = vec![OsString::from("/c"), OsString::from(format!("echo x>{name}"))];
        let out = run_boundary(
            move |_: &Env| {
                std::thread::sleep(Duration::from_millis(400));
                Lookup::Exe(comspec)
            },
            args,
            Cow::Owned(env),
            std::env::temp_dir(),
            None,
            false,
            Instant::now(),
            Some(100),
            None,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out.exit_code, 124);
        assert!(out.timed_out);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn failed_lookup_reports_code_and_message() {
        let out = run(missing, None, None).await.unwrap().unwrap();
        assert_eq!(out.exit_code, 127);
        assert_eq!(out.stderr, "nonexistent_zz: command not found\n");
    }

    #[test]
    fn insert_ci_removes_every_differently_cased_alias() {
        let mut env = HashMap::from([
            (OsString::from("Path"), OsString::from("1")),
            (OsString::from("PATH"), OsString::from("2")),
            (OsString::from("other"), OsString::from("3")),
        ]);
        insert_ci(&mut env, OsStr::new("path"), OsString::from("X"));
        assert_eq!(env.len(), 2);
        assert_eq!(env[OsStr::new("path")], "X");
    }

    #[test]
    fn bd4_extra_env_replaces_path_case_insensitively() {
        let extra = HashMap::from([(OsString::from("path"), OsString::from("X"))]);
        let env = merged_env(Some(&extra));
        let paths: Vec<_> = env
            .iter()
            .filter(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case("PATH"))
            .collect();
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].1, "X");
    }
}
