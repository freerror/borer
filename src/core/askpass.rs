//! In-memory credential supply for ssh via `SSH_ASKPASS`.
//!
//! borer re-executes itself as the askpass helper (see [`run_helper`]). The
//! helper talks to a Unix socket owned by the running borer, which answers from
//! an in-memory cache or asks the UI. Secrets never touch argv, env, disk or logs.
use super::{
    manager::Event,
    model::{Tunnel, TunnelId},
};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::{DirBuilderExt, MetadataExt}, net::UnixStream as StdStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    runtime::Handle,
    sync::{mpsc::UnboundedSender, oneshot},
    task::JoinHandle,
    time::timeout,
};
use zeroize::Zeroizing;

pub const ENV_SOCK: &str = "BORER_ASKPASS_SOCK";
pub const ENV_TUNNEL: &str = "BORER_ASKPASS_TUNNEL";
/// How long a prompt may wait for the user before the answer is "cancelled".
const ASK_TIMEOUT: Duration = Duration::from_secs(60);

// ---------- helper side (runs inside the ssh-spawned process) ----------

/// Entry point when borer is invoked by ssh as `SSH_ASKPASS <prompt>`.
/// Prints the secret on stdout; a non-zero exit tells ssh the prompt was cancelled.
pub fn run_helper(sock: &str) -> i32 {
    let prompt = std::env::args().nth(1).unwrap_or_default();
    let id = std::env::var(ENV_TUNNEL).unwrap_or_default();
    match request(Path::new(sock), &id, &prompt) {
        Some(s) if !s.is_empty() => {
            println!("{s}");
            0
        }
        _ => 1,
    }
}

fn request(sock: &Path, id: &str, prompt: &str) -> Option<String> {
    let mut s = StdStream::connect(sock).ok()?;
    s.set_read_timeout(Some(ASK_TIMEOUT + Duration::from_secs(15))).ok()?;
    writeln!(s, "{id}\t{}", prompt.replace(['\n', '\t'], " ")).ok()?;
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line).ok()?;
    Some(line.trim_end_matches('\n').to_string())
}

// ---------- shared state ----------

/// Password/passphrase prompts we are willing to cache. OTP / verification-code
/// prompts are one-shot and must always go to the user.
pub fn is_cacheable(prompt: &str) -> bool {
    let p = prompt.to_lowercase();
    (p.contains("password") || p.contains("passphrase"))
        && !["verification", "one-time", "otp", "code"].iter().any(|w| p.contains(w))
}

#[derive(Default)]
struct Scope {
    endpoint: (String, String, u16, Option<String>),
    attempt: u64,
    cache: HashMap<String, Zeroizing<String>>,
    used: Vec<String>,
}

#[derive(Default)]
pub struct Secrets(Mutex<HashMap<TunnelId, Scope>>);

impl Secrets {
    pub fn begin_attempt(&self, t: &Tunnel) -> String {
        let mut scopes = self.0.lock().unwrap();
        let scope = scopes.entry(t.id).or_default();
        let endpoint = (t.ssh_user.clone(), t.ssh_host.clone(), t.ssh_port, t.identity.clone());
        if scope.endpoint != endpoint {
            scope.cache.clear();
            scope.endpoint = endpoint;
        }
        scope.used.clear();
        scope.attempt += 1;
        format!("{}:{}", t.id, scope.attempt)
    }

    /// A delayed helper or UI answer must not access the next attempt's cache.
    fn with_attempt<R>(&self, id: TunnelId, attempt: u64, f: impl FnOnce(&mut Scope) -> R) -> Option<R> {
        let mut scopes = self.0.lock().unwrap();
        let scope = scopes.get_mut(&id).filter(|s| s.attempt == attempt)?;
        Some(f(scope))
    }

    pub fn evict_used(&self, id: TunnelId) -> bool {
        let mut scopes = self.0.lock().unwrap();
        let Some(scope) = scopes.get_mut(&id) else { return false };
        let mut any = false;
        for prompt in scope.used.drain(..) {
            any |= scope.cache.remove(&prompt).is_some();
        }
        any
    }
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.0.lock().unwrap().values().all(|s| s.cache.is_empty())
    }
}

