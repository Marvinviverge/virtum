#!/usr/bin/env bash
# Test d'intégration avec de vraies VM, sans interaction : lancé par la CI (job « vm ») sur
# Ubuntu 22.04 et 24.04, et utilisable à la main sur un hôte prêt (virtum doctor OK).
#   VIRTUM_BIN=/usr/bin/virtum scripts/ci-integration.sh
# Couvre : doctor, VM seule (run, SSH à clé épinglée, stop, start, destroy), coupure brutale
# juste après la création, lab d'exemple
# (scripts/smoke-test-lab.sh : ports, ping entre VM), instantané de lab, dossiers partagés
# (lecture seule imposée, rw visible sur l'hôte, ou refus clair si virtiofsd manque), pannes
# provoquées (latence, partition, gel, --duration, chaos run, heal, retour à la normale).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VIRTUM="${VIRTUM_BIN:-$ROOT/target/release/virtum}"
STATE="${VIRTUM_STATE_DIR:-/var/lib/virtum}"
KEY="$STATE/keys/virtum_id_ed25519"
HTTP_PORT=18098
export VIRTUM_LANG=en
# Le script lit aussi la sortie de virsh : en anglais, même sur un hôte en français.
virsh() { LC_ALL=C command virsh "$@"; }
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

step() { echo; echo "::group::$*"; }
end() { echo "::endgroup::"; }
fail() { echo "::error::$*" >&2; exit 1; }

# Colonnes de « virtum ps » pour une VM en marche : NAME LAB ID OS STATUS DISK IP…
# Pas de « exit » dans awk ni de « commande | grep -q » dans ce script : la lecture s'arrête avant
# la fin, la commande peut recevoir SIGPIPE, et pipefail fait échouer le tout (code 141).
vm_field() { "$VIRTUM" ps | awk -v n="$1" -v f="$2" '$1 == n && !seen++ { print $f }'; }

# out_has <motif> <commande…> : la commande réussit et sa sortie contient le motif.
out_has() {
  local pattern="$1" out; shift
  out="$("$@")" || return
  grep -q "$pattern" <<< "$out"
}

# SSH avec la clé d'hôte épinglée par Virtum (garantie G2 de SECURITY.md).
vm_ssh() {
  local id="$1" ip="$2"; shift 2
  ssh -F /dev/null -i "$KEY" -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=20 \
    -o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$STATE/instances/$id/known_hosts" \
    -o GlobalKnownHostsFile=/dev/null -o "HostKeyAlias=$id" "virtum@$ip" "$@"
}

# Répond « y » aux confirmations. Pas de « yes | » : avec pipefail, yes reçoit SIGPIPE
# quand la commande se termine, et le pipeline échoue.
confirm() { printf 'y\ny\ny\n' | "$@"; }

http_code() { curl -s -o /dev/null --max-time 5 -w '%{http_code}' "http://127.0.0.1:$HTTP_PORT/" || true; }

[[ -x "$VIRTUM" ]] || fail "binaire introuvable : $VIRTUM"
"$VIRTUM" --version

step "virtum doctor"
"$VIRTUM" doctor
end

step "Images"
"$VIRTUM" pull debian-13
"$VIRTUM" pull ubuntu-26.04
end

step "VM seule : run, ssh, stop, start, destroy"
"$VIRTUM" run --name ci-vm --os debian-13
id="$(vm_field ci-vm 3)"; ip="$(vm_field ci-vm 7)"
[[ "$id" == vm-* && -n "$ip" ]] || fail "VM ci-vm absente de virtum ps"
[[ "$(vm_ssh "$id" "$ip" hostname)" == ci-vm ]] || fail "nom d'hôte inattendu"
machine="$(virsh -c qemu:///system dumpxml "$id" | grep -o "machine='[^']*'")"
echo "type de machine : $machine"
"$VIRTUM" stop ci-vm
out_has "^ci-vm .*shut off" "$VIRTUM" ps -a || fail "ci-vm n'est pas arrêtée"
"$VIRTUM" start ci-vm
ip="$(vm_field ci-vm 7)"
[[ "$(vm_ssh "$id" "$ip" hostname)" == ci-vm ]] || fail "SSH impossible après start"
confirm "$VIRTUM" destroy ci-vm
list="$("$VIRTUM" ps -a)" # à part : dans « if … | grep », un échec de virtum passerait pour « absente »
if grep -q "^ci-vm " <<< "$list"; then fail "ci-vm toujours listée après destroy"; fi
[[ ! -d "$STATE/instances/$id" ]] || fail "dossier d'instance encore présent"
end

