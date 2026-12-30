#!/usr/bin/env bash
# Rend l'accès à Internet aux VM quand Docker bloque leur trafic.
#   sudo setup-docker-libvirt.sh            règle libvirt sur iptables, si ce n'est pas déjà le cas
#   sudo setup-docker-libvirt.sh --remove   retire ce réglage
#
# Docker peut passer la politique de la chaîne iptables FORWARD à DROP. Avec son pare-feu nftables
# (défaut sur Fedora 41 et plus récent, et sur Arch), libvirt pose ses règles dans une autre table
# et ne peut pas lever ce blocage. Avec iptables, elles sont dans la même chaîne. C'est la solution
# documentée par Fedora :
# https://fedoraproject.org/wiki/Changes/LibvirtVirtualNetworkNFTables (« Known issue: docker »).
# Le réglage vaut pour tous les réseaux libvirt de la machine. Les VM allumées ne sont pas arrêtées.
set -euo pipefail

CONF="/etc/libvirt/network.conf"
MARK="# Posé par Virtum (setup-docker-libvirt.sh), à cause de Docker :"
SETTING='firewall_backend = "iptables"'

if [[ "${EUID:-}" -ne 0 ]]; then
  echo "Exécutez avec sudo : sudo $0" >&2
  exit 1
fi

# Les réseaux en marche passent aussitôt d'un pare-feu à l'autre.
restart_network_daemon() {
  local daemon
  for daemon in virtnetworkd libvirtd; do
    if systemctl is-active -q "$daemon.service" || systemctl is-active -q "$daemon.socket"; then
      systemctl restart "$daemon.service"
      return
    fi
  done
  echo "libvirt est arrêté : le réglage sera pris en compte à son démarrage."
}

case "${1:-}" in
  "") ;;
  --remove)
    if ! grep -qxF -- "$MARK" "$CONF" 2>/dev/null; then
      echo "Rien à retirer : $CONF n'a pas été modifié par ce script."
      exit 0
    fi
    # Réécrit sur place : le fichier garde ses droits et son étiquette SELinux.
    kept="$(grep -vxF -e "$MARK" -e "$SETTING" "$CONF")"
    printf '%s\n' "$kept" > "$CONF"
    restart_network_daemon
    echo "OK — réglage retiré de $CONF."
    exit 0
    ;;
  *)
    echo "Usage : sudo $0 [--remove]" >&2
    exit 2
    ;;
esac

# Réglage actif, sinon valeur par défaut, que le fichier fourni par libvirt donne en commentaire.
# Fichier absent ou sans ce réglage : libvirt plus ancien, qui ne connaît qu'iptables.
backend_of() {
  [[ -f "$CONF" ]] || return 0
  sed -n "s/^$1firewall_backend[[:space:]]*=[[:space:]]*\"\([a-z]*\)\".*/\1/p" "$CONF" | tail -1
}
active="$(backend_of '[[:space:]]*')"
backend="${active:-$(backend_of '#[[:space:]]*')}"

if [[ "${backend:-iptables}" != nftables ]]; then
  echo "Rien à changer : libvirt utilise déjà iptables, Docker ne bloque pas les VM."
  echo "Si vos VM n'ont pas accès à Internet, la cause est ailleurs."
  exit 0
fi
if [[ -n "$active" ]]; then
  echo "$CONF choisit déjà nftables explicitement : ce script ne remplace pas votre réglage." >&2
  echo "Pour le changer : $SETTING, puis redémarrez libvirt." >&2
  exit 1
fi
if ! command -v iptables >/dev/null 2>&1; then
  echo "iptables est absent : installez-le d'abord, sinon les réseaux libvirt ne démarreront plus." >&2
  exit 1
fi

printf '\n%s\n%s\n' "$MARK" "$SETTING" >> "$CONF"
restart_network_daemon
echo "OK — libvirt utilise iptables : Docker ne bloque plus les VM, y compris après un redémarrage."
echo "Pour revenir en arrière : sudo $0 --remove"
