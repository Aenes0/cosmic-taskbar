#!/bin/sh
# Tests the load/priority/"before" scripts (scripts/carga.sh, scripts/prioridade.sh,
# scripts/medir-antes.sh, scripts/medir-latencia.sh) with FAKE binaries in the PATH. Nothing real runs: no
# systemd-run, no cosmic-taskbar, no python3, no pgrep of the host.
set -e
root="$(cd "$(dirname "$0")/.." && pwd)"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FALHA: $1"; exit 1; }

mkdir "$tmp/bin"
fixture="$tmp/pgrep.out"
log_sd="$tmp/systemd-run.log"
log_ct="$tmp/cosmic-taskbar.log"
log_other="$tmp/other.log"
: > "$fixture"; : > "$log_sd"; : > "$log_ct"; : > "$log_other"

# pgrep ignores its arguments: it prints whatever the test put in the fixture.
cat > "$tmp/bin/pgrep" <<EOT2
#!/bin/sh
cat "$fixture"
EOT2
# The others only record the call and succeed.
for b in systemd-run systemctl python3 cosmic-taskbar; do
    case $b in
        systemd-run) log=$log_sd ;;
        cosmic-taskbar) log=$log_ct ;;
        *) log=$log_other ;;
    esac
    cat > "$tmp/bin/$b" <<EOT2
#!/bin/sh
echo "$b \$*" >> "$log"
exit 0
EOT2
done
# systemctl also answers `show ... NRestarts ...`: the k-th such call prints line k of nrestarts.seq
# (its last line past the end), so a test can make the shell "restart" in the middle of a measurement.
nr_seq="$tmp/nrestarts.seq"
nr_calls="$tmp/nrestarts.calls"
echo 0 > "$nr_seq"; : > "$nr_calls"
cat > "$tmp/bin/systemctl" <<EOT2
#!/bin/sh
echo "systemctl \$*" >> "$log_other"
case " \$* " in
    *" show "*NRestarts*)
        echo x >> "$nr_calls"
        k=\$((\$(wc -l < "$nr_calls")))
        line=\$(sed -n "\${k}p" "$nr_seq")
        [ -n "\$line" ] || line=\$(tail -n 1 "$nr_seq")
        echo "\$line"
        ;;
esac
exit 0
EOT2
chmod +x "$tmp/bin/"*

PATH="$tmp/bin:$PATH"
export PATH
CARGA_TESTE=1
export CARGA_TESTE
XDG_RUNTIME_DIR="$tmp"
export XDG_RUNTIME_DIR

# (a) game open (a GTA process) -> start refuses, creates no unit
echo "123 /x/GTA5.exe" > "$fixture"
: > "$log_sd"
if sh "$root/scripts/carga.sh" start >/dev/null 2>&1; then fail "(a) start rodou com jogo aberto"; fi
[ ! -s "$log_sd" ] || fail "(a) start criou unidade com jogo aberto"
echo "ok (a) jogo aberto recusa start"

# (b) only painel.py / portwatch lines -> jogo_aberto says "fechado"
printf '%s\n' "456 python3 /y/painel.py" "457 /usr/bin/portwatch --x" > "$fixture"
r=$(CARGA_SO_FUNCOES=1 sh -c '. "$1"; jogo_aberto' sh "$root/scripts/carga.sh")
[ "$r" = "fechado" ] || fail "(b) jogo_aberto devolveu '$r' em vez de fechado"
echo "ok (b) painel.py e portwatch nao contam"

# (b2) the Diretor's pattern: a larp.exe line counts as open
echo "789 /z/larp.exe" > "$fixture"
r=$(CARGA_SO_FUNCOES=1 sh -c '. "$1"; jogo_aberto' sh "$root/scripts/carga.sh")
[ "$r" = "aberto" ] || fail "(b2) larp.exe nao contou como aberto ('$r')"
echo "ok (b2) larp.exe conta como aberto"

# (c) syntax of the scripts
for s in carga prioridade medir-antes medir-latencia; do
    sh -n "$root/scripts/$s.sh" || fail "(c) sh -n scripts/$s.sh"
