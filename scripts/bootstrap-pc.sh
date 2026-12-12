#!/bin/sh
# Bootstrap completo de um PC novo (Arch / CachyOS + COSMIC):
# - Instala TODAS as dependências de build/runtime, ferramentas dev, apps desktop,
#   jogos, pacotes AUR e Flatpaks configurados neste PC
# - Instala udev rules (Logitech, RAPL, Lenovo) e serviços de sistema/usuário
# - Compila e instala cosmic-taskbar + utilitários visuais + Unified Remote Wayland
# - Aplica todas as configs visuais do COSMIC, fish, fcitx5 (+ ~/.XCompose estilo Windows), solaar, git + atalhos
# - Instala o drop-in de memória do shell da barra (user@.service.d, sudo)
#
# Uso:
#   ./scripts/bootstrap-pc.sh               -> instalação completa
#   ./scripts/bootstrap-pc.sh --no-gaming   -> pula pacotes de jogos
#   ./scripts/bootstrap-pc.sh --no-flatpak  -> pula Flatpaks
set -e
cd "$(dirname "$0")/.."

WITH_GAMING=1
WITH_FLATPAK=1
for arg in "$@"; do
    case "$arg" in
        --no-gaming) WITH_GAMING=0 ;;
        --no-flatpak) WITH_FLATPAK=0 ;;
        --with-iriun) ;; # mantido por compatibilidade; iriunwebcam-bin já é instalado
    esac
done

install_aur_pkg() {
    pkg="$1"
    if pacman -Qi "$pkg" >/dev/null 2>&1; then
        return 0
    fi
    if pacman -Si "$pkg" >/dev/null 2>&1; then
        sudo pacman -S --needed --noconfirm "$pkg" || true
    elif command -v paru >/dev/null 2>&1; then
        paru -S --needed --noconfirm "$pkg" || true
    elif command -v yay >/dev/null 2>&1; then
        yay -S --needed --noconfirm "$pkg" || true
    else
        echo "Aviso: instale $pkg pelo AUR manualmente (paru/yay não encontrado)."
    fi
}

echo "[1/7] Instalando pacotes nativos (build, dev, desktop, mídia, utilitários)..."
BUILD_PKGS="base-devel pkgconf rustup systemd-libs libxkbcommon wayland cmake ninja ccache"
CENTRAL_PKGS="curl wireplumber pipewire pipewire-alsa pipewire-pulse libpulse xdg-utils xdg-user-dirs power-profiles-daemon iw"
PRINT_PKGS="grim slurp wl-clipboard satty libnotify python-gobject gtk4 gtk4-layer-shell"
WALLPAPER_PKGS="python python-pillow libvips"
SHELL_PKGS="fish fcitx5 fcitx5-configtool fcitx5-gtk fcitx5-qt"
LOOK_PKGS="inter-font adw-gtk-theme qt6ct papirus-icon-theme ttf-meslo-nerd ttf-nunito ttf-opensans noto-fonts noto-fonts-emoji"
DEV_PKGS="git github-cli git-lfs go nodejs npm bun uv dotnet-sdk dotnet-sdk-8.0 aspnet-runtime kubectl cloudflared podman dbeaver meld vim micro ripgrep fd fzf bat eza btop glances duf jq inxi fastfetch pv rsync openssh"
DESKTOP_PKGS="chromium obsidian vlc-plugins-all freecad pavucontrol solaar openrgb coolercontrol scrcpy android-tools android-udev sunshine waydroid waydroid-image ufw ufw-extras samba cifs-utils ollama alacritty shelly v4l2loopback-dkms flatpak"

PKGS="$BUILD_PKGS $CENTRAL_PKGS $PRINT_PKGS $WALLPAPER_PKGS $SHELL_PKGS $LOOK_PKGS $DEV_PKGS $DESKTOP_PKGS"
for opt in cachyos-fish-config brave-bin mission-center; do
    if pacman -Si "$opt" >/dev/null 2>&1; then
        PKGS="$PKGS $opt"
    fi
done
if [ "$WITH_GAMING" -eq 1 ]; then
    for gpkg in cachyos-gaming-meta cachyos-gaming-applications gamemode lib32-gamemode protonplus; do
        if pacman -Si "$gpkg" >/dev/null 2>&1; then
            PKGS="$PKGS $gpkg"
        fi
    done
fi
sudo pacman -S --needed --noconfirm $PKGS

echo "[2/7] Instalando pacotes AUR..."
AUR_PKGS="
brave-bin
antigravity-ide
cloud-sql-proxy-bin
git-credential-manager-bin
google-chrome
google-cloud-cli
google-cloud-cli-component-gke-gcloud-auth-plugin
google-cloud-cli-gsutil
iriunwebcam-bin
opencode-bin
rayburst-bin
ryzenadj-git
sigma-file-manager-bin
unified-remote-server
waydroid-script-git
"
for pkg in $AUR_PKGS; do
    install_aur_pkg "$pkg"