/// A prompt the UI must answer. `answer(None)` = cancelled.
#[derive(Debug)]
pub struct SecretRequest {
    pub id: TunnelId,
    pub prompt: String,
    pub cacheable: bool,
    reply: Mutex<Option<oneshot::Sender<Option<String>>>>,
}

impl SecretRequest {
    pub fn answer(&self, value: Option<String>) {
        if let Some(tx) = self.reply.lock().unwrap().take() {
            let _ = tx.send(value);
        }
    }
}

// ---------- server side (inside borer) ----------

pub struct AskpassServer {
    pub sock: PathBuf,
    dir: PathBuf,
    task: JoinHandle<()>,
}

impl AskpassServer {
    pub fn start(handle: &Handle, tx: UnboundedSender<Event>, secrets: Arc<Secrets>) -> std::io::Result<Self> {
        let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        sweep_stale(&base);
        let dir = base.join(format!("borer-{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let sock = dir.join("ask.sock");
        let _guard = handle.enter(); // UnixListener::bind needs a reactor
        let listener = UnixListener::bind(&sock)?;
        let owner = std::fs::metadata(&dir)?.uid();
        let gate = Arc::new(tokio::sync::Mutex::new(())); // one dialog at a time
        let task = handle.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, owner, tx.clone(), secrets.clone(), gate.clone()));
            }
        });
        Ok(AskpassServer { sock, dir, task })
    }
}

/// Remove `borer-<pid>-*` socket dirs left behind by a borer that was SIGKILLed.
/// Only acts where `/proc` exists (Linux/WSL); elsewhere it is a no-op.
fn sweep_stale(base: &Path) {
    if !Path::new("/proc/self").exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(base) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(pid) = name.strip_prefix("borer-").and_then(|r| r.split('-').next()).and_then(|p| p.parse::<u32>().ok())
        else {
            continue;
        };
        // Our own naming has exactly three dash-separated parts and a socket inside.
        if name.matches('-').count() == 2 && e.path().join("ask.sock").exists() && !Path::new(&format!("/proc/{pid}")).exists() {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

impl Drop for AskpassServer {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn serve(
    stream: UnixStream,
    owner: u32,
    tx: UnboundedSender<Event>,
    secrets: Arc<Secrets>,
    gate: Arc<tokio::sync::Mutex<()>>,
) {
    // Dir is 0700 already; the peer check is belt and braces.
    if stream.peer_cred().map(|c| c.uid()).ok() != Some(owner) {
        return;
    }
    let (r, mut w) = stream.into_split();
    let mut line = String::new();
    if tokio::io::BufReader::new(r).take(4096).read_line(&mut line).await.is_err() {
        return;
    }
    let Some((id, prompt)) = line.trim_end().split_once('\t') else { return };
    let Some((id, attempt)) = id.split_once(':') else { return };
    let (Ok(id), Ok(attempt)) = (id.parse::<TunnelId>(), attempt.parse::<u64>()) else { return };
    let prompt = prompt.to_string();
    let cacheable = is_cacheable(&prompt);

    let answer: Option<String> = {
        let _one_at_a_time = gate.lock().await;
        // Re-check the cache inside the gate: an earlier dialog may have filled it.
        let Some(cached) = secrets.with_attempt(id, attempt, |scope| {
            scope.cache.get(&prompt).map(|v| {
                scope.used.push(prompt.clone());
                v.to_string()
            })
        }) else { return };
        match cached {
            Some(v) => Some(v),
            None => {
                let (rtx, rrx) = oneshot::channel();
                let req = SecretRequest { id, prompt: prompt.clone(), cacheable, reply: Mutex::new(Some(rtx)) };
                if tx.send(Event::Secret(req)).is_err() {
                    return;
                }
                match timeout(ASK_TIMEOUT, rrx).await {
                    Ok(Ok(Some(v))) if !v.is_empty() => {
                        let Some(()) = secrets.with_attempt(id, attempt, |scope| {
                            if cacheable {
                                scope.cache.insert(prompt.clone(), Zeroizing::new(v.clone()));
                                scope.used.push(prompt.clone());
                            }
                        }) else { return };
                        Some(v)
                    }
                    _ => None,
                }
            }
        }
    };
    let reply = Zeroizing::new(format!("{}\n", answer.unwrap_or_default()));
    let _ = w.write_all(reply.as_bytes()).await;
}
