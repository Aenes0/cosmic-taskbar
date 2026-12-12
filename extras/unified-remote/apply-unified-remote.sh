#!/bin/sh
# Aplica os ajustes do Unified Remote para Wayland (COSMIC):
# - Separa clique simples/duplo em mouse.down + os.sleep(30) + mouse.up
#   (evita descarte de cliques de 0 ms pelo uinput/compositor)
# - Aumenta a sensibilidade de movimento (MOVE_SCALE = 2.5) com acumulador
# - Habilita e reinicia urserver.service para o usuario atual
set -e

script_dir="$(cd "$(dirname "$0")" && pwd)"
remotes_dir="${HOME}/.urserver/remotes"
bundled_dir="${remotes_dir}/bundled/Unified"

if [ ! -x /opt/urserver/urserver ]; then
    echo "Unified Remote (/opt/urserver/urserver) não instalado; pulando."
    exit 0
fi

# Em um PC novo, popula ~/.urserver/remotes/bundled antes de aplicar os arquivos.
if [ ! -d "${bundled_dir}" ] && [ -d /opt/urserver/remotes ]; then
    mkdir -p "${remotes_dir}/custom" "${remotes_dir}/bundled"
    cp -a /opt/urserver/remotes/. "${remotes_dir}/bundled/"
fi

install -Dm0644 "${script_dir}/Core/Input/remote.lua" "${bundled_dir}/Core/Input/remote.lua"
install -Dm0644 "${script_dir}/Core/Mouse/remote.lua" "${bundled_dir}/Core/Mouse/remote.lua"
install -Dm0644 "${script_dir}/Main/Basic Input/remote.lua" "${bundled_dir}/Main/Basic Input/remote.lua"

if systemctl --user daemon-reload >/dev/null 2>&1; then
    systemctl --user enable urserver.service >/dev/null 2>&1 || true
    systemctl --user restart urserver.service >/dev/null 2>&1 || true
fi

echo "Unified Remote configurado para Wayland (cliques + sensibilidade 2.5x)."
