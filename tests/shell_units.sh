#!/bin/sh
# Verifies the shell's systemd units (data/shell/) and the install that puts them in place.
#  1. The three files are copied to a temporary directory (@bindir@ replaced), checked with
#     `systemd-analyze --user verify`, and the keys that carry the shell's guarantees are grepped.
#  2. install.sh runs on a minimal COPY of the repository, in a temporary HOME, with every
#     command that touches the session (cargo, systemctl, pkill, ...) replaced by a stub that
#     only logs its call. Never installs, enables or restarts anything for real.
set -eu
root="$(cd "$(dirname "$0")/.." && pwd)"
src="$root/data/shell"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FALHA: $1"; exit 1; }

# ---------------------------------------------------------------- 1. the units
for f in cosmic-taskbar-shell.socket.in cosmic-taskbar-shell.service.in taskbarshell.slice; do
    [ -f "$src/$f" ] || fail "arquivo ausente: data/shell/$f"
done
[ ! -e "$src/cosmic-taskbar.slice" ] || fail "data/shell/cosmic-taskbar.slice deveria ter sido apagada (o hifen aninha a slice em cosmic.slice)"

# The binary only needs to exist and be executable for `verify`; a stub stands in
# for the installed one so the units are what is being checked.
mkdir "$tmp/bin" "$tmp/units"
printf '#!/bin/sh\nexit 0\n' > "$tmp/bin/cosmic-taskbar"
chmod +x "$tmp/bin/cosmic-taskbar"

sed "s|@bindir@|$tmp/bin|g" "$src/cosmic-taskbar-shell.socket.in"  > "$tmp/units/cosmic-taskbar-shell.socket"
sed "s|@bindir@|$tmp/bin|g" "$src/cosmic-taskbar-shell.service.in" > "$tmp/units/cosmic-taskbar-shell.service"
sed "s|@bindir@|$tmp/bin|g" "$src/taskbarshell.slice"              > "$tmp/units/taskbarshell.slice"

out=$(systemd-analyze --user verify \
    "$tmp/units/cosmic-taskbar-shell.socket" \
    "$tmp/units/cosmic-taskbar-shell.service" \
    "$tmp/units/taskbarshell.slice" 2>&1) || true
if [ -n "$out" ]; then
    echo "$out"
    fail "systemd-analyze verify reportou problemas"
fi

check() { # file, literal key (the whole line)
    grep -qxF -- "$2" "$tmp/units/$1" || fail "$1 sem a chave: $2"
}
check cosmic-taskbar-shell.service Restart=always
check cosmic-taskbar-shell.service MemorySwapMax=0
check cosmic-taskbar-shell.service Slice=taskbarshell.slice
check cosmic-taskbar-shell.service Type=notify
check cosmic-taskbar-shell.socket 'ListenStream=%t/cosmic-taskbar/shell.sock'
check taskbarshell.slice CPUWeight=1000
check taskbarshell.slice MemoryMin=96M
# Restart after a crash: fixed and fast (spec: the shell is back in <= 1 s). RestartSteps /
# RestartMaxDelaySec grow the delay up to seconds after a few crashes in a row (measured 3-6 s).
svc="$tmp/units/cosmic-taskbar-shell.service"
check cosmic-taskbar-shell.service RestartSec=100ms
[ "$(grep -c '^RestartSec=' "$svc")" = 1 ] || fail "cosmic-taskbar-shell.service deve ter um unico RestartSec"
bad=$(grep -E '^(RestartSteps|RestartMaxDelaySec)=' "$svc" || true)
if [ -n "$bad" ]; then
    echo "$bad"
    fail "cosmic-taskbar-shell.service escalona o reinicio (passa de 1 s apos quedas seguidas)"
