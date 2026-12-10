use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::exec::direct_run_output;
use super::{CancelHandle, ExecStats, RunOutput};
use crate::{runner_win, workspace_cache};

/// Outcome of the executable lookup that runs inside the boundary's deadline.
pub(super) enum Lookup {
    Exe(PathBuf),
    Fail(i32, String),
    #[allow(dead_code)]
    Decline,
}

pub(super) type Env = Cow<'static, HashMap<OsString, OsString>>;

type Outcome = (i32, String, String);

/// Inserts `key`, removing any existing entry whose name differs only in case.
pub(super) fn insert_ci(env: &mut HashMap<OsString, OsString>, key: &OsStr, val: OsString) {
    let stale = env
        .keys()
        .find(|k| {
            k.to_string_lossy()
                .eq_ignore_ascii_case(&key.to_string_lossy())
        })
        .cloned();
    if let Some(stale) = stale {
        env.remove(&stale);
    }
    env.insert(key.to_owned(), val);
}

pub(super) fn sync_live_env_var(env: &mut HashMap<OsString, OsString>, name: &str) {
    let stale = env
        .keys()
        .find(|k| k.to_string_lossy().eq_ignore_ascii_case(name))
        .cloned();
    if let Some(stale) = stale {
        env.remove(&stale);
    }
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

/// Runs one external process under the shared cancel, timeout, cache-invalidation
/// and decoding rules. `Lookup::Decline` yields `Ok(None)`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_boundary(
    lookup: impl FnOnce() -> Lookup + Send + 'static,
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

    let mut handle = tokio::task::spawn_blocking(move || -> Option<Outcome> {
        let exe = match lookup() {
            Lookup::Exe(p) => p,
            Lookup::Fail(code, msg) => return Some((code, String::new(), format!("{msg}\n"))),
            Lookup::Decline => return None,
        };
        let res = runner_win::run_external::<std::io::Empty>(
            &exe,
            &args,
            &cwd,
            &env,
            None,
            deadline,
            &stats_for_ext.abort_flag,
            abort_ev_for_ext.as_deref(),
        );
        if let Some(root) = &invalidate_root {
            workspace_cache::global().invalidate_tree(root);
        }
        Some(match res {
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
            Done(Result<Option<Outcome>, tokio::task::JoinError>),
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
                    Ok(Ok(done)) => {
                        let (_, out, err) = done.unwrap_or_default();
                        Some((124, out, err))
                    }
                    Ok(Err(join_err)) => return Err(join_err.into()),
                    Err(_elapsed) => Some((124, String::new(), String::new())),
                }
            }
        }
    };
    let Some((exit_code, stdout, stderr)) = joined else {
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

    fn missing() -> Lookup {
        Lookup::Fail(127, "nonexistent_zz: command not found".to_string())
    }

    async fn run(
        lookup: impl FnOnce() -> Lookup + Send + 'static,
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

    #[tokio::test]
    async fn bd1_pre_cancelled_is_124_before_lookup() {
        let cancel = CancelHandle::new();
        cancel.cancel();
        let out = run(missing, None, Some(&cancel)).await.unwrap().unwrap();
        assert_eq!(out.exit_code, 124);
    }

    #[tokio::test]
    async fn bd2_zero_timeout_is_124() {
        let out = run(missing, Some(0), None).await.unwrap().unwrap();
        assert_eq!(out.exit_code, 124);
        assert!(out.timed_out);
    }

    #[tokio::test]
    async fn bd3_decline_yields_none() {
        assert!(run(|| Lookup::Decline, None, None).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn failed_lookup_reports_code_and_message() {
        let out = run(missing, None, None).await.unwrap().unwrap();
        assert_eq!(out.exit_code, 127);
        assert_eq!(out.stderr, "nonexistent_zz: command not found\n");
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
