# MonitorLite

Server monitor ringan dan aman berbasis **Rust** untuk Linux. Mengirim alert otomatis ke Telegram dan mendukung command Telegram interaktif dengan allowlist ketat.

## Fitur Keamanan

- **`#![forbid(unsafe_code)]`**: tidak ada kode `unsafe` di crate ini.
- **Tanpa shell injection**: semua metrik (CPU, RAM, Swap, Disk, Network, Top Process) dibaca langsung dari `/proc` dan `statvfs` (`nix`), tidak pernah memanggil `sh -c`, `ps`, `df`, atau command shell lain.
- **Token aman (`SecretString`)**:
  - Diambil dari `TELEGRAM_BOT_TOKEN` atau `bot_token_file` (peringatan otomatis jika permission file terlalu longgar; sarankan `chmod 600`).
  - `Debug`/`Display` selalu disensor menjadi `[REDACTED]`, termasuk di pesan error/log.
  - Dikirim ke `curl --config -` lewat **stdin** (bukan argumen CLI), sehingga token tidak muncul di `ps` / `/proc/<pid>/cmdline`.
  - Memaksa `--proto =https --tlsv1.2` dengan verifikasi sertifikat TLS penuh.
- **Allowlist wajib**: startup ditolak jika `allowed_chat_ids` kosong. Pesan dari chat/user di luar daftar diabaikan. Mendukung filter tambahan `allowed_user_ids` untuk grup.
- **Command read-only**: hanya command yang di-hardcode (tidak ada `/exec` atau eksekusi perintah arbitrer).
- **HTML escaping**: semua nilai dinamis (hostname, mount point, nama interface, nama proses) di-escape sebelum dikirim ke Telegram.
- **Graceful shutdown**: menangani `SIGINT` dan `SIGTERM` dengan rapi.
- **Anti-spam alert**: mendukung `consecutive_breaches`, `cooldown_secs`, dan `recovery_hysteresis_percent`.
- **Unit systemd hardened**: tersedia di [deploy/monitorlite.service](deploy/monitorlite.service).

## Bukti Pengukuran Ringan (Benchmark Lokal)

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
| **Direct dependencies** | **9 crate** | [Cargo.toml](Cargo.toml) |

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
| `/disk` | Penggunaan disk untuk semua mount terkonfigurasi |
| `/net` | Counter RX/TX jaringan (tanpa loopback) |
| `/top` | Proses teratas berdasarkan penggunaan RAM (RSS) |
| `/services` | 10 service/aplikasi terbesar berdasarkan total RAM (alias `/apps`) |
| `/stop <nama\|pid>` | Menghentikan proses (`SIGTERM`) atau systemd `.service` (`systemctl stop`) |
| `/kill <nama\|pid>` | Paksa hentikan proses atau service (`SIGKILL`) |
| `/stop docker:<nama>` | Menghentikan container (`docker stop`; `/kill` memakai `docker kill`) |
| `/uptime` | Uptime & load average |
| `/alerts` | Konfigurasi threshold & alert yang sedang aktif |
| `/ping` | Cek respons bot |
| `/help` | Daftar command |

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
