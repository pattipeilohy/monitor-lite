#!/bin/sh
# Pemasang agent MonitorLite, dibuat oleh hub. Berisi rahasia: jangan dibagikan.
set -eu
umask 077

fail() { echo "GAGAL: $*" >&2; exit 1; }

# Dibungkus fungsi agar unduhan yang terpotong tidak menjalankan skrip setengah jadi.
main() {
    etc=/etc/monitorlite
    bin=/usr/local/bin/monitorlite

    [ "$(id -u)" = 0 ] || fail "jalankan dengan sudo"
    [ "$(uname -s)-$(uname -m)" = "Linux-@ARCH@" ] || fail "hub hanya menyediakan program untuk Linux @ARCH@"
    command -v systemctl >/dev/null || fail "server ini tidak memakai systemd"
    if [ -f "$etc/config.json" ] && grep -q '"mode"[[:space:]]*:[[:space:]]*"hub"' "$etc/config.json"; then
        fail "server ini adalah hub, tidak bisa dijadikan agent"
    fi

    echo "Mengunduh MonitorLite..."
    trap 'rm -f "$bin.new"' EXIT
    curl -fsS --max-time 300 -o "$bin.new" "@URL@/install/@CODE@/monitorlite" || fail "unduhan gagal"
    chmod 0755 "$bin.new"
    "$bin.new" --version || fail "program tidak bisa berjalan di OS ini (glibc terlalu lama?)"

    id monitorlite >/dev/null 2>&1 ||
        useradd --system --user-group --no-create-home --shell /usr/sbin/nologin monitorlite
    mkdir -p "$etc"
    if [ -f "$etc/config.json" ]; then
        backup="$etc/config.json.bak-$(date +%Y%m%d%H%M%S)"
        cp -p "$etc/config.json" "$backup"
        echo "Config lama disimpan di $backup"
    fi
    printf '%s' '@BOT_TOKEN@' > "$etc/bot.token"
    printf '%s' '@AGENT_TOKEN@' > "$etc/agent.token"
    cat > "$etc/config.json" <<'MONITORLITE_EOF'
@CONFIG@
MONITORLITE_EOF
    cat > /etc/systemd/system/monitorlite.service <<'MONITORLITE_EOF'
@SERVICE@
MONITORLITE_EOF
    chown root:monitorlite "$etc" "$etc/bot.token" "$etc/agent.token" "$etc/config.json"
    chmod 0750 "$etc"
    chmod 0640 "$etc/bot.token" "$etc/agent.token" "$etc/config.json"
    chmod 0644 /etc/systemd/system/monitorlite.service
    mv -f "$bin.new" "$bin"

    systemctl daemon-reload
    systemctl enable --quiet monitorlite
    systemctl restart monitorlite
    sleep 3
    systemctl is-active --quiet monitorlite || fail "service tidak berjalan; cek: journalctl -u monitorlite -n 20"
    echo "Selesai: @NAME@ sudah berjalan. Periksa statusnya di panel."
}

main