done

if [ "$WITH_FLATPAK" -eq 1 ] && command -v flatpak >/dev/null 2>&1; then
    echo "[3/7] Instalando Flatpaks (Flathub)..."
    flatpak remote-add --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo || true
    FLATPAK_APPS="
    com.anthropic.ClaudeDesktop
    com.bambulab.BambuStudio
    com.github.tchx84.Flatseal
    com.orcaslicer.OrcaSlicer
    com.spotify.Client
    dev.edfloreshz.CosmicTweaks
    io.github.peazip.PeaZip
    org.qbittorrent.qBittorrent
    io.missioncenter.MissionCenter
    ai.storyteller.anicraft
    ai.storyteller.artcraft-launcher
    ai.storyteller.cadcraft
    ai.storyteller.craft-anything
    ai.storyteller.deckcraft
    ai.storyteller.designcraft
    ai.storyteller.effectcraft
    ai.storyteller.figcraft
    ai.storyteller.filmcraft
    ai.storyteller.gridcraft
    ai.storyteller.lightcraft
    ai.storyteller.materialcraft
    ai.storyteller.pdfcraft
    ai.storyteller.photocraft
    ai.storyteller.soundcraft
    ai.storyteller.texturecraft
    ai.storyteller.vectorcraft
    ai.storyteller.wordcraft
    io.github.billsecond.mailcraft
    io.tangencylabs.solidcraft
    "
    for app in $FLATPAK_APPS; do
        flatpak install -y --noninteractive flathub "$app" || true
    done
fi

echo "[4/7] Regras udev (Logitech, RAPL, Lenovo) e serviços de sistema..."
if [ ! -e /etc/udev/rules.d/70-logi-osd.rules ] && [ ! -e /usr/lib/udev/rules.d/42-logitech-unify-permissions.rules ]; then
    sudo install -Dm0644 data/logi/70-logi-osd.rules /etc/udev/rules.d/70-logi-osd.rules
fi
sudo install -Dm0644 extras/power/99-powercap.rules /etc/udev/rules.d/99-powercap.rules
sudo install -Dm0644 extras/power/99-lenovo-conservation.rules /etc/udev/rules.d/99-lenovo-conservation.rules
sudo udevadm control --reload
sudo udevadm trigger --subsystem-match=hidraw --subsystem-match=powercap --subsystem-match=platform || true

sudo install -Dm0755 extras/power/economia-energia /usr/local/bin/economia-energia
sudo install -Dm0755 extras/power/economia-energia-daemon /usr/local/bin/economia-energia-daemon
sudo install -Dm0755 extras/power/economia-energia-ventoinhas /usr/local/bin/economia-energia-ventoinhas
sudo install -Dm0644 extras/power/economia-energia.service /etc/systemd/system/economia-energia.service
# Proteção de memória do shell da barra: o kernel só repassa o MemoryLow da unidade do shell se o
# gerenciador do usuário (user@UID.service) também tiver um; este drop-in só "abre a porta".
sudo install -Dm0644 extras/system/user@.service.d/50-cosmic-taskbar-memoria.conf \
    /etc/systemd/system/user@.service.d/50-cosmic-taskbar-memoria.conf
sudo systemctl daemon-reload
sudo systemctl enable --now power-profiles-daemon.service economia-energia.service coolercontrold.service lm_sensors.service ufw.service || true

echo "[5/7] Configurando fish como shell padrão..."
FISH_BIN="$(command -v fish || true)"
if [ -n "$FISH_BIN" ] && [ "${SHELL:-}" != "$FISH_BIN" ]; then
    chsh -s "$FISH_BIN" || echo "Aviso: rode 'chsh -s $FISH_BIN' manualmente."
fi

echo "[6/7] Compilando e instalando cosmic-taskbar + utilitários + Unified Remote..."
./install.sh
if [ -x extras/unified-remote/apply-unified-remote.sh ]; then
    ./extras/unified-remote/apply-unified-remote.sh || true
fi
systemctl --user enable --now app-dev.lizardbyte.app.Sunshine.service >/dev/null 2>&1 || true

echo "[7/7] Aplicando configurações (COSMIC, fish, fcitx5, solaar, git) e atalhos..."
./scripts/sync-config.sh apply
# Teclado us-intl com as teclas mortas do US-Internacional do Windows ('' e "" dobrados, 's, ç).
# Um ~/.XCompose diferente já existente é guardado ao lado antes de ser trocado.
if [ -f "$HOME/.XCompose" ] && ! cmp -s config/xcompose/XCompose "$HOME/.XCompose"; then
    cp -p "$HOME/.XCompose" "$HOME/.XCompose.antes-bootstrap"
fi
install -Dm0644 config/xcompose/XCompose "$HOME/.XCompose"
./setup.sh

echo "Tudo pronto! Reinicie a sessão (ou rode reiniciar-painel) para carregar tudo."
