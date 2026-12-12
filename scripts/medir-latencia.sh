#!/bin/sh
# Mede a latencia das interacoes do shell contra a meta da spec (previa <= 150 ms, menu <= 100 ms,
# iniciar <= 120 ms, clique <= 100 ms, nenhum comando perdido).
# Uso: scripts/medir-latencia.sh [--carga]
#   Para cada saida habilitada (cosmic-randr), 100x cada `cosmic-taskbar ctl simular <previa|menu|
#   iniciar|clique> <saida>`, com 300 ms entre elas; ao fim `cosmic-taskbar ctl metas`, que imprime
#   o relatorio e sai com 1 se alguma meta nao foi atingida.
#   --carga: liga scripts/carga.sh start (600 s) durante a medicao e a desliga ao sair.
#   Recusa-se a rodar com jogo aberto (mesmo criterio do carga.sh), antes de tocar em qualquer coisa.
# VALIDADE: as amostras e o contador de perdidos vivem na memoria do shell e zeram a cada queda, entao
#   `perdidos=0` sozinho nao prova nada.
#   - NRestarts de cosmic-taskbar-shell.service e lido antes e depois; se mudou, a medicao e
#     INVALIDA (codigo 3) e `ctl metas` nem e pedido.
#   - Antes de ligar a carga, `ctl latencias zerar` limpa amostras e carimbos do shell; falhou,
#     recusa (codigo 5). Amostras validas de cada interacao = n do relatorio de `ctl metas`, contra
#     N = vezes x saidas; abaixo de 90% em qualquer uma, codigo 4.
#   - O shell guarda as 512 amostras mais novas de cada interacao (latency::KEEP): N > 512 nao cabe
#     e o script recusa antes de tocar no shell (baixe MEDIR_VEZES).
# Codigos: 0 metas atingidas; 1 metas nao atingidas ou recusa; 2 uso; 3 o shell reiniciou durante a
#   medicao; 4 menos de 90% de amostras validas numa interacao; 5 `ctl latencias zerar` falhou.
# LIMITE: mede do comando do applet em diante (o shell simula o que o applet mandaria). O caminho do
#   ponteiro ate o applet confere-se a mao: o host nao tem injecao de entrada.
# Dentro do sandbox, reexecuta no host (como scripts/carga.sh). MEDIR_VEZES (100), MEDIR_PAUSA (0.3)
# e MEDIR_TESTE (pula o reexec) existem para tests/carga.sh, que roda com binarios falsos no PATH.
set -eu
if [ -z "${MEDIR_TESTE:-}" ] && [ -e /.flatpak-info ]; then
    exec flatpak-spawn --host sh "$0" "$@"
fi

SERVICO=cosmic-taskbar-shell.service
JANELA=512        # amostras guardadas por interacao (src/shell/latency.rs, KEEP)
PISO_PCT=90       # amostras validas minimas, em % de N
INTERACOES="previa menu iniciar clique"

dir=$(cd "$(dirname "$0")" && pwd)
vezes=${MEDIR_VEZES:-100}
pausa=${MEDIR_PAUSA:-0.3}
carga=0
for arg in "$@"; do
    case $arg in
        --carga) carga=1 ;;
        *) echo "uso: scripts/medir-latencia.sh [--carga]" >&2; exit 2 ;;
    esac
done
case $vezes in
    ''|*[!0-9]*|0) echo "medir-latencia: MEDIR_VEZES invalido: '$vezes'" >&2; exit 2 ;;
esac

# Traz jogo_aberto (so as funcoes; o corpo do carga.sh nao roda). As atribuicoes antes do `.`
# persistem no shell: nao podem ficar para o carga.sh que `--carga` chama depois. CARGA_TESTE volta
# ao que era (em tests/carga.sh ele vale 1 e evita o reexec no host; fora dali nao existe).
teste_antes=${CARGA_TESTE-}
teste_definido=${CARGA_TESTE+x}
CARGA_SO_FUNCOES=1 CARGA_TESTE=1 . "$dir/carga.sh"
unset CARGA_SO_FUNCOES CARGA_TESTE
if [ -n "$teste_definido" ]; then
    CARGA_TESTE=$teste_antes
    export CARGA_TESTE
