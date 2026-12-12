#!/bin/sh
# Instala os scripts de sincronização (Antigravity/agy e Claude Desktop)
# e habilita os timers/watchers de usuário (sync, backup-restic, portwatch, protonplus).
set -e

script_dir="$(cd "$(dirname "$0")" && pwd)"

mkdir -p "${HOME}/antigravity-migracao" "${HOME}/claude-migracao"
install -Dm0755 "${script_dir}/antigravity-migracao/sincronizar_sessoes.py" "${HOME}/antigravity-migracao/sincronizar_sessoes.py"
install -Dm0755 "${script_dir}/antigravity-migracao/reparar_e_reiniciar_desktop.py" "${HOME}/antigravity-migracao/reparar_e_reiniciar_desktop.py"
install -Dm0755 "${script_dir}/claude-migracao/sincronizar_contas.py" "${HOME}/claude-migracao/sincronizar_contas.py"

if systemctl --user daemon-reload >/dev/null 2>&1; then
    for unit in \
        antigravity-sync-sessoes.path \
        antigravity-sync-sessoes.timer \
        claude-sync-contas.path \
        claude-sync-contas.timer \
        backup-restic.timer \
        portwatch-watch.timer \
        protonplus.timer; do
        systemctl --user enable --now "$unit" >/dev/null 2>&1 || true
    done
fi

echo "Scripts de sincronização e timers de usuário configurados."
