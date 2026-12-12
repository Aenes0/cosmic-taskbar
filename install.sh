#!/bin/sh
# Build and install for the current user (default) or under another prefix:
#   ./install.sh                      -> ~/.local (includes in-session aenes-greeter)
#   ./install.sh --with-boot-greeter  -> also installs/enables boot login screen (sudo)
#   ./install.sh --with-power         -> also installs/enables economia-energia.service (sudo)
#   ./install.sh --with-edid          -> also locks HDMI-A-1 EDID in initramfs/boot (sudo)
#   ./install.sh --with-all           -> enables --with-boot-greeter, --with-power and --with-edid
#   sudo ./install.sh /usr            -> system wide
#
# One program, cosmic-taskbar, for the whole shell: a single resident process
# (`cosmic-taskbar shell`, started by its socket-activated user service, in its
# own slice) that holds the preview, the menus, the Start menu, the Central,
# Alt+Tab, the notifications, the clipboard and the Logitech devices; the
# panel's applets are thin clients of it. The old program names stay as links.
# When the protocol between the applets and the shell changes, the panel is
# restarted once, so the applets it holds are the new ones.
set -e
cd "$(dirname "$0")"
prefix=""
with_boot_greeter=0
with_power=0
with_edid=0
for arg in "$@"; do
    case "$arg" in
        --with-boot-greeter) with_boot_greeter=1 ;;
        --with-power) with_power=1 ;;
        --with-edid) with_edid=1 ;;
        --with-all)
            with_boot_greeter=1
            with_power=1
            with_edid=1
            ;;
        -h|--help)
            echo "Uso: ./install.sh [PREFIX] [--with-boot-greeter] [--with-power] [--with-edid] [--with-all]"
            exit 0
            ;;
        *)
            if [ -z "$prefix" ]; then
                prefix="$arg"
            else
                echo "Argumento desconhecido: $arg" >&2
                exit 1
            fi
            ;;
    esac
done
prefix="${prefix:-$HOME/.local}"
bin=cosmic-taskbar
bindir="$prefix/bin"

cargo build --release --locked
install -Dm0755 "target/release/$bin" "$bindir/$bin"

# Greeter & Lockscreen customizado (aenes-greeter), absorvido em greeter/.
# Instalado em ~/.local/bin/aenes-greeter com symlink cosmic-greeter para que
# o lockscreen da sessão use nossa versão sem tocar em /usr/bin/cosmic-greeter.
if [ -f "greeter/Cargo.toml" ]; then
    cargo build --release --manifest-path greeter/Cargo.toml --bin cosmic-greeter
    greeter_target="${CARGO_TARGET_DIR:-greeter/target}"
    install -Dm0755 "$greeter_target/release/cosmic-greeter" "$bindir/aenes-greeter"
    ln -sf "aenes-greeter" "$bindir/cosmic-greeter"
    # The greeter styles use Inter and Nunito when present; only warn, install nothing.
    if ! fc-list : family 2>/dev/null | grep -qi '^Inter' \
        || ! fc-list : family 2>/dev/null | grep -qi 'Nunito'; then
        echo "Fontes do greeter ausentes: sudo pacman -S inter-font ttf-nunito"
    fi
fi

# The programs this one replaces were called by these names, by shortcuts,
# panel entries and units they set up: the old names stay as links, and the
# program takes the part its name says, with the arguments it always had.
for old in cosmic-ext-applet-taskbar cosmic-ext-applet-start cosmic-ext-applet-central logi-osd; do
    ln -sf "$bin" "$bindir/$old"
done

apps="$prefix/share/applications"
mkdir -p "$apps"
# Taskbar, Start menu, workspaces' button, and the Control Panel app.
for id in io.github.Aenes0.CosmicTaskbar io.github.Aenes0.CosmicStart io.github.Aenes0.CosmicWorkspacesButton io.github.Aenes0.CosmicControlPanel; do
    sed "s|@bindir@|$bindir|" "data/$id.desktop.in" > "$apps/$id.desktop"
done
# The Central's applets: Corner (integrated background apps + system bar icons
# + Central + clock + show desktop), Monitor, and standalone entries. Custom
# standalone Tray is omitted since background apps are integrated into Corner.
central=io.github.Aenes0.CosmicCentral
for id in "$central" "$central.ShowDesktop" "$central.Monitor" "$central.Corner"; do
    sed "s|@bindir@|$bindir|" "data/central/$id.desktop.in" > "$apps/$id.desktop"
done
rm -f "$apps/io.github.Aenes0.CosmicTray.desktop"
install -Dm0644 "data/central/$central.metainfo.xml" "$prefix/share/metainfo/$central.metainfo.xml"
install -Dm0644 "data/central/icons/scalable/apps/$central.svg" "$prefix/share/icons/hicolor/scalable/apps/$central.svg"

