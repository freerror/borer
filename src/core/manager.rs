//! Supervises one `ssh -N` process per active tunnel: starts it, notices when
//! the forward is really up, classifies failures and (optionally) reconnects
//! with backoff. No UI dependencies: progress flows out as [`Event`]s.
use super::{
    askpass::{self, AskpassServer, SecretRequest, Secrets},
    classify::{FailKind, classify, is_uncertain},
    config::Settings,
    model::{Kind, Tunnel, TunnelId},
    ssh,
};
use std::{
    collections::HashMap,
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    runtime::Handle,
    sync::{Notify, mpsc, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum TunnelState {
    #[default]
    Stopped,
    Starting,
    Running,
    /// Waiting to retry after `kind`; `attempt` counts since the last stable run.
    Reconnecting { attempt: u32, retry_at: Instant, kind: FailKind },
    /// Something unexplained happened; waiting for the user to retry or stop.
    NeedsDecision { kind: FailKind, msg: String },
    Failed { kind: FailKind, msg: String },
}

impl TunnelState {
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Running | Self::Reconnecting { .. } | Self::NeedsDecision { .. }
        )
    }
}

#[derive(Debug)]
pub enum Event {
    State { id: TunnelId, state: TunnelState },
    Log { id: TunnelId, line: String },
    /// ssh asked for a password/passphrase; the UI must call `answer()`.
    Secret(SecretRequest),
}

#[derive(Clone, Copy, Debug)]
pub struct Backoff {
    pub base: Duration,
    pub cap: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Backoff::from(&Settings::default())
    }
}

impl From<&Settings> for Backoff {
    fn from(s: &Settings) -> Self {
        Backoff {
            base: Duration::from_secs(s.backoff_base_secs.max(1)),
            cap: Duration::from_secs(s.backoff_cap_secs.max(s.backoff_base_secs).max(1)),
        }
    }
}

impl Backoff {
    /// `base · 2^(attempt-1)`, capped. `attempt` starts at 1.
    pub fn delay(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(16);
        self.base.saturating_mul(1 << shift).min(self.cap)
    }
}

/// ±20 % so many tunnels dropped by one outage don't reconnect in lockstep.
fn jitter(d: Duration) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |t| t.subsec_nanos());
    d.mul_f64(0.8 + 0.4 * f64::from(nanos % 1000) / 1000.0)
}

/// A run that stayed up this long counts as healthy and resets the backoff.
const STABLE: Duration = Duration::from_secs(30);

fn next_attempt(attempt: u32, uptime: Duration) -> u32 {
    if uptime >= STABLE { 1 } else { attempt + 1 }
}

#[derive(Clone)]
struct Ctx {
    bin: String,
    tx: mpsc::UnboundedSender<Event>,
    secrets: Arc<Secrets>,
    /// (socket, helper exe) when askpass is enabled.
    askpass: Option<(PathBuf, PathBuf)>,
    backoff: Backoff,
    settings: Settings,
}

struct Task {
    retry: Arc<Notify>,
    stop: oneshot::Sender<()>,
    join: JoinHandle<()>,
}

pub struct Manager {
    handle: Handle,
    ctx: Ctx,
    askpass: Option<AskpassServer>,
    tasks: HashMap<TunnelId, Task>,
    /// Stopped tasks still being reaped; a restart waits for these so the old
    /// ssh has released the listen port before the new one binds it.
    retiring: HashMap<TunnelId, JoinHandle<()>>,
}

impl Manager {
    pub fn new(handle: Handle, bin: impl Into<String>) -> (Self, mpsc::UnboundedReceiver<Event>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let ctx = Ctx {
            bin: bin.into(),
            tx,
            secrets: Arc::default(),
            askpass: None,
            backoff: Backoff::default(),
            settings: Settings::default(),
        };
        (Manager { handle, ctx, askpass: None, tasks: HashMap::new(), retiring: HashMap::new() }, rx)
    }

    #[cfg(test)]
    pub fn set_backoff(&mut self, b: Backoff) {
        self.ctx.backoff = b;
    }

    pub fn set_settings(&mut self, s: Settings) {
        self.ctx.backoff = Backoff::from(&s);
        self.ctx.settings = s;
    }

