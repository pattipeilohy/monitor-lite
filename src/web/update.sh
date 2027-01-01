#!/bin/sh
# Update agent MonitorLite, dibuat oleh hub. Hanya mengganti program; config dan token tetap.
set -eu

fail() { echo "GAGAL: $*" >&2; exit 1; }

# Dibungkus fungsi agar unduhan yang terpotong tidak menjalankan skrip setengah jadi.
main() {
    config=/etc/monitorlite/config.json
    bin=/usr/local/bin/monitorlite

    [ "$(id -u)" = 0 ] || fail "jalankan dengan sudo"
    [ "$(uname -s)-$(uname -m)" = "Linux-@ARCH@" ] || fail "hub hanya menyediakan program untuk Linux @ARCH@"
    [ -x "$bin" ] && [ -f "$config" ] || fail "MonitorLite belum terpasang; pakai Tambah server di panel"
    if grep -q '"mode"[[:space:]]*:[[:space:]]*"hub"' "$config"; then
        fail "server ini adalah hub, update dilakukan manual"
    fi

    echo "Mengunduh MonitorLite..."
    trap 'rm -f "$bin.new"' EXIT
    curl -fsS --max-time 300 -o "$bin.new" "@URL@/update/@CODE@/monitorlite" || fail "unduhan gagal"
    chmod 0755 "$bin.new"
    "$bin.new" --version || fail "program tidak bisa berjalan di OS ini (glibc terlalu lama?)"

    cp -p "$bin" "$bin.old"
    mv -f "$bin.new" "$bin"
    if ! { systemctl restart monitorlite && sleep 3 && systemctl is-active --quiet monitorlite; }; then
        mv -f "$bin.old" "$bin"
        systemctl restart monitorlite || true
        fail "versi baru tidak berjalan, dikembalikan ke versi lama; cek: journalctl -u monitorlite -n 20"
    fi
    echo "Selesai: agent sudah diperbarui."
}

main
