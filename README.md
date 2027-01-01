# MonitorLite

**English** | [Bahasa Indonesia](README.id.md)

A lightweight, security-minded **Rust** server monitor for Linux. It sends automatic alerts to Telegram and accepts interactive Telegram commands from a strict allowlist. Many servers can be monitored through a single bot; see [Multi-server](#multi-server-one-bot-for-every-server).

> The bot replies and the web panel are currently in Indonesian.

## Security features

- **`#![forbid(unsafe_code)]`**: there is no `unsafe` code in this crate.
- **No shell injection**: all metrics (CPU, RAM, swap, disk, network, top processes) are read directly from `/proc` and `statvfs` (`nix`). It never runs `sh -c`, `ps` or `df`. The only external programs are `curl`, `systemctl`, `docker` and `journalctl`, executed directly with an argument list (no shell).
- **Protected token (`SecretString`)**:
  - Read from `TELEGRAM_BOT_TOKEN` or `bot_token_file` (with a warning if the file permissions are too loose).
  - `Debug`/`Display` always print `[REDACTED]`, including in errors and logs.
  - Passed to `curl --config -` on **stdin**, never as a CLI argument, so it does not show up in `ps` or `/proc/<pid>/cmdline`.
  - Telegram requests are forced to `--proto =https --tlsv1.2` with full certificate verification.
- **Mandatory allowlist**: startup fails if `allowed_chat_ids` is empty. Messages from other chats or users are ignored. `allowed_user_ids` adds a per-user filter for groups.
- **Fixed command set**: only hard-coded commands (no `/exec`, no arbitrary execution). All are read-only except `/stop` and `/kill`.
- **HTML escaping**: every dynamic value is escaped before it is sent to Telegram.
- **Graceful shutdown** on `SIGINT` and `SIGTERM`.
- **No alert spam**: `consecutive_breaches`, `cooldown_secs` and `recovery_hysteresis_percent`.
- **Hardened systemd unit**: [deploy/monitorlite.service](deploy/monitorlite.service).

## Footprint (local benchmark)

> These figures come from an early single-server version. The current release binary is larger, about 4 MiB.

Measured on `target/release/monitorlite` on `Linux 5.2.0 x86_64` (2 vCPU, 3.9 GiB RAM):

| Metric | Result | How it was measured |
| :--- | :--- | :--- |
| **Binary size (release, unstripped)** | **2.46 MiB** (`2,579,120` bytes) | `stat -c '%s bytes' target/release/monitorlite` |
| **Binary size (after `strip`)** | **1.79 MiB** (`1,877,304` bytes) | `strip` on a copy of the release binary |
| **Physical memory (`VmRSS` / `VmHWM`)** | **~3.7 MiB** (`3,784–3,828 kB`) | `/proc/<pid>/status` during `--snapshot` |
| **CPU time per `--snapshot`** | **~3–4 ms** | `wait4` / `rusage` (wall time `~0.257 s` because of the `/proc/stat` sampling delay) |
| **Threads** | **2** | `/proc/<pid>/status` during `--snapshot` |
| **Dynamic libraries** | Only `libc.so.6`, `libm.so.6`, `libgcc_s.so.1` | `ldd` (no Python/Node/JVM runtime, no `libssl`) |
| **Source size** | **2,419 lines** (6 `src/*.rs` files, tests included) | `wc -l src/*.rs` |
| **Direct dependencies** | **12 crates** | [Cargo.toml](Cargo.toml) |

To reproduce:

```bash
stat -c '%s bytes' target/release/monitorlite
ldd target/release/monitorlite

# Memory and threads while --snapshot runs
./target/release/monitorlite --snapshot > /dev/null &
PID=$!
sleep 0.2
grep -E '^(VmPeak|VmSize|VmHWM|VmRSS|Threads):' /proc/$PID/status
wait $PID
```

## Telegram commands

| Command | What it does |
| :--- | :--- |
| `/status` | Full server summary (uptime, CPU, load, RAM, swap, disk, network) |
| `/cpu` | CPU usage and load average |
| `/mem` | RAM and swap details |
| `/disk` | Usage of every configured mount, plus the 5 largest paths (2 levels deep; only what the service user can read) |
| `/net` | Network RX/TX counters (loopback excluded) |
| `/security` | Open ports, connected IPs, failed and successful SSH logins in 24 hours (alias `/ip`) |
| `/top` | Top processes by resident memory |
| `/services` | 10 largest services/applications by total memory (alias `/apps`) |
| `/stop <name\|pid>` | Stop a process (`SIGTERM`) or a systemd `.service` (`systemctl stop`) |
| `/kill <name\|pid>` | Force-stop a process or service (`SIGKILL`) |
| `/stop docker:<name>` | Stop a container (`docker stop`; `/kill` uses `docker kill`) |
| `/uptime` | Uptime and load average |
| `/alerts` | Thresholds and active alerts |
| `/ping` | Check that the bot responds |
| `/help` | List commands |
| `/servers` | List servers and their connection state (multi-server mode) |

In multi-server mode the syntax differs slightly; see [Multi-server](#multi-server-one-bot-for-every-server).

## Build and test

Requires a stable Rust toolchain with edition 2024 support (1.85 or newer) and a C linker (`build-essential` on Debian/Ubuntu). `curl` is needed at runtime.

```bash
cargo build --release
cargo test
```

Print a local metrics snapshot without connecting to Telegram:

```bash
./target/release/monitorlite --snapshot
```

## Configure and run

1. Copy `config.example.json` to `config.json` and set `allowed_chat_ids` (and `disk_mounts` or thresholds if needed).
2. Provide the bot token from `@BotFather`:
   - Environment variable: `export TELEGRAM_BOT_TOKEN="123456789:AAH..."`
   - Or a file:
     ```bash
     sudo mkdir -p /etc/monitorlite
     sudo sh -c 'umask 077 && printf "%s" "BOT_TOKEN" > /etc/monitorlite/bot.token'
     ```
3. Validate the configuration:
   ```bash
   ./target/release/monitorlite --config config.json --check-config
   ```
4. Run:
   ```bash
   ./target/release/monitorlite --config config.json
   ```

## Deploy with systemd (recommended)

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin monitorlite
sudo install -m 0755 target/release/monitorlite /usr/local/bin/monitorlite
sudo install -d -o root -g monitorlite -m 0750 /etc/monitorlite
sudo install -o root -g monitorlite -m 0640 config.json /etc/monitorlite/config.json
# /etc/monitorlite/bot.token must be root:monitorlite with mode 0640
sudo install -m 0644 deploy/monitorlite.service /etc/systemd/system/monitorlite.service
sudo systemctl daemon-reload
sudo systemctl enable --now monitorlite
sudo journalctl -u monitorlite -f
```

## Security monitoring

`/security` reads TCP connections from `/proc/net` and `sshd` messages from the journal. MonitorLite also alerts on successful SSH logins (once per user and IP per hour) and when one IP fails 10 or more times within 10 minutes.

The SSH part needs permission to read the journal, which is **not** granted by default. To enable it:

```bash
sudo install -D -m 0644 deploy/journal-access.conf /etc/systemd/system/monitorlite.service.d/journal-access.conf
sudo systemctl daemon-reload && sudo systemctl restart monitorlite
```

This lets the `monitorlite` user read **all** system logs, not only SSH logs.

MonitorLite only observes; it does not block IPs. For automatic blocking, use fail2ban:

```bash
sudo apt install -y fail2ban
sudo systemctl enable --now fail2ban
sudo fail2ban-client status sshd
```

### Know this before using it

- **Bot in a group:** if `allowed_user_ids` is empty, **every member** of an allowed chat can run `/stop` and `/kill`. Set `allowed_user_ids` to restrict them.
- **Do not run it as root** or add the `monitorlite` user to the `docker` group unless you really want the bot to be able to stop anything.
- **A hub without HTTPS** must only be reached over an encrypted VPN such as Tailscale. On a plain LAN the panel password, bot token and agent tokens can be sniffed, and an attacker can replace the `curl ... | sudo sh` install/update script and gain root.
- **Every server holds the bot token.** If one is compromised, revoke the token with `@BotFather`.
- **The hub controls the agents:** whoever controls the hub can run commands on all of them.

## Multi-server (one bot for every server)

Telegram allows only one `getUpdates` consumer per bot. So one server is the **hub**, which reads commands, and the others are **agents**, which fetch commands from the hub. Agents only make outbound connections, so they need no open port. All servers use the same bot token, and each server still sends its own alerts if the hub is down.

| Command | Result |
| :--- | :--- |
| `/servers` | Servers and their online/offline state |
| `/status` | One-line summary per server |
| `/status web1` | Details for one server (also works for `/cpu`, `/mem`, `/disk` and so on) |
| `/stop web1 nginx` | Runs on `web1` only |
| `/stop nginx` | Rejected: the server must be named |

Install the new version on **every** server. An old version using the same bot token keeps competing with the hub for `getUpdates`.

### The easy way: web panel

The hub can serve a web panel that shows all servers and adds agents with one command. It is built into the binary (no framework, CDN or database) and stays off unless configured.

1. Set up Tailscale as in [step 1](#1-set-up-tailscale), then install MonitorLite on the hub as in [Deploy with systemd](#deploy-with-systemd-recommended). Use the latest service file, because the panel stores the agent list in `/var/lib/monitorlite`.
2. Create a panel password and note it down:
   ```bash
   openssl rand -hex 16 | sudo tee /etc/monitorlite/web.password
   sudo chown root:monitorlite /etc/monitorlite/web.password
   sudo chmod 0640 /etc/monitorlite/web.password
   ```
3. Add this to the hub's `/etc/monitorlite/config.json`, using the hub's Tailscale IP:
   ```json
   "cluster": {
     "mode": "hub",
     "listen": "100.101.102.103:8787",
     "agents_file": "/var/lib/monitorlite/agents.json",
     "web_password_file": "/etc/monitorlite/web.password"
   }
   ```
4. Run `sudo systemctl restart monitorlite`, then open `http://100.101.102.103:8787` from a device on your Tailscale network.
5. Click **Tambah server** (add server), enter a name, and run the command shown on that server. The panel shows its status once it connects.

### Updating agents

Install the new version on the hub, click **Update agent** in the panel, copy the command and run it on each agent. Only the binary is replaced; configuration and tokens are kept. If the new version fails to start, the old one is restored.

The panel shows each server's version and binary fingerprint. Agents whose binary differs from the hub's are marked **beda dari hub** (differs from hub). Offline servers show no version.

### Installation notes

The install command downloads the binary from the hub, creates the user and configuration, and starts the service. The target needs Linux with systemd and `curl`, the same architecture as the hub, and an OS no older than the build machine. Chat IDs and alert thresholds are copied from the hub. If MonitorLite is already installed, its configuration is backed up and then replaced.

- The install link is valid for 15 minutes and expires as soon as the server connects. Do not share it: it contains the bot token. If it expires, remove the server in the panel and add it again.
- The panel cannot run `/stop` or `/kill`; those work only from Telegram.
- Adding and removing servers needs no hub restart. Removing a server revokes its token but does not uninstall it. To stop it: `sudo systemctl disable --now monitorlite`.
- Anyone with the panel password can add a server and obtain the bot token, so treat it like admin access.
- If you already have an `agents.json`, move it: `sudo install -o monitorlite -g monitorlite -m 0600 /etc/monitorlite/agents.json /var/lib/monitorlite/agents.json`.

The steps below describe manual installation without the panel.

### 1. Set up Tailscale

Install Tailscale on every server and make sure they are all in the same tailnet. On the future hub, note its IP:

```bash
tailscale ip -4
```

The examples use `100.101.102.103`; replace it with your hub's IP.

- Use the **Tailscale IP**, not the MagicDNS name. MonitorLite rejects `http://server-name` because it cannot verify that the name points to a private network.
- Disable **key expiry** for all servers in the Tailscale admin console (Machines → server menu → Disable key expiry). An expired key disconnects the server until it logs in again.

### 2. Install the hub

Create one token per agent:

```bash
openssl rand -hex 32
```

Store them in `/etc/monitorlite/agents.json`. The hub itself is not listed:

```json
{
  "web1": "TOKEN_WEB1",
  "db1": "TOKEN_DB1"
}
```

```bash
sudo chown root:monitorlite /etc/monitorlite/agents.json
sudo chmod 0640 /etc/monitorlite/agents.json
```

Add to `/etc/monitorlite/config.json`, next to `telegram` and `monitor`:

```json
"cluster": {
  "mode": "hub",
  "listen": "100.101.102.103:8787",
  "agents_file": "/etc/monitorlite/agents.json"
}
```

To make MonitorLite wait for Tailscale at boot, run `sudo systemctl edit monitorlite` and enter:

```ini
[Unit]
After=tailscaled.service
Wants=tailscaled.service
```

If the Tailscale IP is not ready when the hub starts, it exits and systemd retries every 10 seconds.

If the hub uses `ufw`, open the port on the Tailscale interface only:

```bash
sudo ufw allow in on tailscale0 to any port 8787 proto tcp
```

Finally:

```bash
sudo systemctl restart monitorlite
```

Restart the hub whenever you edit `agents.json`.

### 3. Install an agent

Repeat on every other server. Store that server's token in `/etc/monitorlite/agent.token`:

```bash
sudo sh -c 'umask 077 && printf "%s" "TOKEN_WEB1" > /etc/monitorlite/agent.token'
sudo chown root:monitorlite /etc/monitorlite/agent.token
sudo chmod 0640 /etc/monitorlite/agent.token
```

Add to `/etc/monitorlite/config.json`:

```json
"cluster": {
  "mode": "agent",
  "hub_url": "http://100.101.102.103:8787",
  "token_file": "/etc/monitorlite/agent.token"
}
```

`monitor.server_name` (or the hostname when `null`) must match the name in `agents.json` exactly. Names may contain only letters, digits, `.`, `_` and `-`.

```bash
sudo systemctl restart monitorlite
sudo journalctl -u monitorlite -n 20
```

The agent log should show `connected to hub`. Then send `/servers` to the bot.

### 4. Restrict access in Tailscale (recommended)

By default every device in the tailnet can reach the hub port. To limit it to agents and admins (for the panel), tag your servers and use access controls like these:

```json
{
  "tagOwners": {
    "tag:monitor-hub": ["autogroup:admin"],
    "tag:monitor-agent": ["autogroup:admin"]
  },
  "grants": [
    { "src": ["tag:monitor-agent"], "dst": ["tag:monitor-hub"], "ip": ["tcp:8787"] },
    { "src": ["autogroup:admin"], "dst": ["tag:monitor-hub"], "ip": ["tcp:8787"] }
  ]
}
```

Merge this with your existing rules instead of replacing the whole policy, or other access such as SSH may break. It only restricts anything once the default allow-all rule is removed or narrowed.

### If an agent does not connect

From the agent, test the connection to the hub:

```bash
curl -i http://100.101.102.103:8787/v1/poll
```

| Result | Meaning |
| :--- | :--- |
| `401 Unauthorized` | The network is fine (this test sends no token) |
| Timeout | Blocked by Tailscale access controls or a firewall; also try `tailscale ping 100.101.102.103` |
| `Connection refused` | The hub is not running, or `listen` uses another IP or port |

Agent log messages:

| Log | Cause |
| :--- | :--- |
| `HTTP 401: invalid agent token` | Token differs from `agents.json`, or the hub was not restarted |
| `HTTP 403: token belongs to ...` | `server_name` differs from the name in `agents.json` |

If `/status` is answered by different servers in turns, or the hub log shows `Conflict` errors, another server is still reading the same bot: an old version, or one without a `cluster` section.

### Network security

- Hub ↔ agent traffic uses `http://`, encrypted by Tailscale. That is why `listen` and `hub_url` must use Tailscale IPs. Avoid `0.0.0.0`, which also opens the port on public IPs.
- Whoever controls the hub can run `/stop` and `/kill` on every agent, so protect access to it.
- Commands for offline agents are not queued, so an old `/stop` never runs when an agent reconnects.
- Without Tailscale, `https://` is also supported: set `listen` to `127.0.0.1:8787` and put an HTTPS reverse proxy in front.

## License

[MIT](LICENSE)