step "Coupure brutale juste après la création"
# Régression : cloud-init écrit la configuration réseau au premier démarrage ; sans `sync`
# avant « VM prête », une coupure aussitôt après la perdait et la VM redémarrait sans IP.
"$VIRTUM" run --name ci-cut --os debian-13
id="$(vm_field ci-cut 3)"
virsh -c qemu:///system destroy "$id"
"$VIRTUM" start ci-cut || fail "ci-cut ne redémarre pas après une coupure brutale"
ip="$(vm_field ci-cut 7)"
[[ "$(vm_ssh "$id" "$ip" hostname)" == ci-cut ]] || fail "SSH impossible après la coupure"
confirm "$VIRTUM" destroy ci-cut
end

step "Lab d'exemple (smoke-test-lab.sh)"
VIRTUM_BIN="$VIRTUM" bash "$ROOT/scripts/smoke-test-lab.sh"
end

step "Instantané de lab : create, casse, restore"
"$VIRTUM" up -f "$ROOT/examples/Virtumfile"
"$VIRTUM" snapshot create ci-avant -f "$ROOT/examples/Virtumfile"
for _ in $(seq 1 30); do [[ "$(http_code)" == 200 ]] && break; sleep 2; done
[[ "$(http_code)" == 200 ]] || fail "nginx ne répond pas après l'instantané"
web_id="$(vm_field web 3)"; web_ip="$(vm_field web 7)"
vm_ssh "$web_id" "$web_ip" sudo rm -f /var/www/html/index.nginx-debian.html
code="$(http_code)"; echo "après casse : HTTP $code"
[[ "$code" != 200 ]] || fail "la casse n'a pas eu d'effet"
confirm "$VIRTUM" snapshot restore ci-avant -f "$ROOT/examples/Virtumfile"
for _ in $(seq 1 30); do [[ "$(http_code)" == 200 ]] && break; sleep 2; done
[[ "$(http_code)" == 200 ]] || fail "nginx ne répond pas après la restauration"
confirm "$VIRTUM" down -f "$ROOT/examples/Virtumfile" --destroy
end

step "Dossiers partagés"
# Diagnostic : la lecture seule passe par bubblewrap quand virtiofsd n'a pas --readonly.
echo "virtiofsd : $(/usr/libexec/virtiofsd --version 2>&1 | head -1 || echo absent)"
echo "apparmor_restrict_unprivileged_userns = $(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null || echo -)"
if bwrap --ro-bind / / true 2> "$WORK/bwrap.err"; then echo "bubblewrap : OK"; else echo "bubblewrap : ÉCHEC — $(cat "$WORK/bwrap.err")"; fi
lab="$WORK/mnt"
mkdir -p "$lab/src"
echo depuis-hote > "$lab/src/hello.txt"
cat > "$lab/Virtumfile" <<'EOF'
name: ci-mnt
machines:
  m:
    os: debian-13
    mounts:
      - ./src:~/src
      - ./out:~/out:rw
