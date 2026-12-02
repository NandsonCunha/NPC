#!/usr/bin/env bash
# Sobe um servidor de teste neste PC e mostra o convite.
# O dono é a conta em que você entrou no app NPC (faça login no app antes).
#
#   ./scripts/host-teste.sh            convite com 127.0.0.1 (testar no mesmo PC)
#   ./scripts/host-teste.sh tailscale  convite com o IP do Tailscale (testar com um amigo)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIR="${NPC_HOST_DIR:-$HOME/.local/share/npc/host-teste}"

cargo build --quiet -p npc-host --manifest-path "$ROOT/Cargo.toml"
HOST="$ROOT/target/debug/npc-host"

if [ ! -f "$DIR/host.db" ]; then
  "$HOST" --data-dir "$DIR" init --name "Servidor de Teste" --description "Primeiro teste do NPC"
fi

ADDR=(--address 127.0.0.1)
[ "${1:-}" = "tailscale" ] && ADDR=()

echo
echo "📋 Convite (copie e cole em \"Entrar com convite\"):"
"$HOST" --data-dir "$DIR" invite "${ADDR[@]}"
echo
exec "$HOST" --data-dir "$DIR" run
