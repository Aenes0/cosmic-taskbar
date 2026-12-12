#!/bin/sh
# Medicao "antes" (versao INSTALADA hoje, sob a mesma carga de scripts/carga.sh):
#   - 50x o tempo de `cosmic-taskbar --menu` voltar (abre) e de voltar de novo (fecha);
#   - 50x o tempo de conectar e escrever a linha "HideAll" em $XDG_RUNTIME_DIR/cosmic-taskbar-popups.sock;
#   - p50/p95 de cada uma e o VmSwap de cada processo cosmic-taskbar.
# Dentro do sandbox, reexecuta no host (como scripts/measure.sh).
# CARGA_TESTE=1 pula o reexec e CARGA_SO_FUNCOES=1 so define as funcoes: apenas para tests/carga.sh.
set -eu
if [ -z "${CARGA_TESTE:-}" ] && [ -e /.flatpak-info ]; then
    exec flatpak-spawn --host sh "$0" "$@"
fi

N=50

# Imprime "aberto" ou "fechado". Linhas do painel.py e do portwatch nao contam.
jogo_aberto() {
    _linhas=$({ pgrep -fa 'GTA|proton|wine'; pgrep -fa '[l]arp\.exe|[u]mu-run|[l]arp-launch'; } 2>/dev/null \
        | grep -Ev 'painel\.py|portwatch' || true)
    if [ -n "$_linhas" ]; then echo aberto; else echo fechado; fi
}

travar_se_jogo() {
    if [ "$(jogo_aberto)" = aberto ]; then
        echo "medir-antes: jogo aberto; recusado (feche o jogo antes)" >&2
        exit 1
    fi
}

# Le microssegundos (um por linha) em stdin e imprime "<rotulo>: p50_us=.. p95_us=.. max_us=..".
resumo() {
    sort -n | awk -v r="$1" '{a[NR]=$1} END{
        if (NR == 0) { print r ": sem amostras"; exit }
        i50=int((NR*50+99)/100); i95=int((NR*95+99)/100)
        if (i50<1) i50=1; if (i95<1) i95=1
        printf "%s: n=%d p50_us=%s p95_us=%s max_us=%s\n", r, NR, a[i50], a[i95], a[NR]
    }'
}

agora_us() { echo $(($(date +%s%N) / 1000)); }

if [ -n "${CARGA_SO_FUNCOES:-}" ]; then
    return 0
fi

travar_se_jogo

if ! systemctl --user is-active --quiet carga-cpu.scope 2>/dev/null; then
    echo "aviso: a carga nao esta ligada (scripts/carga.sh start); a medida 'antes' fica sem carga" >&2
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# `--menu` alterna: a 1a chamada abre, a 2a fecha. Cada chamada e uma amostra.
i=0
while [ "$i" -lt "$N" ]; do
    t0=$(agora_us); cosmic-taskbar --menu >/dev/null 2>&1 || true; t1=$(agora_us)
    echo $((t1 - t0)) >> "$tmp/abre"
    sleep 0.5
    t0=$(agora_us); cosmic-taskbar --menu >/dev/null 2>&1 || true; t1=$(agora_us)
    echo $((t1 - t0)) >> "$tmp/fecha"
    sleep 0.5
    i=$((i + 1))
done

# Conecta no socket dos popups e escreve a linha "HideAll" (um unico processo python, para a partida do
# interpretador nao entrar na medida).
python3 -I -c '
import os, socket, sys, time
caminho = os.path.join(os.environ.get("XDG_RUNTIME_DIR") or "/tmp", "cosmic-taskbar-popups.sock")
for _ in range(int(sys.argv[1])):
    t0 = time.perf_counter()
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(caminho)
    s.sendall(b"\"HideAll\"\n")
    s.close()
    print(int((time.perf_counter() - t0) * 1e6))
    time.sleep(0.05)
' "$N" > "$tmp/socket" || echo "medir-antes: falha ao escrever no socket dos popups" >&2

resumo "menu_abre" < "$tmp/abre"
resumo "menu_fecha" < "$tmp/fecha"
resumo "socket_hideall" < "$tmp/socket"

for pid in $(pgrep -f '/cosmic-taskbar( |$)' || true); do
    swap=$(awk '/^VmSwap:/{print $2}' "/proc/$pid/status" 2>/dev/null || true)
    cmd=$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null || true)
    echo "VmSwap_kB=${swap:-?} pid=$pid cmd=$cmd"
done