# The Central's services (clipboard, notifications' history, the panels' host) are the shell's
# now: their names on the D-Bus still activate something, and that is the shell.
units="$prefix/share/systemd/user"
dbus="$prefix/share/dbus-1/services"
mkdir -p "$units" "$dbus"
for name in Clipboard Notifications Panels; do
    sed "s|@bindir@|$bindir|" "data/central/$central.$name.service.in" > "$dbus/$central.$name.service"
done
rm -f "$dbus/org.freedesktop.Notifications.service"
# The window switcher (`io.github.Aenes0.CosmicSwitcher`) is the shell's: its name on the D-Bus
# still activates something, and that is the shell.
sed "s|@bindir@|$bindir|" "data/switcher/io.github.Aenes0.CosmicSwitcher.service.in" > "$dbus/io.github.Aenes0.CosmicSwitcher.service"
# The single shell (`cosmic-taskbar shell`): its socket (the activation that keeps the applets'
# connections alive across its restarts), its service and the slice that gives it priority.
sed "s|@bindir@|$bindir|" data/shell/cosmic-taskbar-shell.service.in > "$units/cosmic-taskbar-shell.service"
sed "s|@bindir@|$bindir|" data/shell/cosmic-taskbar-shell.socket.in > "$units/cosmic-taskbar-shell.socket"
install -Dm0644 data/shell/taskbarshell.slice "$units/taskbarshell.slice"
# Its old name had a hyphen, which nested it inside cosmic.slice.
rm -f "$units/cosmic-taskbar.slice"

# The Logitech devices' service is the shell's too: only its example config and the udev rule's
# hint stay here (the unit it had is removed below).
install -Dm0644 data/logi/config.exemplo "$prefix/share/logi-osd/config.exemplo"
if [ ! -e /etc/udev/rules.d/70-logi-osd.rules ] && [ ! -e /usr/lib/udev/rules.d/42-logitech-unify-permissions.rules ]; then
    echo "The Logitech service needs /dev/hidraw* access; as root, once:"
    echo "  sudo install -Dm0644 data/logi/70-logi-osd.rules /etc/udev/rules.d/70-logi-osd.rules && sudo udevadm control --reload && sudo udevadm trigger --subsystem-match=hidraw"
fi