fi
# A start limit that stops a crash loop at startup (with 100 ms fixed it would spin forever) but
# never locks the bar after a short run of crashes: finite, at least 20 starts per window, a
# window of at most 2 min, and in [Unit] (where systemd reads it).
unit_section=$(sed -n '/^\[Unit\]/,/^\[Service\]/p' "$svc")
interval=$(printf '%s\n' "$unit_section" | sed -n 's/^StartLimitIntervalSec=//p')
burst=$(printf '%s\n' "$unit_section" | sed -n 's/^StartLimitBurst=//p')
printf '%s\n' "$interval" | grep -Eqx '[0-9]+s?' || fail "StartLimitIntervalSec ausente de [Unit] ou fora do formato <N>s: '$interval'"
printf '%s\n' "$burst" | grep -Eqx '[0-9]+' || fail "StartLimitBurst ausente de [Unit] ou nao numerico: '$burst'"
interval=${interval%s}
[ "$interval" -gt 0 ] || fail "StartLimitIntervalSec=0 deixa um laco de queda girar para sempre"
[ "$interval" -le 120 ] || fail "StartLimitIntervalSec=${interval}s: janela longa demais"
[ "$burst" -ge 20 ] || fail "StartLimitBurst=$burst trava a barra numa sequencia curta de quedas"
[ "$(grep -c '^StartLimit' "$svc")" = 2 ] || fail "StartLimit* repetido ou fora de [Unit]"
# The apps the shell launches are born as ITS children and only afterwards move to a scope of their
# own (src/shared/desktop_exec.rs, shared/spawn.rs), so they inherit whatever the unit sets on the
# process: NoNewPrivileges, Nice, scheduling, capability, sandbox and Limit* options. Real case: sudo
# broken in the terminal opened from the menu (NoNewPrivileges=yes). The shell's priority lives in its
# slice (cgroup weights, not inherited by the scope); the unit carries none of these.
inheritable='NoNewPrivileges|Nice|CPUSchedulingPolicy|CPUSchedulingPriority|CPUSchedulingResetOnFork|IOSchedulingClass|IOSchedulingPriority|CapabilityBoundingSet|AmbientCapabilities|SecureBits|LockPersonality|Personality|RestrictNamespaces|RestrictRealtime|RestrictSUIDSGID|RestrictAddressFamilies|SystemCallFilter|SystemCallArchitectures|MemoryDenyWriteExecute|Protect[A-Za-z]*|PrivateTmp|PrivateDevices|PrivateUsers|PrivateNetwork|ReadOnlyPaths|ReadWritePaths|InaccessiblePaths|UMask|Limit[A-Za-z]*'
bad=$(grep -E "^($inheritable)=" "$tmp/units/cosmic-taskbar-shell.service" || true)
if [ -n "$bad" ]; then
    echo "$bad"
    fail "cosmic-taskbar-shell.service tem opcoes que os apps lancados pelo shell herdam"
fi
grep -q '^MemoryLow=' "$tmp/units/taskbarshell.slice" || fail "taskbarshell.slice sem MemoryLow"
grep -q '^IOWeight=' "$tmp/units/taskbarshell.slice" || fail "taskbarshell.slice sem IOWeight"
# A hyphen in a slice's name nests it under the part before it (cosmic-taskbar.slice sat inside
# cosmic.slice): the shell's slice has none, so it is a child of the user manager's root.
slice_name=$(sed -n 's/^Slice=//p' "$tmp/units/cosmic-taskbar-shell.service")
case "$slice_name" in *-*) fail "o nome da slice tem hifen: $slice_name" ;; esac
case "$(basename "$src/taskbarshell.slice")" in *-*) fail "o arquivo da slice tem hifen" ;; esac
echo "ok unidades"

# ---------------------------------------------------------------- 2. install.sh
# The proto version install.sh reads, to compare with what it records.
proto_of() { sed -n 's/^pub const PROTO_VERSION: u16 = \([0-9][0-9]*\);.*/\1/p' "$1"; }
real_proto=$(proto_of "$root/src/shell/proto.rs")
[ -n "$real_proto" ] || fail "nao li PROTO_VERSION em src/shell/proto.rs"

# Everything that touches the session is a stub that only logs its call.
export STUB_LOG="$tmp/calls.log"
stubs="$tmp/stubs"
mkdir "$stubs"
for n in systemctl pkill pgrep gsettings busctl notify-send cosmic-panel systemd-run sudo udevadm fc-list fc-cache; do
    printf '#!/bin/sh\necho "%s $*" >> "$STUB_LOG"\nexit 0\n' "$n" > "$stubs/$n"
    chmod +x "$stubs/$n"
done
cat > "$stubs/cargo" <<'EOT'
#!/bin/sh
echo "cargo $*" >> "$STUB_LOG"
case "$1" in
    build)
        mkdir -p target/release
        printf '#!/bin/sh\nexit 0\n' > target/release/cosmic-taskbar
        chmod +x target/release/cosmic-taskbar
        ;;
esac
exit 0
EOT
chmod +x "$stubs/cargo"