    /// "Retry now" for a tunnel parked in `NeedsDecision`.
    pub fn retry(&self, id: TunnelId) {
        if let Some(t) = self.tasks.get(&id) {
            t.retry.notify_one();
        }
    }

    /// Let ssh prompt for passwords/passphrases through `exe` (normally borer itself).
    pub fn enable_askpass(&mut self, exe: PathBuf) -> std::io::Result<()> {
        let server = AskpassServer::start(&self.handle, self.ctx.tx.clone(), self.ctx.secrets.clone())?;
        self.ctx.askpass = Some((server.sock.clone(), exe));
        self.askpass = Some(server);
        Ok(())
    }

    pub fn start(&mut self, t: &Tunnel) {
        if self.tasks.get(&t.id).is_some_and(|k| !k.join.is_finished()) {
            return;
        }
        let (stop, stop_rx) = oneshot::channel();
        let retry = Arc::new(Notify::new());
        let old = self.retiring.remove(&t.id);
        let (t2, ctx, retry2) = (t.clone(), self.ctx.clone(), retry.clone());
        let join = self.handle.spawn(async move {
            if let Some(old) = old {
                let _ = old.await;
            }
            supervise(t2, ctx, stop_rx, retry2).await;
        });
        self.tasks.insert(t.id, Task { retry, stop, join });
    }

    pub fn stop(&mut self, id: TunnelId) {
        if let Some(task) = self.tasks.remove(&id) {
            let _ = task.stop.send(());
            self.retiring.insert(id, task.join);
            let _ = self.ctx.tx.send(Event::State { id, state: TunnelState::Stopped });
        }
    }

    /// Stop everything and wait (bounded) for the ssh processes to be reaped.
    /// Must be called from outside the runtime (e.g. the main thread).
    pub fn shutdown(&mut self, wait: Duration) {
        let joins: Vec<_> = self
            .tasks
            .drain()
            .map(|(_, t)| {
                let _ = t.stop.send(());
                t.join
            })
            .chain(self.retiring.drain().map(|(_, j)| j))
            .collect();
        self.handle.block_on(async {
            let _ = timeout(wait, async {
                for j in joins {
                    let _ = j.await;
                }
            })
            .await;
        });
        self.askpass = None; // removes the socket dir
    }
}

/// `-v` lines that tell us the forward is established.
fn ready_marker(kind: Kind) -> &'static str {
    match kind {
        Kind::Remote => "remote forward success",
        _ => "Local forwarding listening on",
    }
}

/// Verbose-mode chatter we keep out of the log pane and failure analysis.
fn is_noise(line: &str) -> bool {
    line.starts_with("debug") || line.starts_with("OpenSSH_") || line.starts_with("Authenticated to")
}

enum Outcome {
    Stopped,
    /// Could not even launch ssh; retrying won't help.
    Fatal(String),
    Exited { lines: Vec<String>, uptime: Duration },
}

