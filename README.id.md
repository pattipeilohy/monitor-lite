# MonitorLite

[English](README.md) | **Bahasa Indonesia**

Server monitor ringan dan aman berbasis **Rust** untuk Linux. Mengirim alert otomatis ke Telegram dan mendukung command Telegram interaktif dengan allowlist ketat. Banyak server bisa dipantau lewat satu bot; lihat [Multi-server](#multi-server-satu-bot-untuk-semua-server).

## Fitur Keamanan

- **`#![forbid(unsafe_code)]`**: tidak ada kode `unsafe` di crate ini.
- **Tanpa shell injection**: semua metrik (CPU, RAM, Swap, Disk, Network, Top Process) dibaca langsung dari `/proc` dan `statvfs` (`nix`), tidak pernah memanggil `sh -c`, `ps`, atau `df`. Program luar yang dipanggil hanya `curl`, `systemctl`, `docker`, dan `journalctl`, langsung dengan daftar argumen (tanpa shell).
- **Token aman (`SecretString`)**:
  - Diambil dari `TELEGRAM_BOT_TOKEN` atau `bot_token_file` (peringatan otomatis jika permission file terlalu longgar; sarankan `chmod 600`).
  - `Debug`/`Display` selalu disensor menjadi `[REDACTED]`, termasuk di pesan error/log.
  - Dikirim ke `curl --config -` lewat **stdin** (bukan argumen CLI), sehingga token tidak muncul di `ps` / `/proc/<pid>/cmdline`.
  - Memaksa `--proto =https --tlsv1.2` dengan verifikasi sertifikat TLS penuh.
- **Allowlist wajib**: startup ditolak jika `allowed_chat_ids` kosong. Pesan dari chat/user di luar daftar diabaikan. Mendukung filter tambahan `allowed_user_ids` untuk grup.
- **Command terbatas**: hanya command yang di-hardcode (tidak ada `/exec` atau eksekusi perintah arbitrer). Semuanya read-only kecuali `/stop` dan `/kill`.
- **HTML escaping**: semua nilai dinamis (hostname, mount point, nama interface, nama proses) di-escape sebelum dikirim ke Telegram.
- **Graceful shutdown**: menangani `SIGINT` dan `SIGTERM` dengan rapi.
- **Anti-spam alert**: mendukung `consecutive_breaches`, `cooldown_secs`, dan `recovery_hysteresis_percent`.
- **Unit systemd hardened**: tersedia di [deploy/monitorlite.service](deploy/monitorlite.service).

## Bukti Pengukuran Ringan (Benchmark Lokal)

> Angka di bagian ini berasal dari versi awal (single-server). Versi sekarang lebih besar; binary release-nya sekitar 4 MiB.

Diukur langsung dari binary `target/release/monitorlite` pada lingkungan `Linux 5.2.0 x86_64` (2 vCPU, RAM 3.9 GiB):

| Metrik | Hasil Nyata | Cara Ukur |
| :--- | :--- | :--- |
| **Ukuran binary (release, unstripped)** | **2.46 MiB** (`2,579,120` bytes) | `stat -c '%s bytes' target/release/monitorlite` |
| **Ukuran binary (setelah `strip`)** | **1.79 MiB** (`1,877,304` bytes) | `strip` pada salinan binary release |
| **RAM fisik (`VmRSS` / `VmHWM`)** | **~3.7 MiB** (`3,784–3,828 kB`) | `/proc/<pid>/status` saat `--snapshot` |
| **Waktu CPU per `--snapshot`** | **~3–4 ms** (`~0.001 s` user, `~0.002–0.003 s` sys) | `wait4` / `rusage` (wall time `~0.257 s` karena jeda sampling `/proc/stat`) |
| **Jumlah thread** | **2** | `/proc/<pid>/status` saat `--snapshot` |
| **Library dinamis** | Hanya `libc.so.6`, `libm.so.6`, `libgcc_s.so.1` | `ldd target/release/monitorlite` (tanpa runtime Python/Node/JVM & tanpa `libssl`) |
| **Ukuran source code** | **2,419 baris** (6 file `src/*.rs`, termasuk unit test) | `wc -l src/*.rs` |
| **Direct dependencies** | **12 crate** | [Cargo.toml](Cargo.toml) |

> Catatan: Angka RAM & CPU di atas diukur dari mode `--snapshot`. Saat berjalan sebagai daemon penuh dengan polling Telegram, penggunaan RAM dapat sedikit lebih tinggi terutama saat `curl` dipanggil sementara untuk request HTTPS.

Contoh cara reproduksi di mesin sendiri:

```bash
# Ukuran binary
stat -c '%s bytes' target/release/monitorlite

# Library dinamis yang dibutuhkan
ldd target/release/monitorlite

# Cek RAM (VmRSS/VmHWM) & thread saat --snapshot berjalan
./target/release/monitorlite --snapshot > /dev/null &
PID=$!
sleep 0.2
grep -E '^(VmPeak|VmSize|VmHWM|VmRSS|Threads):' /proc/$PID/status
wait $PID
```

## Command Telegram

| Command | Fungsi |
| :--- | :--- |
| `/status` | Ringkasan lengkap server (uptime, CPU, load, RAM, Swap, Disk, Net) |
| `/cpu` | Penggunaan CPU & load average |
| `/mem` | Detail RAM & Swap |
| `/disk` | Penggunaan disk untuk semua mount terkonfigurasi, plus 5 path terbesar (sedalam 2 level; hanya yang bisa dibaca user service) |
| `/net` | Counter RX/TX jaringan (tanpa loopback) |
| `/security` | Port terbuka, IP yang terhubung, login SSH gagal/berhasil 24 jam (alias `/ip`) |
| `/top` | Proses teratas berdasarkan penggunaan RAM (RSS) |
| `/services` | 10 service/aplikasi terbesar berdasarkan total RAM (alias `/apps`) |
| `/stop <nama\|pid>` | Menghentikan proses (`SIGTERM`) atau systemd `.service` (`systemctl stop`) |
| `/kill <nama\|pid>` | Paksa hentikan proses atau service (`SIGKILL`) |
| `/stop docker:<nama>` | Menghentikan container (`docker stop`; `/kill` memakai `docker kill`) |
| `/uptime` | Uptime & load average |
| `/alerts` | Konfigurasi threshold & alert yang sedang aktif |
| `/ping` | Cek respons bot |
| `/help` | Daftar command |
| `/servers` | Daftar server & status koneksi (mode multi-server) |

Pada mode multi-server, format command sedikit berbeda; lihat [Multi-server](#multi-server-satu-bot-untuk-semua-server).

## Cara Build & Uji Lokal

```bash
cargo build --release
cargo test
```

Lihat snapshot metrik lokal tanpa koneksi Telegram:

```bash
./target/release/monitorlite --snapshot
```

## Konfigurasi & Menjalankan

1. Salin `config.example.json` menjadi `config.json` dan sesuaikan `allowed_chat_ids` (serta `disk_mounts` / threshold bila perlu).
2. Simpan bot token dari `@BotFather`:
   - Via env: `export TELEGRAM_BOT_TOKEN="123456789:AAH..."`
   - Atau via file:
     ```bash
     sudo mkdir -p /etc/monitorlite
     sudo sh -c 'umask 077 && printf "%s" "TOKEN_BOT" > /etc/monitorlite/bot.token'
     ```
3. Validasi konfigurasi:
   ```bash
   ./target/release/monitorlite --config config.json --check-config
   ```
4. Jalankan:
   ```bash
   ./target/release/monitorlite --config config.json
   ```

## Deploy dengan systemd (Direkomendasikan)

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin monitorlite
sudo install -m 0755 target/release/monitorlite /usr/local/bin/monitorlite
sudo install -d -o root -g monitorlite -m 0750 /etc/monitorlite
sudo install -o root -g monitorlite -m 0640 config.json /etc/monitorlite/config.json
# Pastikan /etc/monitorlite/bot.token dimiliki root:monitorlite dengan mode 0640
sudo install -m 0644 deploy/monitorlite.service /etc/systemd/system/monitorlite.service
sudo systemctl daemon-reload
sudo systemctl enable --now monitorlite
sudo journalctl -u monitorlite -f
```

## Keamanan

`/security` membaca koneksi TCP dari `/proc/net` dan log `sshd` dari journal. MonitorLite juga mengirim alert saat ada login SSH berhasil (sekali per user+IP per jam) dan saat satu IP gagal 10 kali atau lebih dalam 10 menit.

Bagian SSH butuh izin membaca journal, yang **tidak** diberikan secara bawaan. Untuk mengaktifkannya:

```bash
sudo install -D -m 0644 deploy/journal-access.conf /etc/systemd/system/monitorlite.service.d/journal-access.conf
sudo systemctl daemon-reload && sudo systemctl restart monitorlite
```

Konsekuensinya, user `monitorlite` dapat membaca **semua** log sistem, bukan hanya log SSH.

MonitorLite hanya memantau dan tidak memblokir IP. Untuk pemblokiran otomatis, pakai fail2ban:

```bash
sudo apt install -y fail2ban
sudo systemctl enable --now fail2ban
sudo fail2ban-client status sshd
```

### Hal yang perlu diketahui sebelum memakai

- **Bot di grup:** bila `allowed_user_ids` kosong, **semua anggota** chat yang diizinkan dapat menjalankan `/stop` dan `/kill`. Isi `allowed_user_ids` untuk membatasinya.
- **Jangan jalankan sebagai root** atau menambahkan user `monitorlite` ke grup `docker`, kecuali Anda memang ingin bot bisa menghentikan apa pun.
- **Hub tanpa HTTPS** hanya boleh diakses lewat VPN terenkripsi seperti Tailscale. Di LAN biasa, password panel, token bot, dan token agent bisa disadap, dan perintah pasang/update `curl ... | sudo sh` bisa diganti penyerang sehingga ia mendapat akses root.
- **Semua server memegang token bot.** Bila satu server dibobol, ganti token lewat `@BotFather`.
- **Hub mengendalikan agent:** siapa pun yang menguasai hub dapat menjalankan command di semua agent.

## Multi-server (Satu Bot untuk Semua Server)

Telegram hanya mengizinkan satu proses `getUpdates` per bot. Karena itu satu server menjadi **hub** yang membaca command, sedangkan server lain menjadi **agent** yang mengambil command dari hub. Agent hanya membuat koneksi keluar, jadi tidak perlu membuka port. Semua server memakai token bot yang sama, dan alert tetap dikirim langsung dari tiap server walaupun hub mati.

| Command | Hasil |
| :--- | :--- |
| `/servers` | Daftar server & status online/offline |
| `/status` | Ringkasan satu baris untuk tiap server |
| `/status web1` | Detail satu server (berlaku juga untuk `/cpu`, `/mem`, `/disk`, dan lainnya) |
| `/stop web1 nginx` | Hanya dijalankan di `web1` |
| `/stop nginx` | Ditolak, server wajib disebut |

Pasang versi baru di **semua** server. Server versi lama yang memakai token bot yang sama akan tetap berebut `getUpdates` dengan hub.

### Cara termudah: panel web

Hub dapat menyajikan panel web untuk memantau semua server dan menambah agent dengan satu perintah. Panel menyatu dengan binary MonitorLite (tanpa framework, CDN, atau database) dan mati bila tidak dikonfigurasi.

1. Siapkan Tailscale seperti di [langkah 1](#1-siapkan-tailscale), lalu pasang MonitorLite di server hub seperti di [Deploy dengan systemd](#deploy-dengan-systemd-direkomendasikan). Pakai file service versi terbaru, karena panel menyimpan daftar agent di `/var/lib/monitorlite`.
2. Buat password panel dan catat hasilnya:
   ```bash
   openssl rand -hex 16 | sudo tee /etc/monitorlite/web.password
   sudo chown root:monitorlite /etc/monitorlite/web.password
   sudo chmod 0640 /etc/monitorlite/web.password
   ```
3. Tambahkan ke `/etc/monitorlite/config.json` hub, dengan IP Tailscale hub:
   ```json
   "cluster": {
     "mode": "hub",
     "listen": "100.101.102.103:8787",
     "agents_file": "/var/lib/monitorlite/agents.json",
     "web_password_file": "/etc/monitorlite/web.password"
   }
   ```
4. Jalankan `sudo systemctl restart monitorlite`, lalu buka `http://100.101.102.103:8787` dari perangkat yang tersambung ke Tailscale.
5. Klik **Tambah server**, isi namanya, lalu jalankan perintah yang muncul di server tersebut. Panel menampilkan status begitu server tersambung.

### Update agent

Pasang versi baru di hub, lalu klik **Update agent** di panel, salin perintahnya, dan jalankan di setiap server agent. Hanya binary yang diganti; config dan token tetap. Bila versi baru gagal berjalan, versi lama dikembalikan.

Panel menampilkan versi dan sidik jari binary tiap server. Agent yang binary-nya berbeda dari hub ditandai **beda dari hub**. Server yang offline tidak menampilkan versi.

### Catatan pemasangan

Perintah itu mengunduh binary langsung dari hub, membuat user dan config, lalu menjalankan service. Syaratnya: server memakai Linux dengan systemd dan `curl`, arsitekturnya sama dengan hub, dan OS-nya tidak lebih lama dari tempat binary dibuat. Chat ID dan threshold alert disalin dari hub. Bila MonitorLite sudah terpasang, config lamanya dicadangkan lalu diganti.

Hal yang perlu diketahui:

- Link pemasangan berlaku 15 menit dan hangus begitu server tersambung. Jangan dibagikan: isinya memuat token bot. Jika kedaluwarsa, hapus server itu dari panel lalu tambahkan lagi.
- Panel tidak bisa menjalankan `/stop` atau `/kill`; keduanya hanya lewat Telegram.
- Menambah dan menghapus server lewat panel tidak perlu restart hub. Menghapus server mencabut tokennya, tetapi tidak menghapus program di server itu. Untuk mematikannya: `sudo systemctl disable --now monitorlite`.
- Siapa pun yang memegang password panel dapat menambah server dan memperoleh token bot, jadi jaga seperti akses admin.
- Bila sudah punya `agents.json`, pindahkan: `sudo install -o monitorlite -g monitorlite -m 0600 /etc/monitorlite/agents.json /var/lib/monitorlite/agents.json`.

Langkah berikut menjelaskan pemasangan manual, tanpa panel.

### 1. Siapkan Tailscale

Pasang Tailscale di semua server dan pastikan semuanya berada di tailnet yang sama. Di server yang akan menjadi hub, catat IP-nya:

```bash
tailscale ip -4
```

Contoh di bawah memakai `100.101.102.103`; ganti dengan IP hub Anda.

- Pakai **IP Tailscale**, bukan nama MagicDNS. MonitorLite menolak `http://nama-server` karena tidak bisa memastikan nama itu mengarah ke jaringan privat.
- Matikan **key expiry** untuk semua server di admin console Tailscale (Machines → menu server → Disable key expiry). Jika key kedaluwarsa, server itu terputus dari hub sampai login ulang.

### 2. Pasang hub

Buat satu token untuk tiap agent:

```bash
openssl rand -hex 32
```

Simpan di `/etc/monitorlite/agents.json`. Hub sendiri tidak perlu dimasukkan:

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

Tambahkan ke `/etc/monitorlite/config.json`, sejajar dengan `telegram` dan `monitor`:

```json
"cluster": {
  "mode": "hub",
  "listen": "100.101.102.103:8787",
  "agents_file": "/etc/monitorlite/agents.json"
}
```

Agar MonitorLite menunggu Tailscale saat boot, jalankan `sudo systemctl edit monitorlite` dan isi:

```ini
[Unit]
After=tailscaled.service
Wants=tailscaled.service
```

Jika IP Tailscale belum siap saat hub dijalankan, hub berhenti dan systemd mencobanya lagi tiap 10 detik.

Bila hub memakai `ufw`, buka port hanya untuk interface Tailscale:

```bash
sudo ufw allow in on tailscale0 to any port 8787 proto tcp
```

Terakhir:

```bash
sudo systemctl restart monitorlite
```

Restart hub setiap kali `agents.json` berubah.

### 3. Pasang agent

Ulangi di tiap server lain. Simpan token milik server itu di `/etc/monitorlite/agent.token`:

```bash
sudo sh -c 'umask 077 && printf "%s" "TOKEN_WEB1" > /etc/monitorlite/agent.token'
sudo chown root:monitorlite /etc/monitorlite/agent.token
sudo chmod 0640 /etc/monitorlite/agent.token
```

Tambahkan ke `/etc/monitorlite/config.json`:

```json
"cluster": {
  "mode": "agent",
  "hub_url": "http://100.101.102.103:8787",
  "token_file": "/etc/monitorlite/agent.token"
}
```

`monitor.server_name` (atau hostname bila `null`) harus sama persis dengan nama di `agents.json`. Nama hanya boleh berisi huruf, angka, `.`, `_`, dan `-`.

```bash
sudo systemctl restart monitorlite
sudo journalctl -u monitorlite -n 20
```

Log agent harus menampilkan `connected to hub`. Setelah itu kirim `/servers` ke bot untuk melihat semua server.

### 4. Batasi akses di Tailscale (disarankan)

Secara bawaan, semua perangkat di tailnet bisa menjangkau port hub. Untuk membatasinya ke agent dan admin (untuk membuka panel), beri tag pada server lalu pakai access control seperti ini di admin console:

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

Gabungkan dengan aturan yang sudah ada, jangan menimpa seluruh kebijakan: akses lain seperti SSH bisa terputus. Aturan ini baru membatasi jika aturan bawaan yang mengizinkan semua akses sudah dihapus atau dipersempit.

### Jika agent tidak tersambung

Dari server agent, uji koneksi ke hub:

```bash
curl -i http://100.101.102.103:8787/v1/poll
```

| Hasil | Arti |
| :--- | :--- |
| `401 Unauthorized` | Jaringan sudah benar (uji ini memang tanpa token) |
| Timeout | Terhalang access control Tailscale atau firewall; cek juga `tailscale ping 100.101.102.103` |
| `Connection refused` | Hub belum berjalan, atau `listen` memakai IP/port lain |

Pesan di log agent:

| Log | Penyebab |
| :--- | :--- |
| `HTTP 401: invalid agent token` | Token berbeda dengan `agents.json`, atau hub belum di-restart |
| `HTTP 403: token belongs to ...` | `server_name` tidak sama dengan nama di `agents.json` |

Jika `/status` dijawab bergantian atau log hub berisi error `Conflict`, masih ada server lain yang membaca bot yang sama: versi lama, atau server tanpa bagian `cluster`.

### Keamanan

- Lalu lintas hub ↔ agent memakai `http://`, tetapi sudah dienkripsi oleh Tailscale. Karena itu `listen` dan `hub_url` harus memakai IP Tailscale. Hindari `0.0.0.0`, yang juga membuka port di IP publik.
- Siapa pun yang menguasai hub dapat menjalankan `/stop` dan `/kill` di semua agent, jadi jaga akses ke hub.
- Command untuk agent yang offline tidak disimpan, sehingga `/stop` lama tidak akan berjalan saat agent tersambung lagi.
- Tanpa Tailscale, `https://` juga didukung: isi `listen` dengan `127.0.0.1:8787` dan pasang reverse proxy HTTPS di depannya.

## Lisensi

[MIT](LICENSE)
