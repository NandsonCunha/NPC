#!/usr/bin/env bash
# Renderiza as telas do cliente fora da tela (sem abrir janela) em docs/screenshots/.
# Usa uma identidade descartável: não toca em ~/.local/share/npc.
# Requer: ImageMagick (magick) para converter PPM → PNG.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="$ROOT/docs/screenshots"
mkdir -p "$OUT"

cargo build --quiet -p npc-client --manifest-path "$ROOT/Cargo.toml"
BIN="$ROOT/target/debug/npc-client"

shots=(
  "inicio:dark"
  "servidor:server,dark"
  "call:server,voice,dark"
  "perfil:server,profile,dark"
  "login:login,dark"
  "login-claro:login,light"
  "servidor-claro:server,light"
  "call-claro:server,voice,light"
  "perfil-claro:profile,light"
  "convite:join,dark"
  "sem-conexao:server,offline,dark"
  "criar-servidor:create,dark"
  "convidar:server,invite,dark"
  "editando:server,edit,dark"
  "call-minimizada:server,voice,minimize,dark"
  "call-no-inicio:server,voice,home,dark"
  "config-geral:server,settings,dark"
  "config-canais:server,settings,tab-canais,dark"
  "config-cargos:server,settings,tab-cargos,dark"
  "config-voce:server,settings,tab-voce,dark"
  "config-convites:server,settings,tab-convites,dark"
  "config-membro:server2,settings,dark"
  "teste-mic:server,mic-test,dark"
  "assistindo-tela:server,voice,watch,dark"
  "tela-minimizada:server,voice,watch,chat,dark"
  "escolher-tela:server,voice,share,dark"
  "compartilhando:server,voice,sharing,dark"
  "compartilhando-mini:server,voice,sharing,minimize,dark"
  "compartilhando-e-assistindo:server,voice,sharing,watch,chat,dark"
  "aviso-de-erro:server,error,dark"
)

for s in "${shots[@]}"; do
  name="${s%%:*}"
  demo="${s#*:}"
  NPC_SNAPSHOT="$OUT/$name.ppm" NPC_DEMO="$demo" timeout 30 "$BIN"
  magick "$OUT/$name.ppm" "$OUT/$name.png"
  rm -f -- "$OUT/$name.ppm"
  echo "✓ $name.png"
done