async fn run_once(t: &Tunnel, ctx: &Ctx, stop: &mut oneshot::Receiver<()>) -> Outcome {
    let id = t.id;

    // Say "port in use" up front (WSL often has Windows-side listeners on localhost).
    if t.kind != Kind::Remote
        && t.listen_port != 0
        && let Err(e) = std::net::TcpListener::bind((t.listen_addr.as_str(), t.listen_port))
        && e.kind() == std::io::ErrorKind::AddrInUse
    {
        let line = format!("bind {}:{}: Address already in use", t.listen_addr, t.listen_port);
        let _ = ctx.tx.send(Event::Log { id, line: line.clone() });
        return Outcome::Exited { lines: vec![line], uptime: Duration::ZERO };
    }
    let mut cmd = Command::new(&ctx.bin);
    cmd.args(ssh::build_args(t, ctx.askpass.is_some(), &ctx.settings))
        .env("LC_ALL", "C") // classifier matches English messages
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    #[cfg(target_os = "linux")]
    {
        // kill_on_drop cannot run when borer is killed. Arm the kernel before exec.
        let parent = std::process::id();
        // SAFETY: the post-fork hook uses only syscalls and does not allocate or lock.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The parent may already have died between fork and prctl.
                if libc::getppid() as u32 != parent {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
    }
    if let Some((sock, exe)) = &ctx.askpass {
        cmd.env("SSH_ASKPASS", exe)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env(askpass::ENV_SOCK, sock)
            .env(askpass::ENV_TUNNEL, ctx.secrets.begin_attempt(t));
    }
    let mut attempt = 0;
    let mut child = loop {
        match cmd.spawn() {
            Ok(c) => break c,
            // ETXTBSY: a just-written binary (a test stub) is briefly held open by a forked sibling.
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 5 => {
                attempt += 1;
                sleep(Duration::from_millis(50)).await;
            }
            Err(e) => return Outcome::Fatal(format!("cannot run {}: {e}", ctx.bin)),
        }
    };

    let emit = |ev: Event| {
        let _ = ctx.tx.send(ev);
    };
    let marker = ready_marker(t.kind);
    let mut ready_at: Option<Instant> = None;
    let mut lines: Vec<String> = Vec::new();
    let mut reader = BufReader::new(child.stderr.take().expect("stderr piped")).lines();
    loop {
        tokio::select! {
            line = reader.next_line() => match line {
                Ok(Some(line)) => {
                    if ready_at.is_none() && line.contains(marker) {
                        ready_at = Some(Instant::now());
                        emit(Event::State { id, state: TunnelState::Running });
                    }
                    if !is_noise(&line) && !line.trim().is_empty() {
                        emit(Event::Log { id, line: line.clone() });
                        lines.push(line);
                        if lines.len() > 100 { lines.remove(0); }
                    }
                }
                _ => break, // EOF: ssh closed stderr, i.e. is exiting
            },
            _ = &mut *stop => {
                let _ = child.kill().await;
                return Outcome::Stopped;
            }
        }
    }
    tokio::select! {
        _ = child.wait() => {}
        _ = &mut *stop => {
            let _ = child.kill().await;
            return Outcome::Stopped;
        }
    }
    Outcome::Exited { lines, uptime: ready_at.map_or(Duration::ZERO, |i| i.elapsed()) }
}

async fn supervise(t: Tunnel, ctx: Ctx, mut stop: oneshot::Receiver<()>, retry: Arc<Notify>) {
    let id = t.id;
    let state = |s: TunnelState| {
        let _ = ctx.tx.send(Event::State { id, state: s });
    };
    let log = |line: String| {
        let _ = ctx.tx.send(Event::Log { id, line });
    };
    let mut attempt = 0;
    loop {
        state(TunnelState::Starting);
        let (lines, uptime) = match run_once(&t, &ctx, &mut stop).await {
            Outcome::Stopped => return, // Manager::stop already announced Stopped
            Outcome::Fatal(msg) => return state(TunnelState::Failed { kind: FailKind::Other, msg }),
            Outcome::Exited { lines, uptime } => (lines, uptime),
        };
        let kind = classify(&lines);
        let msg = lines
            .iter()
            .rev()
            .find(|l| !l.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| "ssh exited".into());
        if kind == FailKind::AuthDenied && ctx.secrets.evict_used(id) {
            log("borer: login rejected, forgetting the cached secret".into());
        }
        if is_uncertain(kind, uptime) {
            // Don't guess: park and let the user choose (also stops hammering the server).
            state(TunnelState::NeedsDecision { kind, msg });
            tokio::select! {
                _ = retry.notified() => { attempt = 0; continue; }
                _ = &mut stop => return,
            }
        }
        attempt = next_attempt(attempt, uptime);
        if !(t.auto_reconnect && kind.retryable(t.kind)) {
            return state(TunnelState::Failed { kind, msg });
        }
        let delay = jitter(ctx.backoff.delay(attempt));
        log(format!("borer: {} - retry {attempt} in {:.0?}", kind.label(), delay));
        state(TunnelState::Reconnecting { attempt, retry_at: Instant::now() + delay, kind });
        tokio::select! {
            _ = sleep(delay) => {}
            _ = &mut stop => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn backoff_doubles_and_caps() {
        let b = Backoff::default();
        let secs: Vec<_> = (1..=9).map(|a| b.delay(a).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(b.delay(1000), Duration::from_secs(60)); // no overflow
    }

    #[test]
    fn jitter_stays_within_20_percent() {
        for _ in 0..50 {
            let j = jitter(Duration::from_secs(10));
            assert!(j >= Duration::from_secs(8) && j <= Duration::from_secs(12));
        }
    }

    #[test]
    fn attempts_reset_after_stable_uptime() {
        assert_eq!(next_attempt(4, Duration::from_secs(2)), 5);
        assert_eq!(next_attempt(4, STABLE), 1);
    }

    fn script(name: &str, body: &str) -> String {
        // Inside target/ so stubs are cleaned by `cargo clean` instead of littering /tmp.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-stubs");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("{}-{name}.sh", std::process::id()));
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().into()
    }

    fn tunnel(reconnect: bool) -> Tunnel {
        let mut t = Tunnel::blank(7);
        t.listen_port = 0; // stub processes don't bind; avoid racing other tests' port probes
        t.kind = Kind::Dynamic;
        t.ssh_host = "h".into();
        t.auto_reconnect = reconnect;
        t
    }

    fn fast(m: &mut Manager) {
        m.set_backoff(Backoff { base: Duration::from_millis(30), cap: Duration::from_millis(60) });
    }

    async fn next_state(rx: &mut mpsc::UnboundedReceiver<Event>) -> TunnelState {
        loop {
            if let Event::State { state, .. } = timeout(Duration::from_secs(10), rx.recv()).await.unwrap().unwrap() {
                return state;
            }
        }
    }

    const UP: &str = "echo 'debug1: Local forwarding listening on 127.0.0.1 port 1.' >&2";

    #[tokio::test]
    async fn runs_then_stops_and_kills_process() {
        let pidfile = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("target/test-stubs/{}.pid", std::process::id()));
        let bin = script("ok", &format!("echo $$ > {}\n{UP}\nexec sleep 30", pidfile.display()));
        let (mut m, mut rx) = Manager::new(Handle::current(), bin);
        m.start(&tunnel(false));
        assert_eq!(next_state(&mut rx).await, TunnelState::Starting);
        assert_eq!(next_state(&mut rx).await, TunnelState::Running);
        let pid: u32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
        m.stop(7);
        assert_eq!(next_state(&mut rx).await, TunnelState::Stopped);
        sleep(Duration::from_millis(300)).await;
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists(), "ssh leaked");
    }

    #[tokio::test]
    async fn auth_failure_is_classified_and_not_retried() {
        let bin = script("auth", "echo 'u@h: Permission denied (publickey,password).' >&2\nexit 255");
        let (mut m, mut rx) = Manager::new(Handle::current(), bin);
        fast(&mut m);
        m.start(&tunnel(true)); // auto-reconnect on, still must not retry
        assert_eq!(next_state(&mut rx).await, TunnelState::Starting);
        match next_state(&mut rx).await {
            TunnelState::Failed { kind, msg } => {
                assert_eq!(kind, FailKind::AuthDenied);
                assert!(msg.starts_with("u@h: Permission denied"));
            }
            s => panic!("unexpected {s:?}"),
        }
    }

    #[tokio::test]
    async fn timeout_reconnects_until_stopped() {
        let bin = script("tmo", "echo 'ssh: connect to host h port 22: Connection timed out' >&2\nexit 255");
        let (mut m, mut rx) = Manager::new(Handle::current(), bin);
        fast(&mut m);
        m.start(&tunnel(true));
        let mut attempts = vec![];
        while attempts.len() < 3 {
            if let TunnelState::Reconnecting { attempt, kind, .. } = next_state(&mut rx).await {
                assert_eq!(kind, FailKind::ConnectTimeout);
                attempts.push(attempt);
            }
        }
        assert_eq!(attempts, [1, 2, 3]);
        m.stop(7);
    }

    #[tokio::test]
    async fn no_reconnect_flag_means_failed() {
        let bin = script("noflag", "echo 'ssh: connect to host h port 22: Connection refused' >&2\nexit 255");
        let (mut m, mut rx) = Manager::new(Handle::current(), bin);
        m.start(&tunnel(false));
        assert_eq!(next_state(&mut rx).await, TunnelState::Starting);
        assert!(matches!(next_state(&mut rx).await, TunnelState::Failed { kind: FailKind::Refused, .. }));
    }

    #[tokio::test]
    async fn missing_binary_fails_without_retry() {
        let (mut m, mut rx) = Manager::new(Handle::current(), "/nonexistent/ssh");
        m.start(&tunnel(true));
        assert_eq!(next_state(&mut rx).await, TunnelState::Starting);
        assert!(matches!(next_state(&mut rx).await, TunnelState::Failed { .. }));
    }

    #[tokio::test]
    async fn stop_during_backoff_cancels_retry() {
        let bin = script("slow", "echo 'Connection refused' >&2\nexit 255");
        let (mut m, mut rx) = Manager::new(Handle::current(), bin);
        m.set_backoff(Backoff { base: Duration::from_secs(30), cap: Duration::from_secs(30) });
        m.start(&tunnel(true));
        loop {
            if matches!(next_state(&mut rx).await, TunnelState::Reconnecting { .. }) {
                break;
            }
        }
        m.stop(7);
        assert_eq!(next_state(&mut rx).await, TunnelState::Stopped);
        sleep(Duration::from_millis(200)).await;
        assert!(m.tasks.is_empty());
    }

    /// Stub "ssh" that asks the askpass helper (here: nc -U) for a password and
    /// only "logs in" when it matches. Exercises socket protocol, cache and eviction.
    #[tokio::test]
    async fn askpass_cache_and_eviction() {
        let helper = script(
            "helper",
            "printf '%s\\t%s\\n' \"$BORER_ASKPASS_TUNNEL\" \"$1\" | nc -U -q1 \"$BORER_ASKPASS_SOCK\" | head -1",
        );
        let bin = script(
            "pw",
            &format!(
                "pw=$(\"$SSH_ASKPASS\" \"Password: \")\nif [ \"$pw\" = secret ]; then {UP}; exec sleep 30; fi\necho 'u@h: Permission denied (password).' >&2\nexit 255"
            ),
        );
        let (mut m, mut rx) = Manager::new(Handle::current(), bin);
        fast(&mut m);
        m.enable_askpass(helper.into()).unwrap();

        // 1st login: UI is asked, answers wrongly -> AuthDenied, secret evicted.
        m.start(&tunnel(false));
        let req = loop {
            if let Event::Secret(r) = timeout(Duration::from_secs(10), rx.recv()).await.unwrap().unwrap() {
                break r;
            }
        };
        assert_eq!(req.prompt, "Password:"); // trailing space trimmed by the protocol
        assert!(req.cacheable);
        req.answer(Some("wrong".into()));
        loop {
            match next_state(&mut rx).await {
                TunnelState::Failed { kind, .. } => {
                    assert_eq!(kind, FailKind::AuthDenied);
                    break;
                }
                TunnelState::Starting => {}
                s => panic!("unexpected {s:?}"),
            }
        }
        assert!(m.ctx.secrets.is_empty(), "rejected password must be forgotten");

        // 2nd login: asked again, correct -> Running; cached afterwards.
        m.start(&tunnel(false));
        let req = loop {
            if let Event::Secret(r) = timeout(Duration::from_secs(10), rx.recv()).await.unwrap().unwrap() {
                break r;
            }
        };
        req.answer(Some("secret".into()));
        loop {
            if next_state(&mut rx).await == TunnelState::Running {
                break;
            }
        }
        m.stop(7);

        // 3rd login: answered from cache, UI never asked.
        m.start(&tunnel(false));
        loop {
            match timeout(Duration::from_secs(10), rx.recv()).await.unwrap().unwrap() {
                Event::Secret(_) => panic!("cached password should not prompt"),
                Event::State { state: TunnelState::Running, .. } => break,
                _ => {}
            }
        }
        m.stop(7);

        // A different tunnel to the same host, and an edit to the original
        // tunnel's SSH destination, must both prompt even for identical text.
        let original = tunnel(false);
        for t in [Tunnel { id: 8, ..original.clone() }, Tunnel { ssh_host: "other.invalid".into(), ..original }] {
            m.start(&t);
            loop {
                match timeout(Duration::from_secs(10), rx.recv()).await.unwrap().unwrap() {
                    Event::Secret(req) => {
                        assert_eq!(req.id, t.id);
                        assert_eq!(req.prompt, "Password:");
                        req.answer(None);
                        break;
                    }
                    Event::State { id, state: TunnelState::Running, .. } if id == t.id => panic!("credential reused"),
                    _ => {}
                }
            }
            m.stop(t.id);
        }
    }

    #[tokio::test]
    async fn uncertain_failure_parks_until_user_retries() {
        let bin = script("weird", "echo 'something nobody has seen before' >&2\nexit 255");
        let (mut m, mut rx) = Manager::new(Handle::current(), bin);
        fast(&mut m);
        m.start(&tunnel(true)); // even with auto-reconnect it must not loop on its own
        assert_eq!(next_state(&mut rx).await, TunnelState::Starting);
        assert!(matches!(next_state(&mut rx).await, TunnelState::NeedsDecision { kind: FailKind::Other, .. }));
        // Nothing else happens while parked.
        assert!(timeout(Duration::from_millis(300), rx.recv()).await.is_err());
        m.retry(7);
        loop {
            match next_state(&mut rx).await {
                TunnelState::Starting => break,
                TunnelState::NeedsDecision { .. } => panic!("retry must restart before failing again"),
                _ => {}
            }
        }
        assert!(matches!(next_state(&mut rx).await, TunnelState::NeedsDecision { .. }));
        m.stop(7);
    }

    #[tokio::test]
    async fn port_in_use_is_reported_before_ssh_runs() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut t = tunnel(true);
        t.listen_addr = "127.0.0.1".into();
        t.listen_port = l.local_addr().unwrap().port();
        // Would fail with "cannot run" if ssh were launched.
        let (mut m, mut rx) = Manager::new(Handle::current(), "/nonexistent/ssh");
        m.start(&t);
        assert_eq!(next_state(&mut rx).await, TunnelState::Starting);
        match next_state(&mut rx).await {
            TunnelState::Failed { kind, msg } => {
                assert_eq!(kind, FailKind::ForwardFailed);
                assert!(msg.contains("already in use"), "{msg}");
            }
            s => panic!("unexpected {s:?}"),
        }
    }

    #[tokio::test]
    async fn restart_waits_for_old_process_to_die() {
        let pidfile = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("target/test-stubs/{}-r.pid", std::process::id()));
        let bin = script("restart", &format!("echo $$ >> {}\n{UP}\nexec sleep 30", pidfile.display()));
        let (mut m, mut rx) = Manager::new(Handle::current(), bin);
        m.start(&tunnel(false));
        loop {
            if next_state(&mut rx).await == TunnelState::Running { break; }
        }
        m.stop(7);
        m.start(&tunnel(false)); // immediately
        loop {
            if next_state(&mut rx).await == TunnelState::Running { break; }
        }
        let pids: Vec<u32> = std::fs::read_to_string(&pidfile).unwrap().lines().map(|l| l.parse().unwrap()).collect();
        assert_eq!(pids.len(), 2);
        assert!(!std::path::Path::new(&format!("/proc/{}", pids[0])).exists(), "old ssh still alive");
        m.stop(7);
    }

    #[test]
    fn settings_drive_backoff() {
        let s = Settings { backoff_base_secs: 2, backoff_cap_secs: 10, ..Settings::default() };
        let b = Backoff::from(&s);
        assert_eq!([b.delay(1).as_secs(), b.delay(2).as_secs(), b.delay(4).as_secs()], [2, 4, 10]);
    }

    #[test]
    fn cacheable_prompts() {
        assert!(askpass::is_cacheable("u@h's password: "));
        assert!(askpass::is_cacheable("Enter passphrase for key '/k': "));
        assert!(!askpass::is_cacheable("Verification code: "));
        assert!(!askpass::is_cacheable("Are you sure you want to continue connecting (yes/no)? "));
    }
}
