#!/usr/bin/env bash
# Monta o NPC.AppImage (um arquivo só, roda em quase qualquer Linux).
#
#   scripts/appimage.sh [binário] [appimagetool]
#
# Padrões: target/release/npc-client e `appimagetool` do PATH.
# Não empacota bibliotecas: o app só usa fontconfig, freetype e ALSA, que toda
# distribuição com desktop já tem (empacotar fontconfig costuma dar problema).
set -euo pipefail

cd "$(dirname "$0")/.."
BIN=${1:-target/release/npc-client}
TOOL=${2:-appimagetool}
OUT=${OUT:-NPC-x86_64.AppImage}

[[ -x $BIN ]] || { echo "binário não encontrado: $BIN (rode cargo build --release -p npc-client)"; exit 1; }

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
APPDIR=$WORK/NPC.AppDir
mkdir -p "$APPDIR/usr/bin"
cp "$BIN" "$APPDIR/usr/bin/npc"
strip "$APPDIR/usr/bin/npc" 2>/dev/null || true
cp crates/npc-client/ui/brand/app-icon.png "$APPDIR/npc.png"

cat > "$APPDIR/npc.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=NPC
GenericName=Chat
Comment=Node Private Chat: chat e voz no seu próprio servidor
Exec=npc
Icon=npc
Categories=Network;Chat;InstantMessaging;
Terminal=false
DESKTOP

cat > "$APPDIR/AppRun" <<'APPRUN'
#!/bin/sh
HERE=$(dirname "$(readlink -f "$0")")
exec "$HERE/usr/bin/npc" "$@"
APPRUN
chmod +x "$APPDIR/AppRun"

# Sem FUSE (ex.: dentro do CI), o appimagetool se extrai e roda
APPIMAGE_EXTRACT_AND_RUN=1 ARCH=x86_64 "$TOOL" --no-appstream "$APPDIR" "$OUT"
echo "Pronto: $OUT"
