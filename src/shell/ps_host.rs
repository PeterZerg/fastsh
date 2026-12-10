use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use super::ps_route::powershell_exe;
use crate::runner_win::{
    self, ChildHooks, ChildMode, ExternalResult, ManagedChild, OwnedHandle, PipeSink,
    MAX_PIPE_CAPTURE_BYTES,
};

const BOOTSTRAP: &str = include_str!("ps_host.ps1");
const IDLE: Duration = Duration::from_secs(600);
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(10);
const KILL_WAIT: Duration = Duration::from_millis(500);
const MAX_REQUEST_BYTES: usize = 48 * 1024;
const MARK: u8 = 0x1e;
const SEP: u8 = 0x1f;
const DECLINED: i32 = -1;

static GLOBAL: OnceLock<PsHost> = OnceLock::new();

/// Turns the warm host on for this process. The CLI never calls this: a one-shot process would pay
/// for a resident host it cannot reuse.
pub(crate) fn enable() {
    GLOBAL.get_or_init(|| PsHost::new(IDLE));
}

pub(super) fn global() -> Option<&'static PsHost> {
    GLOBAL.get()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct State {
    out: Vec<u8>,
    err: Vec<u8>,
    exit_code: i32,
    done: bool,
    closing: bool,
    busy: bool,
    last_used: Instant,
}

struct Shared {
    st: Mutex<State>,
    cv: Condvar,
}

struct Live {
    stdin: OwnedHandle,
    job: Arc<OwnedHandle>,
    shared: Arc<Shared>,
}

enum Verdict {
    Complete { out_end: usize, err_end: usize, code: i32, closing: bool },
    Exited,
    Aborted,
    Overflow,
}

impl Live {
    fn spawn(idle: Duration) -> Result<Self, String> {
        let exe = powershell_exe().ok_or("powershell.exe not found")?;
        let args = [
            "-NoProfile",
            "-NonInteractive",
            "-NoLogo",
            "-InputFormat",
            "Text",
            "-OutputFormat",
            "Text",
            "-Command",
            BOOTSTRAP,
        ]
        .map(OsString::from);
        let mut child =
            ManagedChild::spawn(&exe, &args, &std::env::temp_dir(), &runner_win::cached_process_env())?;
        let job = child.job().clone();
        let stdin = child.take_stdin_write().ok_or("no stdin pipe")?;
        let shared = Arc::new(Shared {
            st: Mutex::new(State {
                out: Vec::new(),
                err: Vec::new(),
                exit_code: 0,
                done: false,
                closing: false,
                busy: false,
                last_used: Instant::now(),
            }),
            cv: Condvar::new(),
        });

        let pump = shared.clone();
        thread::spawn(move || {
            let sink = |to_err: bool| {
                let sh = pump.clone();
                PipeSink::stream(move |chunk: &[u8]| {
                    let mut st = lock(&sh.st);
                    if to_err { st.err.extend_from_slice(chunk) } else { st.out.extend_from_slice(chunk) }
                    sh.cv.notify_all();
                })
            };
            let (mut so, mut se) = (sink(false), sink(true));
            let abort = AtomicBool::new(false);
            let outcome = child.drive(
                ChildMode::Session,
                &mut so,
                &mut se,
                None,
                (&abort, None),
                ChildHooks::default(),
            );
            drop(child);
            let mut st = lock(&pump.st);
            st.exit_code = outcome.exit_code;
            st.done = true;
            pump.cv.notify_all();
        });

        let watch = shared.clone();
        let watched_job = job.clone();
        thread::spawn(move || {
            let mut st = lock(&watch.st);
            while !st.done {
                let idle_for = st.last_used.elapsed();
                if !st.busy && idle_for >= idle {
                    runner_win::terminate_job(&watched_job, 1);
                    return;
                }
                let wait = if st.busy { idle } else { idle - idle_for };
                st = watch.cv.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0;
            }
        });

        let live = Self { stdin, job, shared };
        let ready = [MARK, b'r', b'e', b'a', b'd', b'y', MARK];
        let started = Instant::now();
        let mut st = lock(&live.shared.st);
        while !st.out.starts_with(&ready) {
            if st.done || started.elapsed() > READY_TIMEOUT {
                drop(st);
                live.kill();
                return Err("PowerShell host did not become ready".into());
            }
            st = live.shared.cv.wait_timeout(st, POLL).unwrap_or_else(|e| e.into_inner()).0;
        }
        st.out.drain(..ready.len());
        st.last_used = Instant::now();
        drop(st);
        Ok(live)
    }

