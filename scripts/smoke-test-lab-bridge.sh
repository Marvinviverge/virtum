#!/usr/bin/env bash
# Smoke lab hybride : une machine web en bridge + réseau de lab, une machine db sur le lab seul.
# Nécessite un hôte où macvtap bridge fonctionne (Ethernet recommandé ; Wi‑Fi / partage souvent KO).
#
# Usage :
#   VIRTUM_BRIDGE_SMOKE=1 VIRTUMFILE=chemin/Virtumfile ./scripts/smoke-test-lab-bridge.sh
#   (VIRTUM_BIN=./target/release/virtum par défaut)
set -euo pipefail

if [[ "${VIRTUM_BRIDGE_SMOKE:-}" != "1" ]]; then
  echo "Smoke bridge ignoré (définir VIRTUM_BRIDGE_SMOKE=1 pour lancer ; réseau LAN physique requis)." >&2
  exit 0
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VIRTUM="${VIRTUM_BIN:-$ROOT/target/release/virtum}"
VIRTUMFILE="${VIRTUMFILE:-}"
if [[ -z "$VIRTUMFILE" ]]; then
  echo "Définissez VIRTUMFILE : un lab avec une machine 'web' en network: bridge et une machine 'db'." >&2
  exit 1
fi

if [[ ! -x "$VIRTUM" ]]; then
  echo "Binaire introuvable: $VIRTUM (lancez: make release)" >&2
  exit 1
fi

echo "== virtum doctor (bridge) =="
"$VIRTUM" doctor

echo "== virtum plan -f $VIRTUMFILE =="
"$VIRTUM" plan -f "$VIRTUMFILE"

echo "== virtum pull debian-13 =="
"$VIRTUM" pull debian-13

echo "== virtum up -f $VIRTUMFILE =="
"$VIRTUM" up -f "$VIRTUMFILE"

echo "== virtum ps =="
"$VIRTUM" ps

# Colonnes : NAME LAB VM_ID OS STATUS DISK IP LAN FORWARD
WEB_IP="$("$VIRTUM" ps | awk '$1 == "web" && !seen++ { print $7 }')"
DB_IP="$("$VIRTUM" ps | awk '$1 == "db" && !seen++ { print $7 }')"
WEB_LAN="$("$VIRTUM" ps | awk '$1 == "web" && !seen++ { print $8 }')"

if [[ -z "$WEB_IP" || -z "$DB_IP" || "$WEB_IP" == "-" ]]; then
  echo "IP lab introuvable pour web/db (SSH / ping inter-VM)." >&2
  exit 1
fi

STATE_ROOT="${VIRTUM_STATE_DIR:-/var/lib/virtum}"
KEY="$STATE_ROOT/keys/virtum_id_ed25519"
# -F /dev/null : ignorer ~/.ssh/config (pas d'agent ni de redirection vers un invité).
SSH_BASE=(-F /dev/null -i "$KEY" -o IdentitiesOnly=yes -o BatchMode=yes -o ForwardAgent=no -o ClearAllForwardings=yes -o PermitLocalCommand=no -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o GlobalKnownHostsFile=/dev/null)

echo "== ping web → db (réseau lab, IP $DB_IP) =="
ssh "${SSH_BASE[@]}" "virtum@${WEB_IP}" ping -c1 -W3 "$DB_IP"

if [[ -n "$WEB_LAN" && "$WEB_LAN" != "-" ]]; then
  echo "== IP LAN web détectée : $WEB_LAN =="
else
  echo "== Avertissement : pas d'IP LAN pour web (souvent normal sur Wi‑Fi / partage téléphone) =="
fi

echo "== virtum down -f $VIRTUMFILE --destroy =="
"$VIRTUM" down -f "$VIRTUMFILE" --destroy

echo "OK — smoke lab bridge-mixed terminé."