# Utilitários visuais extras (print-recorte, print-preview, fix-brave-pwa-icons,
# wallpapers-monitores, reiniciar-painel) e suas units de usuário.
for tool in extras/bin/*; do
    [ -f "$tool" ] || continue
    install -Dm0755 "$tool" "$bindir/$(basename "$tool")"
done
if [ "$prefix" = "$HOME/.local" ] && [ -x "$bindir/recuperar-monitores" ]; then
    "$bindir/recuperar-monitores" --save-edid HDMI-A-1 >/dev/null 2>&1 || true
fi
if [ "$prefix" = "$HOME/.local" ]; then
    user_units="$HOME/.config/systemd/user"
    mkdir -p "$user_units"
    for u in extras/systemd/*; do
        [ -f "$u" ] || continue
        install -Dm0644 "$u" "$user_units/$(basename "$u")"
    done
fi

# The units those had are not wanted any more: the Central's three, the switcher's and the Logitech
# service's, all the shell's now. A plain ~/.local install stops and disables them first (while
# their files are still there to be found), before the shell restarts below: an old daemon with
# Restart=on-failure would fight the shell for the bus names and the hidraw nodes.
if [ "$prefix" = "$HOME/.local" ]; then
    systemctl --user disable --now central-clipboard central-notifications central-panels >/dev/null 2>&1 || true
    systemctl --user disable --now cosmic-switcher logi-osd >/dev/null 2>&1 || true
fi
# Only the names that were ours are removed from $dbus: a system prefix holds other packages' files.
rm -f "$units"/central-*.service "$units/cosmic-switcher.service" "$units/logi-osd.service"
rm -f "$HOME/.config/systemd/user"/central-*.service \
    "$HOME/.config/systemd/user/cosmic-switcher.service" "$HOME/.config/systemd/user/logi-osd.service"

# Only a plain ~/.local install starts the services here; system prefixes
# leave that to the packager. Restarting the panels' host closes an open
# panel, nothing else: the bar is not touched.
if [ "$prefix" = "$HOME/.local" ]; then
    # Everything is in place by now: without the user's systemd (no session
    # bus, over ssh) the services just start at the next login.
    if ! systemctl --user daemon-reload; then
        echo "Installed, but the user's systemd did not answer: the services start at the next login."
        exit 0
    fi
    # The shell: the socket first, so the applets and `cosmic-taskbar ctl` can connect while it restarts.
    systemctl --user enable --now cosmic-taskbar-shell.socket || echo "could not start cosmic-taskbar-shell.socket now; it starts at the next login"
    systemctl --user enable cosmic-taskbar-shell.service >/dev/null 2>&1 || true
    systemctl --user restart cosmic-taskbar-shell.service || echo "could not restart cosmic-taskbar-shell.service now; it starts at the next login"
    # The old resident hosts the panel spawned (menu, tools, popups) are the shell's now: stop them
    # one last time, so none keeps running the old binary.
    pkill -f "cosmic-taskbar --(menu|tools|taskbar-popups)$" >/dev/null 2>&1 || true
    for path_unit in fix-brave-pwa-icons wallpapers-monitores; do
        systemctl --user enable --now "$path_unit.path" >/dev/null 2>&1 || true
    done
    systemctl --user enable display-guard.service >/dev/null 2>&1 || true
    systemctl --user restart display-guard.service >/dev/null 2>&1 || true
    systemctl --user enable --now cosmic-taskbar-update.timer >/dev/null 2>&1 || true
    mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/cosmic-taskbar"
    printf '%s\n' "$PWD" > "${XDG_CONFIG_HOME:-$HOME/.config}/cosmic-taskbar/repo_path"
    if [ -x /opt/urserver/urserver ] && [ -x "extras/unified-remote/apply-unified-remote.sh" ]; then
        ./extras/unified-remote/apply-unified-remote.sh >/dev/null 2>&1 || true
    fi
fi
if [ "$with_boot_greeter" -eq 1 ] && [ -x "extras/greeter/apply-greeter.sh" ]; then
    echo "Applying isolated boot login screen (aenes-greeter)..."
    if [ "$(id -u)" -eq 0 ]; then
        ./extras/greeter/apply-greeter.sh
    else
        sudo ./extras/greeter/apply-greeter.sh --user "${USER:-$(id -un)}"
    fi
fi

if [ "$with_power" -eq 1 ] && [ -x "extras/power/install-economia-energia.sh" ]; then
    echo "Installing economia-energia.service..."
    if [ "$(id -u)" -eq 0 ]; then
        ./extras/power/install-economia-energia.sh
    else
        sudo ./extras/power/install-economia-energia.sh
    fi
fi

if [ "$with_edid" -eq 1 ] && [ -x "extras/display/apply-edid.sh" ]; then
    echo "Locking HDMI-A-1 EDID in initramfs and bootloader..."
    if [ "$(id -u)" -eq 0 ]; then
        ./extras/display/apply-edid.sh
    else
        sudo ./extras/display/apply-edid.sh --user "${USER:-$(id -un)}"
    fi
fi

# Puts the taskbar and the Start menu in the panel and on the keys (idempotent).
# Only for the user's own install: a system-wide one has no user's panel to set.
# Its stdin is closed so it asks nothing; the boot greeter and power were handled above.
if [ "$prefix" = "$HOME/.local" ] && [ -x ./setup.sh ]; then
    BIN="$bindir/$bin" ./setup.sh </dev/null
    echo "Installed and set up."
else
    echo "Installed. Run ./setup.sh to use the taskbar and the Start menu in the panel."
fi
# The applets the panel holds talk to the shell over a versioned protocol: when the version
# changed since the last install, the panel restarts (once) so they are the new ones. The version
# is read from the source this script runs from; what was last installed is recorded beside the
# user's state. A restart that fails (or a version that cannot be read) records nothing, so the
# next install tries again.
if [ "$prefix" = "$HOME/.local" ]; then
    proto_now=$(sed -n 's/^pub const PROTO_VERSION: u16 = \([0-9][0-9]*\);.*/\1/p' src/shell/proto.rs 2>/dev/null | head -1)
    proto_file="${XDG_STATE_HOME:-$HOME/.local/state}/cosmic-taskbar/proto_version"
    proto_then=$(cat "$proto_file" 2>/dev/null || true)
    if [ -z "$proto_now" ]; then
        echo "Could not read PROTO_VERSION from src/shell/proto.rs: restarting the panel anyway; the version is not recorded."
        "$bindir/reiniciar-painel" >/dev/null 2>&1 || echo "Could not restart the panel (reiniciar-painel failed)."
    elif [ "$proto_now" != "$proto_then" ]; then
        if "$bindir/reiniciar-painel" >/dev/null 2>&1; then
            mkdir -p "$(dirname "$proto_file")"
            printf '%s\n' "$proto_now" > "$proto_file"
        else
            echo "Could not restart the panel (reiniciar-painel failed): the applets keep the old protocol until the next install."
        fi
    fi
fi
if [ "$with_boot_greeter" -eq 0 ] && [ "$prefix" = "$HOME/.local" ] && ! systemctl is-enabled --quiet aenes-greeter.service 2>/dev/null; then
    echo "Tip: run ./install.sh --with-boot-greeter (or --with-all) to also enable the custom login screen at boot."
fi
if [ "$with_power" -eq 0 ] && [ "$prefix" = "$HOME/.local" ] && ! systemctl is-enabled --quiet economia-energia.service 2>/dev/null; then
    echo "Tip: run ./install.sh --with-power (or --with-all) to also install economia-energia.service."
fi
if [ "$with_edid" -eq 0 ] && [ "$prefix" = "$HOME/.local" ] && [ ! -f /usr/lib/firmware/edid/hdmi-a-1.bin ]; then
    echo "Tip: run ./install.sh --with-edid (or --with-all) to lock the HDMI-A-1 EDID in the kernel (prevents HDMI/monitor freezes)."
fi
