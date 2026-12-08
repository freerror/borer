# bore

Manage SSH tunnels from a terminal on Linux or WSL. bore uses your system `ssh` for local forwards, remote forwards and dynamic (SOCKS) proxies. It uses your usual SSH config, keys and agent.

![bore terminal interface listing three demo SSH tunnels](assets/bore-demo.png)

## Installation

Requires Rust (with Cargo) and the OpenSSH client. From the repository root:

```sh
cargo install --path . --locked
```

Run `bore` to launch the tunnel manager.

## Controls

| Key | Action |
| --- | --- |
| `↑` / `k`, `↓` / `j` | Select the previous or next tunnel |
| `n`, `e`, `D`, `d` | Create, edit, duplicate or delete a tunnel. `D` opens an editable copy; `Esc` discards it. |
| `s` / `Space` | Start or stop the selected tunnel |
| `a`, `r` | Toggle auto-start (`[A]`) or auto-reconnect (`[R]`) |
| `K`, `J` | Move the selected tunnel up or down in the saved order |
| `l` | Show or hide SSH output |
| `Tab` | Switch between the table and footer buttons; use arrow keys and `Enter` to activate a button |
| `?`, `q` | Show help or quit. Quitting stops the tunnels bore manages. |

Click a row to select it, or click a footer button to run its action.

On launch or **Start auto tunnels**, bore starts inactive `[A]` tunnels in saved order, at least three seconds apart. Put prerequisites first: bore does not wait for them to become ready. The **Via** field does not route traffic through another tunnel. **Stop all tunnels** cancels queued starts and stops manually started tunnels too.

With `[R]` enabled, bore retries dropped connections with increasing delays. If a tunnel is waiting for a decision, press `Enter` to retry, stop or inspect its log.

## Configuration

By default, bore saves tunnels in `~/.config/bore/tunnels.toml` (under `$XDG_CONFIG_HOME` if set) and keeps the previous version in `tunnels.toml.bak`. Set `BORE_CONFIG` to use another config file or `BORE_SSH` to use another SSH executable.

Optional connection settings in `tunnels.toml` (defaults shown; times are in seconds):

```toml
[settings]
keepalive_interval = 10
keepalive_count = 2
connect_timeout = 10
backoff_base_secs = 1
backoff_cap_secs = 60
```

## Security

- **Host keys:** bore uses strict host key checking. For a new host, run the SSH command shown by bore and verify the fingerprint with the server administrator. If a known host’s key changes, verify the change before replacing the saved key.
- **Credentials:** bore caches passwords and key passphrases in memory, not in the config file. A cached answer is reused only for the same tunnel and SSH destination.
- **File permissions:** bore writes the config and its backup with mode `0600` (owner read/write only) and sets its default config directory to `0700`.