done
echo "ok (c) sintaxe"

# (d) no game, but absurd durations are refused and create no unit
: > "$fixture"
for n in 9999 601 0 abc ""; do
    : > "$log_sd"
    if sh "$root/scripts/carga.sh" start --segundos "$n" >/dev/null 2>&1; then
        fail "(d) --segundos '$n' foi aceito"
    fi
    [ ! -s "$log_sd" ] || fail "(d) --segundos '$n' criou unidade"
done
echo "ok (d) duracao invalida recusada"

# (d2) no game, valid duration: both units are created with the exact options
: > "$log_sd"
sh "$root/scripts/carga.sh" start --segundos 5 >/dev/null 2>&1 || fail "(d2) start valido falhou"
i=0
while [ "$i" -lt 50 ] && [ "$(wc -l < "$log_sd")" -lt 2 ]; do sleep 0.1; i=$((i+1)); done
grep -q -- '--user --scope --slice=carga.slice --unit=carga-cpu ' "$log_sd" || fail "(d2) sem a unidade carga-cpu"
grep -- '--unit=carga-mem ' "$log_sd" | grep -q -- '-p MemoryMax=[0-9]*M -p OOMScoreAdjust=1000' || fail "(d2) sem a unidade carga-mem com MemoryMax/OOMScoreAdjust"
# a memoria e servico transitorio: escopo rejeita OOMScoreAdjust ("Unknown assignment")
if grep -- '--unit=carga-mem ' "$log_sd" | grep -q -- '--scope'; then fail "(d2) carga-mem nao pode usar --scope"; fi
echo "ok (d2) start valido cria carga-cpu e carga-mem"

# (d3) stop and status run even with the game open
echo "123 /x/GTA5.exe" > "$fixture"
: > "$log_other"
sh "$root/scripts/carga.sh" stop >/dev/null 2>&1 || fail "(d3) stop falhou com jogo aberto"
grep -q 'systemctl --user stop carga-cpu.scope' "$log_other" || fail "(d3) stop nao parou carga-cpu"
grep -q 'systemctl --user stop carga-mem.service' "$log_other" || fail "(d3) stop nao parou carga-mem"
sh "$root/scripts/carga.sh" status >/dev/null 2>&1 || fail "(d3) status falhou com jogo aberto"
echo "ok (d3) stop e status rodam com jogo aberto"

# (e) game open -> prioridade.sh and medir-antes.sh refuse before touching the taskbar
for s in prioridade medir-antes; do
    : > "$log_ct"
    if sh "$root/scripts/$s.sh" >/dev/null 2>&1; then fail "(e) $s.sh rodou com jogo aberto"; fi
    [ ! -s "$log_ct" ] || fail "(e) $s.sh chamou cosmic-taskbar com jogo aberto"
done
echo "ok (e) prioridade e medir-antes recusam com jogo aberto"