    fn alive(&self) -> bool {
        let st = lock(&self.shared.st);
        !st.done && !st.closing
    }

    fn kill(&self) {
        runner_win::terminate_job(&self.job, 124);
        let mut st = lock(&self.shared.st);
        let started = Instant::now();
        while !st.done && started.elapsed() < KILL_WAIT {
            st = self.shared.cv.wait_timeout(st, POLL).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Sends one request and waits for its frame. `None` means the host never started the command
    /// (syntax error, missing directory, dead pipe), so the caller may run it elsewhere.
    fn exchange(
        &self,
        cmd: &str,
        cwd: &Path,
        deadline: Option<Instant>,
        abort: &AtomicBool,
    ) -> Option<ExternalResult> {
        let nonce = random_hex();
        let line = format!("{nonce} {} {}\n", base64(cwd.to_string_lossy().as_bytes()), base64(cmd.as_bytes()));
        if line.len() > MAX_REQUEST_BYTES {
            return None;
        }
        {
            let mut st = lock(&self.shared.st);
            st.out.clear();
            st.err.clear();
            st.busy = true;
        }
        if runner_win::write_all_handle(&self.stdin, line.as_bytes()).is_err() {
            self.kill();
            return None;
        }
        let frame = |tail: &[u8]| [&[MARK][..], nonce.as_bytes(), tail].concat();
        let (begin, out_frame, err_frame) = (frame(&[b'b', MARK]), frame(&[SEP]), frame(&[MARK]));
        let mut st = lock(&self.shared.st);
        let verdict = loop {
            if let (Some(o), Some(e)) = (find(&st.out, &out_frame), find(&st.err, &err_frame)) {
                let tail = &st.out[o + out_frame.len()..];
                if let Some(end) = tail.iter().position(|&b| b == MARK) {
                    let digits = std::str::from_utf8(&tail[..end]).unwrap_or("");
                    let closing = digits.ends_with('x');
                    let code = digits.trim_end_matches('x').parse().unwrap_or(1);
                    break Verdict::Complete { out_end: o, err_end: e, code, closing };
                }
            }
            if st.done {
                break Verdict::Exited;
            }
            if abort.load(Ordering::Acquire) || deadline.is_some_and(|d| Instant::now() >= d) {
                break Verdict::Aborted;
            }
            if st.out.len().max(st.err.len()) > MAX_PIPE_CAPTURE_BYTES {
                break Verdict::Overflow;
            }
            st = self.shared.cv.wait_timeout(st, POLL).unwrap_or_else(|e| e.into_inner()).0;
        };
        let body = find(&st.out, &begin).map_or(0, |b| b + begin.len());
        let result = match verdict {
            Verdict::Complete { code: DECLINED, .. } => None,
            Verdict::Complete { out_end, err_end, code, closing } => {
                st.closing = closing;
                Some(ExternalResult {
                    stdout: st.out[body..out_end].to_vec(),
                    stderr: st.err[..err_end].to_vec(),
                    exit_code: code,
                    reaped_helpers: 0,
                    timed_out: false,
                })
            }
            Verdict::Exited => find(&st.out, &begin).map(|_| ExternalResult {
                stdout: st.out[body..].to_vec(),
                stderr: std::mem::take(&mut st.err),
                exit_code: st.exit_code,
                reaped_helpers: 0,
                timed_out: false,
            }),
            Verdict::Aborted | Verdict::Overflow => {
                let aborted = matches!(verdict, Verdict::Aborted);
                drop(st);
                self.kill();
                st = lock(&self.shared.st);
                let mut stderr = std::mem::take(&mut st.err);
                if !aborted {
                    stderr.extend_from_slice(b"\n[output exceeded the capture limit; PowerShell host stopped]\n");
                }
                Some(ExternalResult {
                    stdout: st.out.get(body..).unwrap_or_default().to_vec(),
                    stderr,
                    exit_code: if aborted { 124 } else { 1 },
                    reaped_helpers: 0,
                    timed_out: aborted,
                })
            }
        };
        st.busy = false;
        st.last_used = Instant::now();
        self.shared.cv.notify_all();
        result
    }
}

/// One resident Windows PowerShell 5.1 per process, spawned in the background after the first
/// routed cmdlet. Requests are serialized; a busy, missing or failed host means the caller runs
/// the one-shot path.
pub(super) struct PsHost {
    inner: Arc<Inner>,
}

struct Inner {
    slot: Mutex<Option<Live>>,
    spawning: AtomicBool,
    retry_at: Mutex<Option<Instant>>,
    idle: Duration,
}

impl PsHost {
    pub(super) fn new(idle: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                slot: Mutex::new(None),
                spawning: AtomicBool::new(false),
                retry_at: Mutex::new(None),
                idle,
            }),
        }
    }

    /// Runs `cmd` in the resident host. `None` means nothing ran and the one-shot path must.
    pub(super) fn run(
        &self,
        cmd: &str,
        cwd: &Path,
        deadline: Option<Instant>,
        abort: &AtomicBool,
    ) -> Option<ExternalResult> {
        let mut slot = self.inner.slot.try_lock().ok()?;
        if slot.as_ref().is_some_and(|l| !l.alive()) {
            *slot = None;
        }
        let Some(live) = slot.as_ref() else {
            drop(slot);
            self.spawn_in_background();
            return None;
        };
        let result = live.exchange(cmd, cwd, deadline, abort);
        if !live.alive() {
            *slot = None;
        }
        result
    }

    fn spawn_in_background(&self) {
        let inner = self.inner.clone();
        if inner.spawning.swap(true, Ordering::AcqRel) {
            return;
        }
        if lock(&inner.retry_at).is_some_and(|t| Instant::now() < t) {
            inner.spawning.store(false, Ordering::Release);
            return;
        }
        thread::spawn(move || {
            match Live::spawn(inner.idle) {
                Ok(live) => *lock(&inner.slot) = Some(live),
                Err(_) => *lock(&inner.retry_at) = Some(Instant::now() + RETRY_AFTER_FAILURE),
            }
            inner.spawning.store(false, Ordering::Release);
        });
    }

    #[cfg(test)]
    pub(super) fn warm_up(&self) {
        self.spawn_in_background();
        while self.inner.spawning.load(Ordering::Acquire) {
            thread::sleep(POLL);
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn random_hex() -> String {
    use windows_sys::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
    let mut bytes = [0u8; 16];
    let status = unsafe {
        BCryptGenRandom(std::ptr::null_mut(), bytes.as_mut_ptr(), bytes.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
    };
    assert!(status >= 0, "BCryptGenRandom failed: {status:#x}");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |acc, (i, b)| acc | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn host(idle: Duration) -> PsHost {
        let h = PsHost::new(idle);
        h.warm_up();
        h
    }

    fn at(h: &PsHost, cmd: &str, cwd: &Path) -> Option<ExternalResult> {
        h.run(cmd, cwd, None, &AtomicBool::new(false))
    }

    fn go(h: &PsHost, cmd: &str) -> ExternalResult {
        at(h, cmd, &std::env::temp_dir()).unwrap_or_else(|| panic!("host declined {cmd:?}"))
    }

    fn text(b: &[u8]) -> String {
        String::from_utf8_lossy(b).into_owned()
    }

    fn pid_of(h: &PsHost) -> u32 {
        text(&go(h, "$PID").stdout).trim().parse().unwrap()
    }

    fn pid_alive(pid: u32) -> bool {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = crate::shell::canonicalize_clean(&std::env::temp_dir()).unwrap().join(format!("fastsh psh {tag} {}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn base64_matches_the_standard_alphabet() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64("\u{fc}\u{6f22}".as_bytes()), "w7zmvKI=");
    }

    #[test]
    fn ph1_exit_policy_and_isolated_state() {
        let h = host(IDLE);
        let dir = scratch("ph1");
        let absent = dir.join("absent");
        let r = go(&h, &format!("Get-Item '{}'", absent.display()));
        assert_eq!((r.stdout.as_slice(), r.exit_code), (&b""[..], 1));
        assert!(text(&r.stderr).contains("Cannot find path"), "{}", text(&r.stderr));

        let r = go(&h, "Write-Output s; cmd /c exit 7; Write-Output ok");
        assert_eq!((text(&r.stdout).as_str(), r.exit_code), ("s\r\nok\r\n", 0));
        let r = go(&h, "Write-Output s; cmd /c exit 7");
        assert_eq!((text(&r.stdout).as_str(), r.exit_code), ("s\r\n", 1));
        let r = go(&h, "Get-Item absent; Write-Output ok");
        assert_eq!((text(&r.stdout).as_str(), r.exit_code), ("ok\r\n", 0));
        assert!(!r.stderr.is_empty());

        go(&h, "$global:fsq = 1; $env:FS_PSH_LEAK = '1'; function global:fsf { 1 }; Set-Alias fsa Get-Date -Scope Global");
        let r = go(&h, "\"[$fsq][$env:FS_PSH_LEAK][$(Get-Command fsf -ErrorAction Ignore)][$(Get-Command fsa -ErrorAction Ignore)]\"");
        assert_eq!(text(&r.stdout), "[][][][]\r\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ph2_utf8_bytes_cwd_per_request_and_large_output() {
        let h = host(IDLE);
        let r = go(&h, "Write-Output (\"\u{fc}\" + [char]0x6F22); [Console]::Error.WriteLine(\"\u{fc}\" + [char]0x6F22)");
        assert_eq!(r.stdout, [0xC3, 0xBC, 0xE6, 0xBC, 0xA2, 0x0D, 0x0A]);
        assert_eq!(r.stderr, [0xC3, 0xBC, 0xE6, 0xBC, 0xA2, 0x0D, 0x0A]);
        assert!(!text(&r.stderr).contains("CLIXML"));

        let (a, b) = (scratch("ph2a"), scratch("ph2 b"));
        for dir in [&a, &b, &a] {
            let r = at(&h, "(Get-Location).Path; [IO.Directory]::GetCurrentDirectory()", dir).unwrap();
            let want = format!("{0}\r\n{0}\r\n", dir.display());
            assert_eq!(text(&r.stdout), want);
        }

        let r = go(&h, "1..20000 | ForEach-Object { \"line $_\" }");
        let out = text(&r.stdout);
        assert_eq!(out.lines().count(), 20000);
        assert!(out.ends_with("line 20000\r\n"));
        let _ = (fs::remove_dir_all(&a), fs::remove_dir_all(&b));
    }

    #[test]
    fn ph3_forged_frames_in_output_do_not_end_a_request() {
        let h = host(IDLE);
        let zeros = "0".repeat(32);
        let cmd = format!(
            "$m = [char]30; $s = [char]31; Write-Output ($m + 'ready' + $m); Write-Output ($m + '{zeros}' + $s + '0' + $m); [Console]::Error.Write($m + '{zeros}' + $m); Start-Sleep -Milliseconds 300; Write-Output real; Get-Item absent -ErrorAction Ignore"
        );
        let r = go(&h, &cmd);
        let out = text(&r.stdout);
        assert_eq!(out, format!("\x1eready\x1e\r\n\x1e{zeros}\x1f0\x1e\r\nreal\r\n"));
        assert!(text(&r.stderr).starts_with(&format!("\x1e{zeros}\x1e")), "{}", text(&r.stderr));
        assert_eq!(r.exit_code, 1);
        assert_eq!(text(&go(&h, "'next'").stdout), "next\r\n");
    }

    #[test]
    fn ph4_timeout_kills_the_host_and_a_new_one_takes_over() {
        let h = host(IDLE);
        let pid = pid_of(&h);
        let start = Instant::now();
        let r = h
            .run("'before'; Start-Sleep 30; 'after'", &std::env::temp_dir(), Some(start + Duration::from_millis(1500)), &AtomicBool::new(false))
            .unwrap();
        assert_eq!((r.exit_code, r.timed_out), (124, true));
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(text(&r.stdout), "before\r\n");
        assert!(!pid_alive(pid));
        assert!(at(&h, "'x'", &std::env::temp_dir()).is_none());
        h.warm_up();
        assert_ne!(pid_of(&h), pid);
    }

    #[test]
    fn ph5_cancel_kills_the_host() {
        let h = host(IDLE);
        let pid = pid_of(&h);
        let flag = Arc::new(AtomicBool::new(false));
        let later = flag.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(1500));
            later.store(true, Ordering::Release);
        });
        let r = h.run("Start-Sleep 30", &std::env::temp_dir(), None, &flag).unwrap();
        canceller.join().unwrap();
        assert_eq!((r.exit_code, r.timed_out), (124, true));
        assert!(!pid_alive(pid));
    }

    #[test]
    fn ph6_idle_host_exits_and_the_next_request_runs_elsewhere() {
        let h = host(Duration::from_millis(2500));
        let pid = pid_of(&h);
        thread::sleep(Duration::from_secs(5));
        assert!(!pid_alive(pid));
        assert!(at(&h, "'x'", &std::env::temp_dir()).is_none());
        h.warm_up();
        assert_eq!(text(&go(&h, "'again'").stdout), "again\r\n");
    }

    #[test]
    fn ph7_busy_host_declines_without_waiting() {
        let h = Arc::new(host(IDLE));
        let slow = h.clone();
        let worker = thread::spawn(move || go(&slow, "Start-Sleep 3; 'slow'"));
        thread::sleep(Duration::from_millis(1000));
        let start = Instant::now();
        assert!(at(&h, "'fast'", &std::env::temp_dir()).is_none());
        assert!(start.elapsed() < Duration::from_millis(300));
        assert_eq!(text(&worker.join().unwrap().stdout), "slow\r\n");
    }

    #[test]
    fn ph8_refused_requests_leave_the_host_running() {
        let h = host(IDLE);
        let pid = pid_of(&h);
        assert!(at(&h, "Write-Output (", &std::env::temp_dir()).is_none());
        assert!(at(&h, "'x'", Path::new(r"C:\fastsh-no-such-dir")).is_none());
        assert_eq!(pid_of(&h), pid);
    }

    #[test]
    fn ph9_exit_ends_the_host_with_the_requested_status() {
        let h = host(IDLE);
        let r = go(&h, "Write-Output x; exit 5");
        assert_eq!((text(&r.stdout).as_str(), r.exit_code), ("x\r\n", 5));
        assert!(at(&h, "'y'", &std::env::temp_dir()).is_none());
        h.warm_up();
        let r = go(&h, "cmd /c exit 7; exit $LASTEXITCODE");
        assert_eq!(r.exit_code, 7);
        h.warm_up();
        let r = go(&h, "Get-Item absent -ErrorAction Ignore; exit 0");
        assert_eq!(r.exit_code, 0);
        h.warm_up();
        let r = go(&h, "Invoke-Expression 'exit 3'");
        assert_eq!(r.exit_code, 3);
    }

    #[tokio::test]
    async fn ph10_routed_commands_reach_the_resident_host() {
        enable();
        let mut last = String::new();
        for _ in 0..60 {
            let out = crate::shell::run_command("Write-Output $PID", None, None).await.unwrap();
            assert_eq!(out.exit_code, 0, "{}", out.stderr);
            let pid = out.stdout.trim().to_string();
            if pid == last {
                return;
            }
            last = pid;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("no two consecutive routed commands shared a PowerShell process");
    }
}
