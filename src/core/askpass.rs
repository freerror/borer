//! In-memory credential supply for ssh via `SSH_ASKPASS`.
//!
//! bore re-executes itself as the askpass helper (see [`run_helper`]). The
//! helper talks to a Unix socket owned by the running bore, which answers from
//! an in-memory cache or asks the UI. Secrets never touch argv, env, disk or logs.
use super::{
    manager::Event,
    model::TunnelId,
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

pub const ENV_SOCK: &str = "BORE_ASKPASS_SOCK";
pub const ENV_TUNNEL: &str = "BORE_ASKPASS_TUNNEL";
/// How long a prompt may wait for the user before the answer is "cancelled".
const ASK_TIMEOUT: Duration = Duration::from_secs(60);

// ---------- helper side (runs inside the ssh-spawned process) ----------

/// Entry point when bore is invoked by ssh as `SSH_ASKPASS <prompt>`.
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

/// Cache keyed by the full prompt text (it embeds `user@host` or the key path),
/// plus which entries each tunnel's current attempt used, so a rejected login
/// evicts exactly what it used.
#[derive(Default)]
pub struct Secrets {
    cache: Mutex<HashMap<String, Zeroizing<String>>>,
    used: Mutex<HashMap<TunnelId, Vec<String>>>,
}

impl Secrets {
    pub fn get(&self, prompt: &str) -> Option<String> {
        self.cache.lock().unwrap().get(prompt).map(|v| v.to_string())
    }
    pub fn put(&self, prompt: &str, value: String) {
        self.cache.lock().unwrap().insert(prompt.to_string(), Zeroizing::new(value));
    }
    fn note_used(&self, id: TunnelId, prompt: &str) {
        self.used.lock().unwrap().entry(id).or_default().push(prompt.to_string());
    }
    pub fn begin_attempt(&self, id: TunnelId) {
        self.used.lock().unwrap().remove(&id);
    }
    /// Forget every cached secret the tunnel's last attempt used. Returns true if any.
    pub fn evict_used(&self, id: TunnelId) -> bool {
        let prompts = self.used.lock().unwrap().remove(&id).unwrap_or_default();
        let mut cache = self.cache.lock().unwrap();
        let mut any = false;
        for p in &prompts {
            any |= cache.remove(p).is_some(); // no short-circuit: evict them all
        }
        any
    }
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.cache.lock().unwrap().is_empty()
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

// ---------- server side (inside bore) ----------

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
        let dir = base.join(format!("bore-{}-{nanos}", std::process::id()));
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

/// Remove `bore-<pid>-*` socket dirs left behind by a bore that was SIGKILLed.
/// Only acts where `/proc` exists (Linux/WSL); elsewhere it is a no-op.
fn sweep_stale(base: &Path) {
    if !Path::new("/proc/self").exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(base) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(pid) = name.strip_prefix("bore-").and_then(|r| r.split('-').next()).and_then(|p| p.parse::<u32>().ok())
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
    let (Ok(id), prompt) = (id.parse::<TunnelId>(), prompt.to_string()) else { return };
    let cacheable = is_cacheable(&prompt);

    let answer: Option<String> = {
        let _one_at_a_time = gate.lock().await;
        // Re-check the cache inside the gate: an earlier dialog may have filled it.
        match cacheable.then(|| secrets.get(&prompt)).flatten() {
            Some(v) => Some(v),
            None => {
                let (rtx, rrx) = oneshot::channel();
                let req = SecretRequest { id, prompt: prompt.clone(), cacheable, reply: Mutex::new(Some(rtx)) };
                if tx.send(Event::Secret(req)).is_err() {
                    return;
                }
                match timeout(ASK_TIMEOUT, rrx).await {
                    Ok(Ok(Some(v))) if !v.is_empty() => {
                        if cacheable {
                            secrets.put(&prompt, v.clone());
                        }
                        Some(v)
                    }
                    _ => None,
                }
            }
        }
    };
    if answer.is_some() {
        secrets.note_used(id, &prompt);
    }
    let reply = Zeroizing::new(format!("{}\n", answer.unwrap_or_default()));
    let _ = w.write_all(reply.as_bytes()).await;
}