# (f) game open -> medir-latencia.sh refuses before calling cosmic-randr, cosmic-taskbar or the load
log_randr="$tmp/cosmic-randr.log"
metas_rc="$tmp/metas.rc"
: > "$log_randr"
# Fake cosmic-randr: two enabled outputs and one disabled one, in the KDL the real one prints.
cat > "$tmp/bin/cosmic-randr" <<EOT2
#!/bin/sh
echo "cosmic-randr \$*" >> "$log_randr"
cat <<'KDL'
output "DP-3" enabled=#true {
    description "LG ultrawide"
    modes {
        mode 3440 1440 144000 current=#true
    }
}
output "HDMI-A-1" enabled=#false {
}
output "DP-1" enabled=#true {
    modes {
    }
}
KDL
EOT2
# Fake cosmic-taskbar: records the call; `ctl latencias zerar` exits with zerar.rc; `ctl metas`
# prints rep-depois and exits with metas.rc.
rep_depois="$tmp/rep-depois"
zerar_rc="$tmp/zerar.rc"
# rep FILE PREVIA MENU INICIAR CLIQUE: a report in the format of latency::Recorder::report.
rep() {
    printf 'previa n=%s p95_ms=90\nmenu n=%s p95_ms=40\niniciar n=%s p95_ms=50\nclique n=%s p95_ms=30\nperdidos=0\n' \
        "$2" "$3" "$4" "$5" > "$1"
}
rep "$rep_depois" 4 4 4 4
echo 0 > "$zerar_rc"
cat > "$tmp/bin/cosmic-taskbar" <<EOT2
#!/bin/sh
echo "cosmic-taskbar \$*" >> "$log_ct"
if [ "\$1 \$2 \$3" = "ctl latencias zerar" ]; then exit "\$(cat "$zerar_rc")"; fi
if [ "\$1 \$2" = "ctl metas" ]; then cat "$rep_depois"; exit "\$(cat "$metas_rc")"; fi
exit 0
EOT2
chmod +x "$tmp/bin/cosmic-randr" "$tmp/bin/cosmic-taskbar"
MEDIR_TESTE=1
export MEDIR_TESTE
echo "123 /x/GTA5.exe" > "$fixture"
for flags in "" "--carga"; do
    : > "$log_ct"; : > "$log_randr"; : > "$log_sd"; : > "$log_other"
    # shellcheck disable=SC2086
    if sh "$root/scripts/medir-latencia.sh" $flags >/dev/null 2>&1; then fail "(f) medir-latencia.sh $flags rodou com jogo aberto"; fi
    [ ! -s "$log_ct" ] || fail "(f) medir-latencia.sh $flags chamou cosmic-taskbar com jogo aberto"
    [ ! -s "$log_randr" ] || fail "(f) medir-latencia.sh $flags chamou cosmic-randr com jogo aberto"
    [ ! -s "$log_sd" ] || fail "(f) medir-latencia.sh $flags ligou a carga com jogo aberto"
done
echo "ok (f) medir-latencia recusa-se com jogo aberto"

# (g) dry run, no game: 2 enabled outputs x 4 verbs x 2 times = 16 `ctl simular` and one `ctl metas`;
# the script leaves with the code of `ctl metas`
: > "$fixture"
MEDIR_VEZES=2
MEDIR_PAUSA=0
export MEDIR_VEZES MEDIR_PAUSA
for rc in 1 0; do
    echo "$rc" > "$metas_rc"
    : > "$log_ct"
    set +e
    sh "$root/scripts/medir-latencia.sh" >/dev/null 2>&1
    got=$?
    set -e
    [ "$got" -eq "$rc" ] || fail "(g) com metas=$rc o script saiu $got"
    [ "$(grep -c '^cosmic-taskbar ctl simular ' "$log_ct")" -eq 16 ] || fail "(g) esperava 16 linhas ctl simular"
    [ "$(grep -c '^cosmic-taskbar ctl metas$' "$log_ct")" -eq 1 ] || fail "(g) esperava 1 linha ctl metas"
    [ "$(tail -n 1 "$log_ct")" = "cosmic-taskbar ctl metas" ] || fail "(g) metas nao foi o ultimo comando"
    [ "$(head -n 1 "$log_ct")" = "cosmic-taskbar ctl latencias zerar" ] || fail "(g) as amostras nao foram zeradas antes do primeiro simular"
    [ "$(grep -c '^cosmic-taskbar ctl latencias zerar$' "$log_ct")" -eq 1 ] || fail "(g) esperava 1 linha ctl latencias zerar"
done
for saida in DP-3 DP-1; do
    for verbo in previa menu iniciar clique; do
        [ "$(grep -c "^cosmic-taskbar ctl simular $verbo $saida\$" "$log_ct")" -eq 2 ] || fail "(g) $verbo em $saida nao rodou 2 vezes"
    done
done
if grep -q 'HDMI-A-1' "$log_ct"; then fail "(g) mediu uma saida desabilitada"; fi
echo "ok (g) modo seco: 16 simular, 1 metas, sai com o codigo do metas"

