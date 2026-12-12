#!/bin/sh
# Tests setup.sh's Alt+Tab / Super+Tab shortcuts (busctl -> `cosmic-taskbar ctl switcher`) on a
# temporary HOME; never touches the user's configuration or session: every command that does is
# a stub that only logs its call.
set -eu
root="$(cd "$(dirname "$0")/.." && pwd)"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "FALHA: $1"; exit 1; }

export STUB_LOG="$tmp/calls.log"
stubs="$tmp/stubs"
mkdir "$stubs"
for n in cargo systemctl pkill pgrep gsettings busctl notify-send cosmic-panel systemd-run sudo udevadm fc-list fc-cache; do
    printf '#!/bin/sh\necho "%s $*" >> "$STUB_LOG"\nexit 0\n' "$n" > "$stubs/$n"
    chmod +x "$stubs/$n"
done

home="$tmp/home"
mkdir -p "$home/config" "$home/state" "$home/data" "$home/run"
cfg="$home/config/cosmic/com.system76.CosmicSettings.Shortcuts/v1"
custom="$cfg/custom"
bin="$home/.local/bin/cosmic-taskbar"

run_setup() { # [args...]
    (
        cd "$root"
        unset CARGO_TARGET_DIR
        HOME="$home" XDG_CONFIG_HOME="$home/config" XDG_STATE_HOME="$home/state" \
        XDG_DATA_HOME="$home/data" XDG_RUNTIME_DIR="$home/run" \
        DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent \
        PATH="$stubs:$PATH" sh ./setup.sh "$@" </dev/null >/dev/null 2>&1
    )
}
count() { grep -c -- "$1" "$custom" || true; }
check_four() {
    [ "$(count 'ctl switcher')" = 4 ] || { cat "$custom"; fail "$1: esperava 4 'ctl switcher'"; }
    [ "$(count 'ctl switcher mostrar')" = 2 ] || fail "$1: esperava 2 'mostrar'"
    [ "$(count 'ctl switcher voltar')" = 2 ] || fail "$1: esperava 2 'voltar'"
    [ "$(count busctl)" = 0 ] || fail "$1: sobrou busctl"
    [ "$(count 'ShowSwitcherOn')" = 0 ] || fail "$1: sobrou ShowSwitcherOn"
    # $COSMIC_ACTIVE_OUTPUT stays literal for the compositor's shell to expand; the binary is expanded.
    [ "$(grep -cF -- "Spawn(\"$bin ctl switcher " "$custom")" = 4 ] || fail "$1: o caminho do binario nao foi expandido"
    [ "$(grep -cF -- '\"$COSMIC_ACTIVE_OUTPUT\"' "$custom")" = 4 ] || fail "$1: \$COSMIC_ACTIVE_OUTPUT nao ficou literal"
    grep -q 'modifiers: \[Alt\], key: "Tab".*ctl switcher mostrar' "$custom" || fail "$1: Alt+Tab nao e 'mostrar'"
    grep -q 'modifiers: \[Alt, Shift\], key: "Tab".*ctl switcher voltar' "$custom" || fail "$1: Alt+Shift+Tab nao e 'voltar'"
    grep -q 'modifiers: \[Super\], key: "Tab".*ctl switcher mostrar' "$custom" || fail "$1: Super+Tab nao e 'mostrar'"
    grep -q 'modifiers: \[Super, Shift\], key: "Tab".*ctl switcher voltar' "$custom" || fail "$1: Super+Shift+Tab nao e 'voltar'"
}

# 1. the four busctl lines (the repository's old file) become four `ctl switcher`.
mkdir -p "$cfg"
cat > "$custom" <<'EOT'
{
    (modifiers: [Super], key: "x", description: Some("Start tools")): Spawn("/old/cosmic-taskbar --tools"),
    (modifiers: [Alt], key: "Tab", description: Some("aenes-switcher")): Spawn("busctl --user call io.github.Aenes0.CosmicSwitcher /io/github/Aenes0/CosmicSwitcher io.github.Aenes0.CosmicSwitcher ShowSwitcherOn bs false \"$COSMIC_ACTIVE_OUTPUT\""),
    (modifiers: [Alt, Shift], key: "Tab", description: Some("aenes-switcher")): Spawn("busctl --user call io.github.Aenes0.CosmicSwitcher /io/github/Aenes0/CosmicSwitcher io.github.Aenes0.CosmicSwitcher ShowSwitcherOn bs true \"$COSMIC_ACTIVE_OUTPUT\""),
    (modifiers: [Super], key: "Tab", description: Some("aenes-switcher")): Spawn("busctl --user call io.github.Aenes0.CosmicSwitcher /io/github/Aenes0/CosmicSwitcher io.github.Aenes0.CosmicSwitcher ShowSwitcherOn bs false \"$COSMIC_ACTIVE_OUTPUT\""),
    (modifiers: [Super, Shift], key: "Tab", description: Some("aenes-switcher")): Spawn("busctl --user call io.github.Aenes0.CosmicSwitcher /io/github/Aenes0/CosmicSwitcher io.github.Aenes0.CosmicSwitcher ShowSwitcherOn bs true \"$COSMIC_ACTIVE_OUTPUT\""),
}
EOT
BIN="$bin" run_setup || fail "setup.sh falhou (1)"
check_four "migracao"
echo "ok migracao"

# 2. again: nothing changes.
cp "$custom" "$tmp/depois1"
BIN="$bin" run_setup || fail "setup.sh falhou (2)"
cmp -s "$custom" "$tmp/depois1" || { diff "$tmp/depois1" "$custom" || true; fail "rodar de novo mudou o arquivo"; }
check_four "idempotencia"
echo "ok idempotencia"

# 3. an old CosmicWorkspaces binding goes the whole way (the earlier migration falls in the same sed).
cat > "$custom" <<'EOT'
{
    (modifiers: [Alt], key: "Tab"): Spawn("busctl --user call com.system76.CosmicWorkspaces /com/system76/CosmicWorkspaces com.system76.CosmicWorkspaces ShowSwitcherOn bs false \"$COSMIC_ACTIVE_OUTPUT\""),
}
EOT
BIN="$bin" run_setup || fail "setup.sh falhou (3)"
[ "$(count busctl)" = 0 ] || fail "a ligacao antiga do CosmicWorkspaces manteve busctl"
[ "$(count 'ctl switcher mostrar')" -ge 1 ] || fail "a ligacao antiga do CosmicWorkspaces nao virou 'mostrar'"

# 4. an empty or missing `custom` gets the four.
: > "$custom"
BIN="$bin" run_setup || fail "setup.sh falhou (vazio)"
check_four "arquivo vazio"
rm -f "$custom"
BIN="$bin" run_setup || fail "setup.sh falhou (ausente)"
check_four "arquivo ausente"
echo "ok vazio e ausente"

# 5. --undo takes them away.
BIN="$bin" run_setup --undo || fail "setup.sh --undo falhou"
[ "$(count 'ctl switcher')" = 0 ] || { cat "$custom"; fail "--undo deixou 'ctl switcher'"; }
[ "$(count busctl)" = 0 ] || fail "--undo deixou busctl"
echo "ok undo"

echo ok
