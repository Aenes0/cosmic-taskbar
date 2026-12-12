#!/bin/sh
# Prova de prioridade do shell sob carga: 200x `cosmic-taskbar ctl ping` (responde `pong <us>`),
# p50/p95/max e, do processo do shell, Nice, cgroup, VmSwap e majflt.
# Sai != 0 se p95_us > 20000 ou VmSwap != 0. Ligue a carga antes: scripts/carga.sh start
# Dentro do sandbox, reexecuta no host (como scripts/measure.sh).
# CARGA_TESTE=1 pula o reexec e CARGA_SO_FUNCOES=1 so define as funcoes: apenas para tests/carga.sh.
set -eu
if [ -z "${CARGA_TESTE:-}" ] && [ -e /.flatpak-info ]; then
    exec flatpak-spawn --host sh "$0" "$@"
fi

N=200
LIMITE_P95_US=20000

# Imprime "aberto" ou "fechado". Linhas do painel.py e do portwatch nao contam.
jogo_aberto() {
    _linhas=$({ pgrep -fa 'GTA|proton|wine'; pgrep -fa '[l]arp\.exe|[u]mu-run|[l]arp-launch'; } 2>/dev/null \
        | grep -Ev 'painel\.py|portwatch' || true)
    if [ -n "$_linhas" ]; then echo aberto; else echo fechado; fi
}

travar_se_jogo() {
    if [ "$(jogo_aberto)" = aberto ]; then
        echo "prioridade: jogo aberto; recusado (feche o jogo antes)" >&2
        exit 1
    fi
}

if [ -n "${CARGA_SO_FUNCOES:-}" ]; then
    return 0
fi

travar_se_jogo

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

pid=$(pgrep -f '^[^ ]*/cosmic-taskbar shell$' | head -1 || true)
[ -n "$pid" ] || { echo "prioridade: o shell nao esta rodando (cosmic-taskbar shell)" >&2; exit 1; }

if ! systemctl --user is-active --quiet carga-cpu.scope 2>/dev/null; then
    echo "aviso: a carga nao esta ligada (scripts/carga.sh start); a medida nao prova prioridade" >&2
fi

i=0
while [ "$i" -lt "$N" ]; do
    saida=$(cosmic-taskbar ctl ping) || { echo "prioridade: 'ctl ping' falhou na rodada $i" >&2; exit 1; }
    set -- $saida
    if [ "${1:-}" != pong ] || [ -z "${2:-}" ]; then
        echo "prioridade: resposta inesperada de 'ctl ping': $saida" >&2
        exit 1
    fi
    echo "$2" >> "$tmp/us"
    i=$((i + 1))
done

sort -n "$tmp/us" > "$tmp/ord"
p50=$(awk -v p=50 '{a[NR]=$1} END{i=int((NR*p+99)/100); if(i<1)i=1; print a[i]}' "$tmp/ord")
p95=$(awk -v p=95 '{a[NR]=$1} END{i=int((NR*p+99)/100); if(i<1)i=1; print a[i]}' "$tmp/ord")
max=$(tail -1 "$tmp/ord")

nice=$(ps -o ni= -p "$pid" | tr -d ' ')
majflt=$(ps -o maj_flt= -p "$pid" | tr -d ' ')
cgroup=$(cut -d: -f3- "/proc/$pid/cgroup" | head -1)
swap=$(awk '/^VmSwap:/{print $2}' "/proc/$pid/status")
swap=${swap:-0}

echo "pid=$pid amostras=$N"
echo "p50_us=$p50 p95_us=$p95 max_us=$max"
echo "Nice=$nice cgroup=$cgroup VmSwap_kB=$swap majflt=$majflt"

rc=0
if [ "$p95" -gt "$LIMITE_P95_US" ]; then
    echo "FALHA: p95_us=$p95 > $LIMITE_P95_US" >&2
    rc=1
fi
if [ "$swap" != 0 ]; then
    echo "FALHA: VmSwap=$swap kB (esperado 0)" >&2
    rc=1
fi
[ "$rc" = 0 ] && echo "prioridade: ok"
exit "$rc"