# (g2) --carga turns the load on and always turns it off when leaving
: > "$log_other"; : > "$log_sd"
echo 0 > "$metas_rc"
sh "$root/scripts/medir-latencia.sh" --carga >/dev/null 2>&1 || fail "(g2) --carga falhou"
i=0
while [ "$i" -lt 50 ] && [ "$(wc -l < "$log_sd")" -lt 2 ]; do sleep 0.1; i=$((i+1)); done
grep -q -- '--unit=carga-cpu ' "$log_sd" || fail "(g2) --carga nao ligou a carga"
grep -q 'systemctl --user stop carga-cpu.scope' "$log_other" || fail "(g2) --carga nao desligou a carga ao sair"
echo "ok (g2) --carga liga e desliga a carga"

# medir OUT ERR [flags]: runs medir-latencia.sh (stdout to OUT, stderr to ERR), its exit code in $medido.
medir() {
    : > "$log_ct"; : > "$log_sd"; : > "$nr_calls"
    set +e
    # shellcheck disable=SC2086
    sh "$root/scripts/medir-latencia.sh" $3 > "$1" 2> "$2"
    medido=$?
    set -e
}
out="$tmp/medir.out"
err="$tmp/medir.err"
echo 0 > "$metas_rc"

# (h) the shell restarted during the measurement (NRestarts 5 -> 6): `lost()` and the samples were
# zeroed with the process, so the measurement is INVALID (code 3) and `ctl metas` is not asked.
printf '%s\n' 5 6 > "$nr_seq"
medir "$out" "$err"
[ "$medido" -eq 3 ] || fail "(h) shell reiniciou durante a medicao e o script saiu $medido (esperava 3)"
grep -q 'NRestarts' "$err" || fail "(h) a mensagem nao cita NRestarts"
grep -qi 'invalida' "$err" || fail "(h) a mensagem nao diz que a medicao e invalida"
if grep -q '^cosmic-taskbar ctl metas' "$log_ct"; then fail "(h) pediu ctl metas de uma medicao invalida"; fi
grep -q '^cosmic-taskbar ctl simular ' "$log_ct" || fail "(h) nem chegou a medir"
# the same NRestarts before and after: valid
printf '%s\n' 6 6 > "$nr_seq"
medir "$out" "$err"
[ "$medido" -eq 0 ] || { cat "$err"; fail "(h) NRestarts igual e o script saiu $medido"; }
echo "ok (h) reinicio do shell durante a medicao invalida (codigo 3)"

# (h2) NRestarts unreadable -> refused before measuring anything
for v in "" abc "-1"; do
    printf '%s\n' "$v" > "$nr_seq"
    medir "$out" "$err"
    [ "$medido" -ne 0 ] || fail "(h2) NRestarts '$v' e o script mediu"
    if grep -q '^cosmic-taskbar ctl simular ' "$log_ct"; then fail "(h2) NRestarts '$v' e o script chamou simular"; fi
    [ ! -s "$log_sd" ] || fail "(h2) NRestarts '$v' e o script ligou a carga"
    if grep -q '^cosmic-taskbar ctl latencias zerar' "$log_ct"; then fail "(h2) NRestarts '$v' e o script zerou antes de le-lo"; fi
done
echo 0 > "$nr_seq"
echo "ok (h2) NRestarts ilegivel recusa antes de medir"

# (i) valid samples per interaction: the shell's n after `zerar`, against N = times x outputs (here
# 10 x 2 = 20). 90 % is the floor: 18/20 passes, 17/20 fails (code 4) even with the goals met.
MEDIR_VEZES=10
export MEDIR_VEZES
rep "$rep_depois" 18 20 20 20
medir "$out" "$err"
[ "$medido" -eq 0 ] || { cat "$err"; fail "(i) 18/20 previas validas (90%) e o script saiu $medido"; }
grep -q 'previa 18/20' "$out" || fail "(i) nao reportou 'previa 18/20'"
for v in 'menu 20/20' 'iniciar 20/20' 'clique 20/20'; do
    grep -q "$v" "$out" || fail "(i) nao reportou '$v'"