EOF
doctor_out="$("$VIRTUM" doctor 2>&1)"
# Root dans la VM ne peut pas poser d'exécutable setuid au nom de l'utilisateur de l'hôte.
check_no_setuid() { # $1 : dossier de l'hôte partagé en rw sous ~/out
  if vm_ssh "$m_id" "$m_ip" 'cp /bin/true out/s && sudo chmod 4755 out/s'; then fail "chmod setuid accepté dans un partage rw"; fi
  [[ -f "$1/s" && ! -u "$1/s" ]] || fail "fichier setuid sur l'hôte"
  echo "chmod setuid refusé dans le partage rw"
}
check_rw_share() { # partage rw : la VM écrit, l'hôte lit
  "$VIRTUM" up -f "$1"
  m_id="$(vm_field m 3)"; m_ip="$(vm_field m 7)"
  vm_ssh "$m_id" "$m_ip" 'echo depuis-vm > out/r.txt'
  [[ "$(cat "$(dirname "$1")/out/r.txt")" == depuis-vm ]] || fail "écriture rw invisible sur l'hôte"
  check_no_setuid "$(dirname "$1")/out"
  confirm "$VIRTUM" down -f "$1" --destroy --purge
}
if grep -q "shared folders (\`mounts:\`) do not" <<< "$doctor_out"; then
  # virtiofsd absent ou incompatible (Debian 12, Ubuntu 22.04), SELinux enforcing : refus attendu.
  if "$VIRTUM" up -f "$lab/Virtumfile" > "$WORK/up.log" 2>&1; then
    fail "dossiers partagés acceptés alors que doctor les dit indisponibles"
  fi
  grep -q "Shared folders (\`mounts:\`) unavailable" "$WORK/up.log" || { cat "$WORK/up.log"; fail "refus sans message clair"; }
  echo "dossiers partagés indisponibles sur cet hôte : refus clair, comme attendu"
elif grep -q "read-only shares unavailable" <<< "$doctor_out"; then
  # Lecture seule impossible (Ubuntu 24.04 : virtiofsd sans --readonly, bubblewrap bloqué) :
  # refus clair avant toute création, puis un partage rw doit fonctionner.
  if "$VIRTUM" up -f "$lab/Virtumfile" > "$WORK/up.log" 2>&1; then
    fail "partage en lecture seule accepté alors que doctor le dit impossible"
  fi
  grep -q "Read-only volume 'src'" "$WORK/up.log" || { cat "$WORK/up.log"; fail "refus sans message clair"; }
  list="$("$VIRTUM" ps -a)"
  if grep -q "ci-mnt" <<< "$list"; then fail "VM créée malgré le refus"; fi
  echo "lecture seule impossible sur cet hôte : refus clair ; essai d'un partage rw"
  mkdir -p "$WORK/rw"
  printf 'name: ci-rw\nsubnet: 10.99.0.0/24\nmachines:\n  m:\n    os: debian-13\n    mounts:\n      - ./out:~/out:rw\n' > "$WORK/rw/Virtumfile"
  check_rw_share "$WORK/rw/Virtumfile"
else
  "$VIRTUM" up -f "$lab/Virtumfile"
  m_id="$(vm_field m 3)"; m_ip="$(vm_field m 7)"
  [[ "$(vm_ssh "$m_id" "$m_ip" cat src/hello.txt)" == depuis-hote ]] || fail "partage en lecture illisible"
  if vm_ssh "$m_id" "$m_ip" touch src/x 2>/dev/null; then fail "partage en lecture seule inscriptible"; fi
  vm_ssh "$m_id" "$m_ip" 'echo depuis-vm > out/r.txt'
  [[ "$(cat "$lab/out/r.txt")" == depuis-vm ]] || fail "écriture rw invisible sur l'hôte"
  check_no_setuid "$lab/out"
  confirm "$VIRTUM" down -f "$lab/Virtumfile" --destroy --purge
fi
end

step "Pannes provoquées (virtum chaos)"
lab="$WORK/chaos"
mkdir -p "$lab"
cat > "$lab/Virtumfile" <<'EOF'
name: ci-chaos
subnet: 10.98.0.0/24
machines:
  ca:
    os: debian-13
    ram: 1024
  cb:
    os: ubuntu-26.04
    ram: 1024
EOF
"$VIRTUM" up -f "$lab/Virtumfile"
ca_id="$(vm_field ca 3)"; ca_ip="$(vm_field ca 7)"; cb_id="$(vm_field cb 3)"; cb_ip="$(vm_field cb 7)"
rtt_ms() { vm_ssh "$ca_id" "$ca_ip" "ping -c 3 -q $cb_ip" | awk -F/ '/^rtt/ { print int($5) }'; }
no_fault() { out_has "^No active fault" "$VIRTUM" chaos status -f "$lab/Virtumfile" || fail "$1"; }
echo "rtt ca → cb avant : $(rtt_ms) ms"

