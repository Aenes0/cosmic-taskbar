#!/bin/sh
# Carga artificial para provar a prioridade do shell (CPU + memoria), sem instalar nada.
# Uso: scripts/carga.sh start [--segundos N] | stop | status
#   start: padrao 120 s, teto 600 s. Recusa-se a rodar com jogo aberto.
#   stop / status: rodam sempre (parar a carga e a acao segura).
# Dentro do sandbox, reexecuta no host (como scripts/measure.sh).
# CARGA_TESTE=1 pula o reexec e CARGA_SO_FUNCOES=1 so define as funcoes (sem rodar o corpo):
# ambos existem apenas para tests/carga.sh, que roda com binarios falsos no PATH.
set -eu
if [ -z "${CARGA_TESTE:-}" ] && [ -e /.flatpak-info ]; then
    exec flatpak-spawn --host sh "$0" "$@"
fi

PADRAO_S=120
TETO_S=600
TETO_MEM_KB=16777216   # 16 GiB

# Imprime "aberto" ou "fechado". Linhas do painel.py e do portwatch nao contam.
jogo_aberto() {
    _linhas=$({ pgrep -fa 'GTA|proton|wine'; pgrep -fa '[l]arp\.exe|[u]mu-run|[l]arp-launch'; } 2>/dev/null \
        | grep -Ev 'painel\.py|portwatch' || true)
    if [ -n "$_linhas" ]; then echo aberto; else echo fechado; fi
}

travar_se_jogo() {
    if [ "$(jogo_aberto)" = aberto ]; then
        echo "carga: jogo aberto; recusado (feche o jogo antes)" >&2
        exit 1
    fi
}

if [ -n "${CARGA_SO_FUNCOES:-}" ]; then
    return 0
fi

log_dir=${XDG_RUNTIME_DIR:-/tmp}

cmd_start() {
    travar_se_jogo
    dur=$PADRAO_S
    while [ $# -gt 0 ]; do
        case $1 in
            --segundos)
                [ $# -ge 2 ] || { echo "carga: --segundos pede um valor" >&2; exit 2; }
                dur=$2
                shift 2
                ;;
            *) echo "carga: argumento desconhecido: $1" >&2; exit 2 ;;
        esac
    done
    case $dur in
        '' | *[!0-9]*) echo "carga: --segundos deve ser um inteiro positivo" >&2; exit 2 ;;
    esac
    if [ "$dur" -le 0 ] || [ "$dur" -gt "$TETO_S" ]; then
        echo "carga: --segundos deve ficar entre 1 e $TETO_S" >&2
        exit 2
    fi

    nucleos=$(nproc)
    nice_alvo=-8
    if [ -n "$(nice -n "$nice_alvo" true 2>&1)" ]; then
        echo "carga: nice $nice_alvo recusado; usando nice 0" >&2
        nice_alvo=0
    fi

    # Memoria: 85 % de MemAvailable, com teto de 16 GiB.
    disp_kb=$(awk '/^MemAvailable:/{print $2}' /proc/meminfo)
    alvo_kb=$((disp_kb * 85 / 100))
    [ "$alvo_kb" -le "$TETO_MEM_KB" ] || alvo_kb=$TETO_MEM_KB
    alvo_mib=$((alvo_kb / 1024))
    teto_mib=$((alvo_mib + 512))

    # CPU: um laco ocupado por nucleo, metade com nice negativo, cada um limitado por `timeout`.
    systemd-run --user --scope --slice=carga.slice --unit=carga-cpu sh -c '
        dur=$1; nv=$2; n=$3; i=0
        while [ "$i" -lt "$n" ]; do
            if [ $((i % 2)) -eq 0 ] && [ "$nv" != 0 ]; then
                nice -n "$nv" timeout "$dur" sh -c "while :; do :; done" &
            else
                timeout "$dur" sh -c "while :; do :; done" &
            fi
            i=$((i + 1))
        done
        wait
    ' carga-cpu "$dur" "$nice_alvo" "$nucleos" >"$log_dir/carga-cpu.log" 2>&1 &

    # Memoria: aloca e toca cada pagina de 4 KiB, segura ate a duracao acabar.
    # E servico transitorio (nao escopo): escopo rejeita OOMScoreAdjust ("Unknown assignment"),
    # e servico volta logo, sem precisar de `&`.
    systemd-run --user --collect --slice=carga.slice --unit=carga-mem \
        -p MemoryMax="${teto_mib}M" -p OOMScoreAdjust=1000 \
        python3 -c '
import sys, time
t0 = time.monotonic()
alvo = int(sys.argv[1]) * 1024 * 1024
dur = float(sys.argv[2])
buf = bytearray(alvo)
for i in range(0, alvo, 4096):
    buf[i] = 1
time.sleep(max(0.0, dur - (time.monotonic() - t0)))
' "$alvo_mib" "$dur" >"$log_dir/carga-mem.log" 2>&1

    echo "carga: ligada por ${dur}s ($nucleos lacos de CPU, nice $nice_alvo na metade; ${alvo_mib} MiB de memoria). Parar: scripts/carga.sh stop"
}

cmd_stop() {
    systemctl --user stop carga-cpu.scope >/dev/null 2>&1 || true
    systemctl --user stop carga-mem.service >/dev/null 2>&1 || true
    echo "carga: parada"
}

cmd_status() {
    for u in carga-cpu.scope carga-mem.service; do
        estado=$(systemctl --user is-active "$u" 2>/dev/null || true)
        echo "${u%.*}: ${estado:-inativa}"
    done
}

case ${1:-} in
    start) shift; cmd_start "$@" ;;
    stop) cmd_stop ;;
    status) cmd_status ;;
    *) echo "uso: scripts/carga.sh start [--segundos N] | stop | status" >&2; exit 2 ;;
esac