fi

# NRestarts do servico do shell; vazio quando nao e um numero.
reinicios() {
    _n=$(systemctl --user show -p NRestarts --value "$SERVICO" 2>/dev/null || true)
    case $_n in
        ''|*[!0-9]*) echo "" ;;
        *) echo "$_n" ;;
    esac
}

# amostras RELATORIO NOME: o n da linha `<nome> n=<n> p95_ms=<x>`; vazio se a linha falta.
amostras() {
    printf '%s\n' "$1" | sed -n "s/^$2 n=\([0-9][0-9]*\) .*/\1/p" | head -n 1
}

if [ "$(jogo_aberto)" = aberto ]; then
    echo "medir-latencia: jogo aberto; recusado (feche o jogo antes)" >&2
    exit 1
fi

# Saidas habilitadas: linhas `output "DP-3" enabled=#true {`.
saidas=$(cosmic-randr list --kdl | sed -n 's/^[[:space:]]*output "\([^"]*\)" enabled=#true.*/\1/p')
if [ -z "$saidas" ]; then
    echo "medir-latencia: nenhuma saida habilitada (cosmic-randr list --kdl)" >&2
    exit 1
fi
esperado=$((vezes * $(printf '%s\n' "$saidas" | wc -l)))
if [ "$esperado" -gt "$JANELA" ]; then
    echo "medir-latencia: N=$esperado amostras por interacao nao cabem na janela de $JANELA do shell (as mais velhas saem) e a contagem de validas nao provaria nada; baixe MEDIR_VEZES" >&2
    exit 1
fi

# Antes de medir (e de ligar a carga): o processo de referencia, e as amostras do shell zeradas.
r_antes=$(reinicios)
if [ -z "$r_antes" ]; then
    echo "medir-latencia: nao li NRestarts de $SERVICO (systemctl --user show); sem ele uma queda no meio passaria despercebida" >&2
    exit 1
fi
if ! cosmic-taskbar ctl latencias zerar; then
    echo "medir-latencia: 'ctl latencias zerar' falhou (o shell esta no ar? e antigo?); sem zerar, amostras de antes contariam como desta medicao" >&2
    exit 5
fi

if [ "$carga" -eq 1 ]; then
    trap 'sh "$dir/carga.sh" stop >/dev/null 2>&1 || true' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    sh "$dir/carga.sh" start --segundos 600
fi

falhas=0
for saida in $saidas; do
    for verbo in $INTERACOES; do
        echo "medir-latencia: $saida: $verbo x$vezes"
        i=0
        while [ "$i" -lt "$vezes" ]; do
            if ! cosmic-taskbar ctl simular "$verbo" "$saida"; then
                falhas=$((falhas + 1))
            fi
            sleep "$pausa"
            i=$((i + 1))
        done
    done
done
if [ "$falhas" -gt 0 ]; then
    echo "medir-latencia: $falhas comandos simular falharam (o shell esta no ar?)" >&2
fi

r_depois=$(reinicios)
if [ "$r_depois" != "$r_antes" ]; then
    echo "medir-latencia: medicao INVALIDA: o shell reiniciou durante a medicao (NRestarts de $SERVICO: $r_antes -> ${r_depois:-ilegivel}); amostras e perdidos zeraram com o processo (journalctl --user -u $SERVICO)" >&2
    exit 3
fi

codigo=0
rel_depois=$(cosmic-taskbar ctl metas) || codigo=$?
printf '%s\n' "$rel_depois"

curtas=""
for nome in $INTERACOES; do
    validas=$(amostras "$rel_depois" "$nome")
    validas=${validas:-0}
    echo "medir-latencia: amostras validas $nome $validas/$esperado"
    if [ $((validas * 100)) -lt $((esperado * PISO_PCT)) ]; then
        curtas="$curtas $nome $validas/$esperado"
    fi
done
if [ -n "$curtas" ]; then
    echo "medir-latencia: medicao INVALIDA: menos de $PISO_PCT% de amostras validas em:$curtas" >&2
    exit 4
fi
exit "$codigo"