done
rep "$rep_depois" 17 20 20 20
medir "$out" "$err"
[ "$medido" -eq 4 ] || fail "(i) 17/20 previas validas (85%) e o script saiu $medido (esperava 4)"
grep -q 'previa 17/20' "$err" || fail "(i) a falha nao cita 'previa 17/20'"
rep "$rep_depois" 18 20 20 17
medir "$out" "$err"
[ "$medido" -eq 4 ] || fail "(i) 17/20 cliques validos e o script saiu $medido (esperava 4)"
# goals missed AND samples short: the samples win (the p95 of too few samples proves nothing)
echo 1 > "$metas_rc"
medir "$out" "$err"
[ "$medido" -eq 4 ] || fail "(i) amostras insuficientes com metas=1 saiu $medido (esperava 4)"
echo 0 > "$metas_rc"
# an interaction missing from the report after (shell gone) counts as 0 valid
printf 'previa n=18 p95_ms=90\nmenu n=20 p95_ms=40\niniciar n=20 p95_ms=50\nperdidos=0\n' > "$rep_depois"
medir "$out" "$err"
[ "$medido" -eq 4 ] || fail "(i) clique ausente do relatorio e o script saiu $medido (esperava 4)"
echo "ok (i) amostras validas por interacao, piso de 90%"

# (j) the shell keeps the newest 512 samples per interaction: N > 512 does not fit and the script
# refuses before touching the shell. 256 x 2 = 512 fits (proved by reaching `zerar`, made to fail
# here so nothing is measured); 257 x 2 = 514 does not.
echo 1 > "$zerar_rc"
MEDIR_VEZES=256
export MEDIR_VEZES
medir "$out" "$err"
[ "$medido" -eq 5 ] || { cat "$err"; fail "(j) N=512 cabe e o script saiu $medido antes de zerar (esperava 5 do zerar falso)"; }
echo 0 > "$zerar_rc"
MEDIR_VEZES=257
export MEDIR_VEZES
medir "$out" "$err" --carga
[ "$medido" -ne 0 ] || fail "(j) N=514 nao cabe em 512 e o script mediu"
[ ! -s "$log_ct" ] || fail "(j) N=514 e o script chamou cosmic-taskbar"
[ ! -s "$log_sd" ] || fail "(j) N=514 e o script ligou a carga"
grep -q '512' "$err" || fail "(j) a mensagem nao cita a janela de 512"
echo "ok (j) N alem da janela de amostras recusa antes de medir"

# (k) `ctl latencias zerar` failed -> refused with code 5, before the load and before measuring
MEDIR_VEZES=2
export MEDIR_VEZES
echo 1 > "$zerar_rc"
for flags in "" "--carga"; do
    medir "$out" "$err" "$flags"
    [ "$medido" -eq 5 ] || fail "(k) zerar falhou ($flags) e o script saiu $medido (esperava 5)"
    if grep -q '^cosmic-taskbar ctl simular ' "$log_ct"; then fail "(k) zerar falhou ($flags) e o script chamou simular"; fi
    [ ! -s "$log_sd" ] || fail "(k) zerar falhou ($flags) e o script ligou a carga"
    grep -q 'zerar' "$err" || fail "(k) a mensagem nao cita o zerar"
done
echo 0 > "$zerar_rc"
rep "$rep_depois" 4 4 4 4
echo "ok (k) zerar que falha recusa antes de medir (codigo 5)"

# (g3) no enabled output -> error, nothing measured
printf '%s\n' 'output "HDMI-A-1" enabled=#false {' '}' > "$tmp/randr-none.kdl"
cat > "$tmp/bin/cosmic-randr" <<EOT2
#!/bin/sh
cat "$tmp/randr-none.kdl"
EOT2
: > "$log_ct"
if sh "$root/scripts/medir-latencia.sh" >/dev/null 2>&1; then fail "(g3) rodou sem nenhuma saida habilitada"; fi
[ ! -s "$log_ct" ] || fail "(g3) chamou cosmic-taskbar sem saida habilitada"
echo "ok (g3) sem saida habilitada e erro"

echo ok
