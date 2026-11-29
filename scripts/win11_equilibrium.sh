#!/bin/sh
# Aplica o equilíbrio técnico estilo Windows 11 no ambiente COSMIC:
# - Mouse flat (sem aceleração) + repetição de teclado ágil + edge snap + cursor
# - Lei de Fitts no painel (sem gap/margin/padding morto na borda inferior)
# - Raios de borda Fluent 2 (0 / 4 / 6 / 8 / 12 / 16)
# - Tipografia Inter + fontconfig hintslight/RGB + consistência GTK3/GTK4/Qt5/Qt6
#
# Idempotente: só reescreve arquivos quando há diferença e preserva o layout de teclado.

_win11_write_if_changed() {
    _target="$1"
    _tmp="$_target.win11tmp.$$"
    mkdir -p "$(dirname "$_target")"
    cat > "$_tmp"
    if [ -f "$_target" ] && cmp -s "$_tmp" "$_target"; then
        rm -f "$_tmp"
        return 1
    fi
    mv -f "$_tmp" "$_target"
    return 0
}

win11_equilibrium_apply() {
    _cfg_root="${XDG_CONFIG_HOME:-$HOME/.config}"
    _cosmic="$_cfg_root/cosmic"

    # 1. Input, teclado e comportamento do compositor
    _comp="$_cosmic/com.system76.CosmicComp/v1"
    mkdir -p "$_comp"
    _win11_write_if_changed "$_comp/input_default" << 'EOF' || true
(
    state: Enabled,
    acceleration: Some((
        profile: Some(Flat),
        speed: 0.0,
    )),
    scroll_config: Some((
        method: None,
        natural_scroll: Some(false),
        scroll_button: None,
        scroll_factor: Some(1.0),
    )),
)
EOF
    _win11_write_if_changed "$_comp/edge_snap_threshold" << 'EOF' || true
16
EOF
    _win11_write_if_changed "$_comp/cursor_shake_to_find" << 'EOF' || true
false
EOF
    _win11_write_if_changed "$_comp/cursor_hide" << 'EOF' || true
(
    idle_timeout: None,
    fullscreen_idle_timeout: Some(3),
    while_typing: true,
    after_touch: true,
)
EOF
    if [ -f "$_comp/xkb_config" ]; then
        _xkb_tmp="$_comp/xkb_config.win11src.$$"
        sed -e 's/repeat_delay: [0-9]\+/repeat_delay: 280/' \
            -e 's/repeat_rate: [0-9]\+/repeat_rate: 38/' "$_comp/xkb_config" > "$_xkb_tmp"
        _win11_write_if_changed "$_comp/xkb_config" < "$_xkb_tmp" || true
        rm -f "$_xkb_tmp"
    fi
    rm -f "$_cosmic/com.system76.CosmicSettings.Shortcuts/v1"/.custom.tmp.* 2>/dev/null || true

    # 1b. Modo área de trabalho única (evita janelas perdidas ao trocar monitor/HDMI)
    _win11_write_if_changed "$_comp/pinned_workspaces" << 'EOF' || true
[]
EOF
    _win11_write_if_changed "$_comp/workspaces" << 'EOF' || true
(workspace_mode: OutputBound, workspace_layout: Vertical, action_on_typing: None, workspace_wraparound: false)
EOF

    # 2. Lei de Fitts na barra principal + remover botão de múltiplas áreas de trabalho
    _panel="$_cosmic/com.system76.CosmicPanel.Panel/v1"
    if [ -d "$_panel" ]; then
        printf 'false\n' | _win11_write_if_changed "$_panel/anchor_gap" || true
        printf '0\n' | _win11_write_if_changed "$_panel/margin" || true
        printf '0\n' | _win11_write_if_changed "$_panel/padding" || true
        for _pf in "$_panel/plugins_center" "$_panel/plugins_wings"; do
            if [ -f "$_pf" ]; then
                _ptmp="$_pf.win11src.$$"
                sed -e '/"io\.github\.Aenes0\.CosmicWorkspacesButton",/d' \
                    -e '/"com\.system76\.CosmicPanelWorkspacesButton",/d' "$_pf" > "$_ptmp"
                _win11_write_if_changed "$_pf" < "$_ptmp" || true
                rm -f "$_ptmp"
            fi
        done
    fi

    # 2b. Desativar atalhos padrão de múltiplos workspaces (idempotente e atômico)
    _custom="$_cosmic/com.system76.CosmicSettings.Shortcuts/v1/custom"
    if command -v python3 >/dev/null 2>&1; then
        _ctmp="${_custom}.win11src.$$"
        python3 - "$_custom" "$_ctmp" << 'PYEOF'
import os, re, sys
src, dst = sys.argv[1], sys.argv[2]
text = open(src, "r", encoding="utf-8").read() if os.path.isfile(src) and os.path.getsize(src) > 0 else "{\n}\n"

entries = []
for k in ["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"]:
    entries.append((f'(modifiers: [Super], key: "{k}")', f'    (modifiers: [Super], key: "{k}"): Disable,'))
    entries.append((f'(modifiers: [Super, Shift], key: "{k}")', f'    (modifiers: [Super, Shift], key: "{k}"): Disable,'))
for k in ["Left", "Right", "Up", "Down", "h", "j", "k", "l"]:
    entries.append((f'(modifiers: [Super, Ctrl], key: "{k}")', f'    (modifiers: [Super, Ctrl], key: "{k}"): Disable,'))
    entries.append((f'(modifiers: [Super, Shift, Ctrl], key: "{k}")', f'    (modifiers: [Super, Shift, Ctrl], key: "{k}"): Disable,'))
entries.append(('(modifiers: [Super], key: "w")', '    (modifiers: [Super], key: "w"): Disable,'))
entries.append(('(modifiers: [], key: "XF86LaunchA")', '    (modifiers: [], key: "XF86LaunchA"): Disable,'))

missing = []
for needle, line in entries:
    # Match exact key tuple regardless of whitespace or existing description
    pat = re.escape(needle[:-1])
    if not re.search(pat, text):
        missing.append(line)

if missing:
    idx = text.rfind("}")
    if idx == -1:
        out = "{\n" + "\n".join(missing) + "\n}\n"
    else:
        head = text[:idx].rstrip()
        if head and not head.endswith("{") and not head.endswith(","):
            head += ","
        out = head + "\n" + "\n".join(missing) + "\n" + text[idx:]
else:
    out = text

os.makedirs(os.path.dirname(dst), exist_ok=True)
with open(dst, "w", encoding="utf-8") as fh:
    fh.write(out)
PYEOF
        _win11_write_if_changed "$_custom" < "$_ctmp" || true
        rm -f "$_ctmp"
    fi

    # 3. Geometria Fluent 2 (tema escuro + builder)
    for _theme in com.system76.CosmicTheme.Dark com.system76.CosmicTheme.Dark.Builder; do
        _win11_write_if_changed "$_cosmic/$_theme/v2/corner_radii" << 'EOF' || true
(
    radius_0: (0.0, 0.0, 0.0, 0.0),
    radius_xs: (4.0, 4.0, 4.0, 4.0),
    radius_s: (6.0, 6.0, 6.0, 6.0),
    radius_m: (8.0, 8.0, 8.0, 8.0),
    radius_l: (12.0, 12.0, 12.0, 12.0),
    radius_xl: (16.0, 16.0, 16.0, 16.0),
)
EOF
    done

    # 4. Detecção de fontes e temas instalados (sem quebrar em máquinas sem os opcionais)
    _ui_font=""
    if command -v fc-list >/dev/null 2>&1 && fc-list : family 2>/dev/null | grep -qx 'Inter'; then
        _ui_font="Inter"
    fi

    _mono_font="Noto Sans Mono"
    if command -v fc-list >/dev/null 2>&1; then
        for _cand in "JetBrains Mono" "Cascadia Mono" "Noto Sans Mono" "DejaVu Sans Mono"; do
            if fc-list : family 2>/dev/null | grep -qx "$_cand"; then
                _mono_font="$_cand"
                break
            fi
        done
    fi

    _tk="$_cosmic/com.system76.CosmicTk/v1"
    printf 'true\n' | _win11_write_if_changed "$_tk/apply_theme_global" || true
    printf 'true\n' | _win11_write_if_changed "$_tk/show_minimize" || true
    printf 'true\n' | _win11_write_if_changed "$_tk/show_maximize" || true
    if [ -n "$_ui_font" ]; then
        _win11_write_if_changed "$_tk/interface_font" << EOF || true
(
    family: "$_ui_font",
    weight: Normal,
    stretch: Normal,
    style: Normal,
)
EOF
    fi
    _win11_write_if_changed "$_tk/monospace_font" << EOF || true
(
    family: "$_mono_font",
    weight: Normal,
    stretch: Normal,
    style: Normal,
)
EOF

    # 5. Fontconfig subpixel RGB + hintslight + preferência Inter
    _fc_changed=0
    if _win11_write_if_changed "$_cfg_root/fontconfig/conf.d/10-win11-crisp.conf" << 'EOF'; then
<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
<fontconfig>
  <match target="font">
    <edit name="antialias" mode="assign"><bool>true</bool></edit>
    <edit name="hinting" mode="assign"><bool>true</bool></edit>
    <edit name="hintstyle" mode="assign"><const>hintslight</const></edit>
    <edit name="rgba" mode="assign"><const>rgb</const></edit>
    <edit name="lcdfilter" mode="assign"><const>lcddefault</const></edit>
    <edit name="autohint" mode="assign"><bool>false</bool></edit>
    <edit name="embeddedbitmap" mode="assign"><bool>false</bool></edit>
  </match>

  <alias>
    <family>sans-serif</family>
    <prefer>
      <family>Inter</family>
      <family>Noto Sans</family>
      <family>Noto Color Emoji</family>
    </prefer>
  </alias>

  <alias>
    <family>system-ui</family>
    <prefer>
      <family>Inter</family>
      <family>Noto Sans</family>
      <family>Noto Color Emoji</family>
    </prefer>
  </alias>
</fontconfig>
EOF
        _fc_changed=1
    fi
    if [ "$_fc_changed" -eq 1 ] && command -v fc-cache >/dev/null 2>&1; then
        fc-cache -f >/dev/null 2>&1 || true
    fi

    # 6. Consistência GTK 3 / GTK 4 / gsettings
    _gtk_theme=""
    for _tdir in /usr/share/themes/adw-gtk3-dark "$HOME/.local/share/themes/adw-gtk3-dark" "$HOME/.themes/adw-gtk3-dark"; do
        if [ -d "$_tdir" ]; then
            _gtk_theme="adw-gtk3-dark"
            break
        fi
    done

    _icon_theme=""
    if [ -f "$_tk/icon_theme" ]; then
        _icon_theme="$(tr -d '"\n\r ' < "$_tk/icon_theme")"
    fi
    if [ -z "$_icon_theme" ]; then
        if [ -d /usr/share/icons/Breeze-Fino ] || [ -d "$HOME/.local/share/icons/Breeze-Fino" ]; then
            _icon_theme="Breeze-Fino"
        else
            _icon_theme="Cosmic"
        fi
    fi

    _gtk_font="${_ui_font:-Noto Sans} 10"
    for _gtk_ver in gtk-3.0 gtk-4.0; do
        {
            echo "[Settings]"
            echo "gtk-application-prefer-dark-theme=1"
            [ -n "$_gtk_theme" ] && echo "gtk-theme-name=$_gtk_theme"
            echo "gtk-icon-theme-name=$_icon_theme"
            echo "gtk-font-name=$_gtk_font"
            echo "gtk-cursor-theme-name=Adwaita"
            echo "gtk-cursor-theme-size=24"
            echo "gtk-enable-animations=1"
            echo "gtk-xft-antialias=1"
            echo "gtk-xft-hinting=1"
            echo "gtk-xft-hintstyle=hintslight"
            echo "gtk-xft-rgba=rgb"
            echo "gtk-primary-button-warps-slider=1"
        } | _win11_write_if_changed "$_cfg_root/$_gtk_ver/settings.ini" || true
    done

    if command -v gsettings >/dev/null 2>&1 && gsettings writable org.gnome.desktop.interface color-scheme >/dev/null 2>&1; then
        gsettings set org.gnome.desktop.interface color-scheme 'prefer-dark' >/dev/null 2>&1 || true
        [ -n "$_gtk_theme" ] && gsettings set org.gnome.desktop.interface gtk-theme "$_gtk_theme" >/dev/null 2>&1 || true
        gsettings set org.gnome.desktop.interface icon-theme "$_icon_theme" >/dev/null 2>&1 || true
        gsettings set org.gnome.desktop.interface font-name "$_gtk_font" >/dev/null 2>&1 || true
        gsettings set org.gnome.desktop.interface document-font-name "$_gtk_font" >/dev/null 2>&1 || true
        gsettings set org.gnome.desktop.interface monospace-font-name "$_mono_font 10" >/dev/null 2>&1 || true
        gsettings set org.gnome.desktop.interface enable-animations true >/dev/null 2>&1 || true
        gsettings set org.gnome.desktop.interface font-hinting 'slight' >/dev/null 2>&1 || true
        gsettings set org.gnome.desktop.interface font-antialiasing 'rgba' >/dev/null 2>&1 || true
    fi

    # 7. Consistência Qt 5 / Qt 6 (qt5ct / qt6ct)
    _qt_ui="${_ui_font:-Noto Sans}"
    for _qt in qt5ct qt6ct; do
        _palette="$_cfg_root/$_qt/colors/cosmic-win11-dark.conf"
        _win11_write_if_changed "$_palette" << 'EOF' || true
[ColorScheme]
active_colors=#ffffffff, #ff272727, #ff3c3c3c, #ff323232, #ff161616, #ff2e2e2e, #ffffffff, #ffffffff, #ffffffff, #ff1b1b1b, #ff1b1b1b, #ff0e0e0e, #ff63d0df, #ff000000, #ff63d0df, #ff88e0ec, #ff222222, #ff000000, #ff272727, #ffffffff, #80ffffff
disabled_colors=#80ffffff, #ff272727, #ff3c3c3c, #ff323232, #ff161616, #ff2e2e2e, #80ffffff, #80ffffff, #80ffffff, #ff1b1b1b, #ff1b1b1b, #ff0e0e0e, #8063d0df, #80000000, #8063d0df, #8088e0ec, #ff222222, #ff000000, #ff272727, #80ffffff, #40ffffff
inactive_colors=#ffffffff, #ff272727, #ff3c3c3c, #ff323232, #ff161616, #ff2e2e2e, #ffffffff, #ffffffff, #ffffffff, #ff1b1b1b, #ff1b1b1b, #ff0e0e0e, #ff45939e, #ff000000, #ff63d0df, #ff88e0ec, #ff222222, #ff000000, #ff272727, #ffffffff, #80ffffff
EOF
        _win11_write_if_changed "$_cfg_root/$_qt/$_qt.conf" << EOF || true
[Appearance]
color_scheme_path=$_palette
custom_palette=true
icon_theme=$_icon_theme
standard_dialogs=xdgdesktopportal
style=Fusion

[Fonts]
fixed="$_mono_font,10,-1,5,400,0,0,0,0,0,0,0,0,0,1"
general="$_qt_ui,10,-1,5,400,0,0,0,0,0,0,0,0,0,1"

[Interface]
activate_item_on_single_click=0
buttonbox_layout=0
cursor_flash_time=1000
dialog_buttons_have_icons=2
double_click_interval=400
gui_effects=@Invalid()
keyboard_scheme=2
menus_have_icons=true
show_shortcuts_in_context_menus=true
stylesheets=@Invalid()
toolbutton_style=4
underline_shortcut=1
wheel_scroll_lines=3
EOF
    done

    # 8. Alinhar QT_QPA_PLATFORMTHEME na sessão com qt6ct quando disponível
    if command -v qt6ct >/dev/null 2>&1; then
        _win11_write_if_changed "$_cfg_root/environment.d/60-cosmic-win11-qt.conf" << 'EOF' || true
QT_QPA_PLATFORMTHEME=qt6ct
EOF
    fi
}
