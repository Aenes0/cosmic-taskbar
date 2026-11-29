#!/bin/sh
# Instala e trava o firmware EDID de um conector no initramfs + bootloader
# para evitar quedas de resolução (ex.: HDMI-A-1 caindo para 1024x768) e
# travamentos atômicos do compositor ao acordar o monitor.
#
# Uso (requer root / sudo):
#   sudo ./extras/display/apply-edid.sh [--user USUARIO] [--connector HDMI-A-1]
set -eu

target_user="${SUDO_USER:-$(id -un)}"
connector="HDMI-A-1"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --user)
            target_user="${2:?faltou argumento para --user}"
            shift 2
            ;;
        --connector)
            connector="${2:?faltou argumento para --connector}"
            shift 2
            ;;
        -h|--help)
            echo "Uso: sudo $0 [--user USUARIO] [--connector CONECTOR]"
            exit 0
            ;;
        *)
            echo "Argumento desconhecido: $1" >&2
            exit 1
            ;;
    esac
done

if [ "$(id -u)" -ne 0 ]; then
    echo "Este script precisa ser executado como root (use sudo)." >&2
    exit 1
fi

user_home="$(getent passwd "$target_user" | cut -d: -f6)"
[ -n "$user_home" ] || user_home="/home/$target_user"

conn_lower="$(printf '%s' "$connector" | tr '[:upper:]' '[:lower:]')"
src_edid="$user_home/.local/share/cosmic-taskbar/edid/${connector}.bin"

if [ ! -f "$src_edid" ]; then
    for cand in /sys/class/drm/card*-"$connector"/edid; do
        if [ -f "$cand" ]; then
            src_edid="$cand"
            break
        fi
    done
fi

if [ ! -f "$src_edid" ]; then
    echo "EDID de $connector não encontrado (nem em ~/.local/share/cosmic-taskbar/edid nem em /sys/class/drm)." >&2
    exit 1
fi

# Valida header EDID e checksum antes de tocar em arquivos de sistema.
python3 - "$src_edid" << 'PYEOF'
import sys
from pathlib import Path

data = Path(sys.argv[1]).read_bytes()
if len(data) < 128 or data[:8] != b"\x00\xff\xff\xff\xff\xff\xff\x00":
    raise SystemExit("EDID inválido: cabeçalho incorreto ou vazio.")
for blk in range(0, len(data), 128):
    if blk + 128 <= len(data) and sum(data[blk : blk + 128]) % 256 != 0:
        raise SystemExit(f"EDID inválido: checksum falhou no bloco {blk // 128}.")
print(f"EDID validado ({len(data)} bytes).")
PYEOF

fw_rel="edid/${conn_lower}.bin"
fw_abs="/usr/lib/firmware/${fw_rel}"
install -Dm0644 "$src_edid" "$fw_abs"
echo "Firmware instalado em $fw_abs"

# 1. Initramfs (/etc/mkinitcpio.conf) para o firmware existir no early KMS
if [ -f /etc/mkinitcpio.conf ]; then
    [ -f /etc/mkinitcpio.conf.bak-edid ] || cp -a /etc/mkinitcpio.conf /etc/mkinitcpio.conf.bak-edid
    mkinitcpio_changed="$(python3 - /etc/mkinitcpio.conf "$fw_abs" << 'PYEOF'
import re, sys
from pathlib import Path

conf_path = Path(sys.argv[1])
fw_abs = sys.argv[2]
text = conf_path.read_text(encoding="utf-8")

def repl(match):
    inner = match.group(1).strip()
    items = inner.split() if inner else []
    if fw_abs in items:
        return match.group(0)
    items.append(fw_abs)
    return f"FILES=({' '.join(items)})"

new_text, count = re.subn(r"^FILES=\(([^)]*)\)", repl, text, count=1, flags=re.MULTILINE)
if count == 0:
    new_text = text.rstrip() + f"\nFILES=({fw_abs})\n"
if new_text != text:
    tmp = conf_path.with_suffix(".conf.edidtmp")
    tmp.write_text(new_text, encoding="utf-8")
    tmp.replace(conf_path)
    print("1")
else:
    print("0")
PYEOF
)"
    if [ "$mkinitcpio_changed" = "1" ] && command -v mkinitcpio >/dev/null 2>&1; then
        echo "Regenerando initramfs (mkinitcpio -P)..."
        mkinitcpio -P
    fi
fi

# 2. Parâmetro drm.edid_firmware no bootloader
karg="drm.edid_firmware=${connector}:${fw_rel}"
if [ -f /etc/sdboot-manage.conf ]; then
    [ -f /etc/sdboot-manage.conf.bak-edid ] || cp -a /etc/sdboot-manage.conf /etc/sdboot-manage.conf.bak-edid
    boot_changed="$(python3 - /etc/sdboot-manage.conf "$connector" "$karg" << 'PYEOF'
import re, sys
from pathlib import Path

conf_path, conn, karg = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
text = conf_path.read_text(encoding="utf-8")

def update_opts(match):
    opts = [t for t in match.group(1).split() if not t.startswith(f"drm.edid_firmware={conn}:")]
    opts.append(karg)
    return f'LINUX_OPTIONS="{" ".join(opts)}"'

new_text, count = re.subn(r'^LINUX_OPTIONS="([^"]*)"', update_opts, text, count=1, flags=re.MULTILINE)
if count == 0:
    new_text = text.rstrip() + f'\nLINUX_OPTIONS="{karg}"\n'
if new_text != text:
    tmp = conf_path.with_suffix(".conf.edidtmp")
    tmp.write_text(new_text, encoding="utf-8")
    tmp.replace(conf_path)
    print("1")
else:
    print("0")
PYEOF
)"
    if [ "$boot_changed" = "1" ] && command -v sdboot-manage >/dev/null 2>&1; then
        echo "Atualizando entradas do systemd-boot (sdboot-manage gen)..."
        sdboot-manage gen
    fi
elif [ -f /etc/default/grub ]; then
    [ -f /etc/default/grub.bak-edid ] || cp -a /etc/default/grub /etc/default/grub.bak-edid
    boot_changed="$(python3 - /etc/default/grub "$connector" "$karg" << 'PYEOF'
import re, sys
from pathlib import Path

conf_path, conn, karg = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
text = conf_path.read_text(encoding="utf-8")

def update_opts(match):
    opts = [t for t in match.group(1).split() if not t.startswith(f"drm.edid_firmware={conn}:")]
    opts.append(karg)
    return f'GRUB_CMDLINE_LINUX_DEFAULT="{" ".join(opts)}"'

new_text, count = re.subn(r'^GRUB_CMDLINE_LINUX_DEFAULT="([^"]*)"', update_opts, text, count=1, flags=re.MULTILINE)
if count == 0:
    new_text = text.rstrip() + f'\nGRUB_CMDLINE_LINUX_DEFAULT="{karg}"\n'
if new_text != text:
    tmp = conf_path.with_suffix(".grub.edidtmp")
    tmp.write_text(new_text, encoding="utf-8")
    tmp.replace(conf_path)
    print("1")
else:
    print("0")
PYEOF
)"
    if [ "$boot_changed" = "1" ] && command -v grub-mkconfig >/dev/null 2>&1; then
        echo "Atualizando GRUB..."
        grub-mkconfig -o /boot/grub/grub.cfg
    fi
else
    echo "Bootloader não detectado automaticamente. Adicione manualmente ao kernel: $karg"
fi

echo "EDID de $connector configurado ($karg). Terá efeito a partir do próximo boot."