"$VIRTUM" chaos latency ca --delay 200ms --to cb
rtt="$(rtt_ms)"; echo "rtt ca → cb avec 200 ms : $rtt ms"
(( rtt >= 180 )) || fail "latence sans effet ($rtt ms)"
"$VIRTUM" chaos status -f "$lab/Virtumfile" --json > "$WORK/chaos.json"
python3 -I - "$WORK/chaos.json" <<'PY' || fail "status --json inattendu"
import json, sys
d = json.load(open(sys.argv[1]))
assert d["version"] == 1, d
[f] = d["faults"]
assert (f["kind"], f["machine"], f["to"], f["presence"]) == ("latency", "ca", ["cb"], "present"), f
assert f["params"]["delay_ms"] == 200, f
PY

"$VIRTUM" chaos partition ca cb
if vm_ssh "$ca_id" "$ca_ip" "ping -c 2 -W 1 -q $cb_ip" > /dev/null; then fail "partition sans effet"; fi

"$VIRTUM" chaos freeze cb
out_has paused virsh -c qemu:///system domstate "$cb_id" || fail "cb n'est pas gelée"
# Débit de ca : libvirt pose un filtre de sortie (qdisc ingress) sur son vnet.
ca_vnet="$(virsh -c qemu:///system domiflist "$ca_id" | awk '$1 ~ /^vnet/ && !seen++ { print $1 }')"
"$VIRTUM" chaos bandwidth ca --rate 2mbit
out_has ingress /usr/sbin/tc qdisc show dev "$ca_vnet" || fail "bandwidth : pas de filtre de sortie sur $ca_vnet"
"$VIRTUM" chaos status -f "$lab/Virtumfile"

"$VIRTUM" chaos heal -f "$lab/Virtumfile"
no_fault "pannes encore actives après heal"
out_has running virsh -c qemu:///system domstate "$cb_id" || fail "cb toujours gelée après heal"
if out_has ingress /usr/sbin/tc qdisc show dev "$ca_vnet"; then
  /usr/sbin/tc filter show dev "$ca_vnet" parent ffff:
  fail "filtre de sortie resté sur $ca_vnet après heal : ca encore bridée en émission"
fi
rtt="$(rtt_ms)"; echo "rtt ca → cb après heal : $rtt ms"
(( rtt < 50 )) || fail "latence encore présente après heal ($rtt ms)"

# --duration : levée automatique à l'échéance.
"$VIRTUM" chaos loss ca --percent 100 --to cb --duration 3s
no_fault "panne --duration non levée"
vm_ssh "$ca_id" "$ca_ip" "ping -c 2 -W 2 -q $cb_ip" > /dev/null || fail "cb injoignable après --duration"

# Scénario : validé, appliqué, levé à l'échéance du fichier. Le gel de ca, écrit avant
# la latence de ca (posée par SSH), passe après elle, et c'est annoncé.
cat > "$lab/chaos.yml" <<'EOF'
duration: 3s
faults:
  - freeze: { machine: ca }
  - latency: { machine: ca, delay: 100ms, to: [cb] }
  - slow-disk: { machine: cb, iops: 50 }
EOF
"$VIRTUM" chaos run "$lab/chaos.yml" -f "$lab/Virtumfile" 2> "$WORK/run.log" || { cat "$WORK/run.log"; fail "scénario refusé"; }
cat "$WORK/run.log"
grep -q "chaos.yml:3 .*4" "$WORK/run.log" || fail "report du gel non annoncé"
no_fault "scénario non levé"
out_has running virsh -c qemu:///system domstate "$ca_id" || fail "ca toujours gelée après le scénario"
printf 'faults:\n  - freeze: { machine: cc }\n' > "$lab/bad.yml"
if "$VIRTUM" chaos run "$lab/bad.yml" -f "$lab/Virtumfile" 2> "$WORK/bad.log"; then fail "scénario invalide accepté"; fi
grep -q "bad.yml:2" "$WORK/bad.log" || { cat "$WORK/bad.log"; fail "erreur de scénario sans numéro de ligne"; }
confirm "$VIRTUM" down -f "$lab/Virtumfile" --destroy
end

step "État final"
"$VIRTUM" ps -a
end
echo "OK — intégration réussie."