# A minimal copy of the repository: no greeter/, no unified-remote, extras/bin/* only stubs.
copy="$tmp/repo"
mkdir -p "$copy/src/shell"
cp -p "$root/install.sh" "$root/setup.sh" "$copy/"
cp -a "$root/scripts" "$root/data" "$copy/"
cp -a "$root/extras" "$copy/"
rm -rf "$copy/extras/greeter" "$copy/extras/unified-remote" "$copy/extras/bin"
mkdir "$copy/extras/bin"
for tool in "$root"/extras/bin/*; do
    n=$(basename "$tool")
    printf '#!/bin/sh\necho "%s $*" >> "$STUB_LOG"\n[ ! -e "$STUB_FAIL/%s" ] || exit 1\nexit 0\n' "$n" "$n" > "$copy/extras/bin/$n"
    chmod +x "$copy/extras/bin/$n"
done
cp -p "$root/src/shell/proto.rs" "$copy/src/shell/proto.rs"
export STUB_FAIL="$tmp/fail"
mkdir "$STUB_FAIL"

# run_install HOME [args...]: install.sh from the copy, the session's environment all temporary.
run_install() {
    _h="$1"; shift
    mkdir -p "$_h/state" "$_h/config" "$_h/data" "$_h/run"
    (
        cd "$copy"
        unset CARGO_TARGET_DIR
        HOME="$_h" XDG_CONFIG_HOME="$_h/config" XDG_STATE_HOME="$_h/state" \
        XDG_DATA_HOME="$_h/data" XDG_RUNTIME_DIR="$_h/run" \
        DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent \
        PATH="$stubs:$PATH" sh ./install.sh "$@" </dev/null
    )
}

# (a) a prefix that is not ~/.local, with what the old install left behind.
h1="$tmp/home-a"
pfx="$tmp/pfx"
units="$pfx/share/systemd/user"
dbus="$pfx/share/dbus-1/services"
mkdir -p "$units" "$dbus" "$h1/.config/systemd/user"
for f in central-clipboard.service central-notifications.service central-panels.service \
         cosmic-switcher.service logi-osd.service cosmic-taskbar.slice; do
    : > "$units/$f"
done
: > "$dbus/org.freedesktop.Notifications.service"
: > "$dbus/others-package.service"
: > "$h1/.config/systemd/user/central-clipboard.service"
: > "$h1/.config/systemd/user/logi-osd.service"
: > "$STUB_LOG"
run_install "$h1" "$pfx" > "$tmp/out-a.txt" 2>&1 || { cat "$tmp/out-a.txt"; fail "install.sh com prefixo temporario falhou"; }
grep -q '^cargo build --release --locked' "$STUB_LOG" || fail "o build nao e 'cargo build --release --locked'"
for pat in "$units"/central-*.service "$h1"/.config/systemd/user/central-*.service; do
    [ ! -e "$pat" ] || fail "sobrou $pat"
done
for f in "$units/cosmic-switcher.service" "$units/logi-osd.service" "$units/cosmic-taskbar.slice" \
         "$h1/.config/systemd/user/logi-osd.service" "$dbus/org.freedesktop.Notifications.service"; do
    [ ! -e "$f" ] || fail "sobrou $f"
done
[ -f "$units/taskbarshell.slice" ] || fail "taskbarshell.slice nao foi instalada"
[ -f "$units/cosmic-taskbar-shell.service" ] || fail "cosmic-taskbar-shell.service nao foi instalada"
[ -f "$dbus/others-package.service" ] || fail "o install apagou um arquivo do dbus que nao e nosso"
n_dbus=0
for f in "$dbus"/*.service; do
    [ "$(basename "$f")" = others-package.service ] && continue
    n_dbus=$((n_dbus + 1))
    grep -qx 'SystemdService=cosmic-taskbar-shell.service' "$f" || fail "$(basename "$f") nao aponta para o shell"
done
[ "$n_dbus" -ge 4 ] || fail "esperava os 4 arquivos de dbus (Clipboard, Notifications, Panels, Switcher), achei $n_dbus"
for l in cosmic-ext-applet-taskbar cosmic-ext-applet-start cosmic-ext-applet-central logi-osd; do
    [ -L "$pfx/bin/$l" ] || fail "faltou o link $l"
done
if grep -q '^systemctl\|^pkill\|^reiniciar-painel' "$STUB_LOG"; then
    cat "$STUB_LOG"; fail "um prefixo que nao e ~/.local mexeu na sessao"
fi
echo "ok instalacao em prefixo temporario"

# (b) the plain ~/.local install: the panel restarts when the protocol's version changes.
h2="$tmp/home-b"
state="$h2/state/cosmic-taskbar/proto_version"
restarts() { grep -c '^reiniciar-painel' "$STUB_LOG" || true; }
: > "$STUB_LOG"
run_install "$h2" > "$tmp/out-b1.txt" 2>&1 || { cat "$tmp/out-b1.txt"; fail "install.sh em ~/.local (1) falhou"; }
[ "$(restarts)" = 1 ] || { cat "$STUB_LOG"; fail "1a instalacao deveria reiniciar o painel uma vez"; }
[ "$(cat "$state" 2>/dev/null)" = "$real_proto" ] || fail "estado gravado ($(cat "$state" 2>/dev/null)) difere da versao do proto.rs ($real_proto)"
[ "$(grep -c '^pkill .*(menu|tools|taskbar-popups)\$' "$STUB_LOG")" = 1 ] || { cat "$STUB_LOG"; fail "esperava exatamente um pkill dos residentes antigos"; }
first_setup=$(grep -n '^gsettings' "$STUB_LOG" | head -1 | cut -d: -f1)
first_restart=$(grep -n '^reiniciar-painel' "$STUB_LOG" | head -1 | cut -d: -f1)
[ -n "$first_setup" ] && [ "$first_setup" -lt "$first_restart" ] || fail "o painel reiniciou antes do setup.sh"
grep -q 'RUST_LOG' "$copy/install.sh" && fail "install.sh define RUST_LOG"
[ -f "$h2/config/cosmic/com.system76.CosmicSettings.Shortcuts/v1/custom" ] || fail "o setup.sh nao rodou no HOME temporario"

: > "$STUB_LOG"
run_install "$h2" > "$tmp/out-b2.txt" 2>&1 || fail "install.sh em ~/.local (2) falhou"
[ "$(restarts)" = 0 ] || fail "2a instalacao (mesma versao) nao deveria reiniciar o painel"

sed -i "s/^\(pub const PROTO_VERSION: u16 = \)[0-9]*;/\199;/" "$copy/src/shell/proto.rs"
[ "$(proto_of "$copy/src/shell/proto.rs")" = 99 ] || fail "nao consegui mudar a versao na copia"
: > "$STUB_LOG"
run_install "$h2" > "$tmp/out-b3.txt" 2>&1 || fail "install.sh em ~/.local (3) falhou"
[ "$(restarts)" = 1 ] || fail "versao nova deveria reiniciar o painel"
[ "$(cat "$state")" = 99 ] || fail "versao nova nao foi gravada"

sed -i "s/^\(pub const PROTO_VERSION: u16 = \)[0-9]*;/\1100;/" "$copy/src/shell/proto.rs"
: > "$copy/../fail/reiniciar-painel"
: > "$STUB_LOG"
run_install "$h2" > "$tmp/out-b4.txt" 2>&1 || fail "install.sh em ~/.local (4) falhou"
[ "$(restarts)" = 1 ] || fail "deveria ter tentado reiniciar o painel"
[ "$(cat "$state")" = 99 ] || fail "reinicio que falhou nao pode gravar a versao"
grep -qi 'reiniciar-painel\|painel' "$tmp/out-b4.txt" || fail "reinicio que falhou nao avisou"
rm -f "$STUB_FAIL/reiniciar-painel"

# an unreadable version: warns, restarts, records nothing.
sed -i '/PROTO_VERSION/d' "$copy/src/shell/proto.rs"
: > "$STUB_LOG"
run_install "$h2" > "$tmp/out-b5.txt" 2>&1 || fail "install.sh em ~/.local (5) falhou"
[ "$(restarts)" = 1 ] || fail "versao ilegivel deveria reiniciar o painel"
[ "$(cat "$state")" = 99 ] || fail "versao ilegivel nao pode gravar nada"
grep -qi 'PROTO_VERSION\|versao\|version' "$tmp/out-b5.txt" || fail "versao ilegivel nao avisou"
echo "ok reinicio do painel por versao"

# (c) the update leaves the panel's restart to install.sh.
if grep -v '^[[:space:]]*#' "$root/extras/bin/cosmic-taskbar-update" | grep -q 'reiniciar-painel'; then
    fail "cosmic-taskbar-update ainda chama reiniciar-painel"
fi
echo "ok update"

echo ok
