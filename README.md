# bore

A terminal UI for managing SSH tunnels (dynamic/SOCKS, local and remote forwards), in the spirit of
MobaSSHTunnel. Built with [ratatui](https://ratatui.rs); it drives your system `ssh`, so your
`~/.ssh/config`, keys and agent all work as usual.

> Status: early. Linux and WSL only for now (Windows support is planned).

## Install / run

```sh
cargo build --release
install -Dm755 target/release/bore ~/.local/bin/bore   # make sure ~/.local/bin is on PATH
bore
```

Tunnels live in `~/.config/bore/tunnels.toml` (override with `BORE_CONFIG=/path/file.toml`;
`BORE_SSH=/path/to/ssh` selects another ssh binary). A `.bak` of the previous version is kept on
every save.

## Keys

| Key | Action | Key | Action |
|---|---|---|---|
| `↑`/`↓` `j`/`k` | select | `s` / `Space` | start / stop |
| `n` | new tunnel | `a` | toggle auto-start `[A]` |
| `Enter` / `e` | edit (Enter on a parked tunnel: decide) | `r` | toggle auto-reconnect `[R]` |
| `d` | delete | `l` | show ssh output pane |
| `Tab` | table <-> buttons | `?` | help (shows current keep-alive settings) |
| `q` | quit (stops all tunnels) | | |

## First connection to a host: confirm it by hand

bore never trusts a new host key on your behalf (`StrictHostKeyChecking=yes`). After you create a
tunnel, bore shows the exact command to run once in a terminal, e.g.

```sh
ssh -p 22 -i ~/.ssh/id_ed25519 me@server exit
```

Check the fingerprint, answer `yes`, then press `s` in bore. (`c` in that popup copies the command via
the OSC 52 terminal escape.) If a host key *changes*, bore tells you and shows how to remove the old
entry — verify with the server's admin first.

## Authentication

* Keys / agent work out of the box.
* Passwords and key passphrases are asked in a masked dialog, kept **in memory only** for the whole
  session and reused on reconnect. If a login is rejected the cached secret is forgotten, the tunnel
  stays *Failed* and nothing is retried automatically — you decide.
* One-time-code / 2FA prompts are not supported.

## Keep-alive and reconnect

Optional `[settings]` in `tunnels.toml` (defaults shown):

```toml
[settings]
keepalive_interval = 10   # ServerAliveInterval
keepalive_count    = 2    # ServerAliveCountMax -> a dead link is noticed in about 20 s
connect_timeout    = 10
backoff_base_secs  = 1    # reconnect backoff doubles up to the cap
backoff_cap_secs   = 60
```

With `[R]` on, a dropped tunnel reconnects with backoff. Failures bore can name (auth denied, host key,
refused, timed out, unreachable, port in use) are shown plainly; anything it can't explain parks the
tunnel and asks you (retry / stop / show log) instead of looping.

## Known limits

* If your `~/.ssh/config` has `AddKeysToAgent`, ssh may put an unlocked key in your agent after a
  passphrase login — that is ssh's behaviour, outside bore's in-memory-only promise.
* Your `~/.ssh/config` is honoured and can interact with the options bore passes (ProxyJump,
  ControlMaster, ...).
* Server-side limits (MaxSessions, session time limits) show up as *Dropped*; bore reconnects with
  backoff but cannot know why.
* Linux/WSL only; chaining a tunnel through another tunnel is not implemented yet.

## Smoke test

1. `n` -> create a dynamic tunnel to a host you can reach; run the shown `ssh ... exit` once.
2. `s` -> `curl --socks5-hostname 127.0.0.1:<port> https://example.com`.
3. Simulate a dead link (e.g. `kill -STOP` the server-side sshd session, or unplug the network): within
   ~20 s the row shows `↻` and reconnects when the link returns.
4. `q` -> `pgrep -x ssh` shows no leftover ssh processes.
