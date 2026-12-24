# Sécurité de Virtum

Ce document décrit contre qui Virtum protège, ce qu'il garantit, et ce qu'il ne peut pas garantir. Chaque garantie est rattachée au code qui la porte et aux tests qui la vérifient : une régression doit faire échouer un test.

## Modèle de menace

Virtum est une CLI lancée par un utilisateur de l'hôte. Elle pilote `qemu:///system` (libvirt système), lance `virtiofsd`, `socat`, `ssh` et `ansible-playbook` sous cet utilisateur.

| Acteur | Ce qu'il contrôle | Confiance |
| :--- | :--- | :--- |
| **L'invité d'une VM** (adversaire principal) | Tout ce qui tourne dans la VM, en root : ses réponses DHCP (nom d'hôte, client-id), l'agent invité, l'ARP, sa clé SSH, le contenu des partages qu'on lui donne en écriture | Aucune |
| **Une autre VM du réseau de lab** | Le trafic du réseau de lab, ses propres baux DHCP | Aucune |
| **Une machine du réseau local** (VM en `bridge`, ou `ports:` en `bind: lan`) | Le trafic du LAN : elle joint directement une VM en bridge, et peut répondre à sa place sur le LAN | Aucune |
| **Un autre compte Unix de l'hôte**, hors des groupes `libvirt` et `kvm` | Ses propres fichiers | Aucune |
| **Le Virtumfile et le playbook** | Ce que Virtum crée, et le code Ansible exécuté sur l'hôte | Totale : c'est du code de l'utilisateur |
| **L'utilisateur, root, les membres des groupes `libvirt` et `kvm`, libvirt, QEMU, le noyau** | Tout | Totale |

**Usage visé : un poste de développement à un seul utilisateur.** Les comptes des groupes `libvirt` et `kvm` sont de confiance, car l'accès à `qemu:///system` vaut presque root (voir Limites). Le réseau, lui, ne l'est pas : les invités, les autres VM et, dès qu'une VM est en bridge ou qu'un port est ouvert sur le LAN, les machines du réseau local sont des adversaires.

Virtum distingue quand même ses objets de ceux d'un autre Virtum sur le même libvirt (G3), pour ne jamais en arrêter ou en supprimer un par erreur.

## Garanties

| # | Garantie | Où |
| :--- | :--- | :--- |
| **G1** | Rien de ce qu'un invité peut modifier n'est exécuté sur l'hôte. Les partages sont **en lecture seule par défaut**, imposée côté hôte (`virtiofsd --readonly`, ou virtiofsd sous bubblewrap avec le dossier monté en lecture seule). `ansible-playbook` tourne sur une **copie privée** du dossier du playbook, d'où les partages inscriptibles (`rw`) sont exclus ; un lien qui en sort est copié lui aussi, sans les partages `rw` qu'il atteint. Un partage `rw` ne peut contenir ni le Virtumfile, ni le playbook, ni le fichier `requirements`, ni une source locale qu'il cite, ni le projet d'un autre lab de l'état (avec ou sans partage). `ansible-galaxy` tourne dans le dossier du Virtumfile. Les commandes qui agissent sur l'hôte d'après un Virtumfile (`up`, `down`, `apply`, `provision`, `open`, `close`, `snapshot`, `chaos`) refusent un Virtumfile situé dans un partage `rw` actif. Les partages ne peuvent pas s'imbriquer, y compris entre labs d'un même état. | `hypervisor/libvirt/shares.rs` (`start_virtiofsd`), `ansible.rs` (`snapshot_project`), `virtumfile.rs` (`ensure_host_code_outside_shares`), `mounts.rs` (`ensure_not_nested_across_instances`, `ensure_virtumfile_outside_writable_shares`) |
| **G2** | Ce que fournit l'invité ne sert pas à l'identifier. Les baux DHCP sont lus par colonnes (MAC, IP) ; nom d'hôte et client-id sont ignorés. La clé d'hôte SSH de chaque VM est **générée par Virtum**, remise à la VM par cloud-init (qui n'en crée aucune autre) et **épinglée avant son premier démarrage** (`HostKeyAlias=<id de la VM>`, `known_hosts` de l'instance, `StrictHostKeyChecking=yes`) : une autre machine qui répond à la place de la VM, même à la toute première connexion, présente une autre clé et la connexion est refusée. | `hypervisor/libvirt/domain.rs` (`parse_dhcp_lease_line`), `ssh.rs` (`generate_guest_host_key`, `SshSessionOpts`), `cloud_init.rs` |
| **G3** | Virtum ne touche qu'à ses propres ressources. Domaines et réseaux portent un marqueur de propriétaire (métadonnées libvirt) ; un objet marqué par un autre Virtum n'est ni démarré, ni arrêté, ni redéfini, ni supprimé, ni visé par une panne (`virtum chaos`). Un objet sans marqueur n'est touché que s'il utilise le disque de l'instance. Un signal n'est envoyé qu'à un processus de l'utilisateur dont la ligne de commande correspond. | `hypervisor/libvirt/ownership.rs`, `hypervisor/libvirt/domain.rs` (`refuse_foreign_domain`), `hypervisor/libvirt/network.rs`, `procs.rs` |
| **G4** | Les fichiers d'état ne suivent pas de lien symbolique : écriture atomique (`O_EXCL | O_NOFOLLOW` puis `rename`), relecture seulement d'un fichier régulier de l'utilisateur. Clé privée en 0600, répertoire des clés en 0700. La racine d'un partage est fermée aux autres comptes au démarrage de la VM. Un invité ne peut pas déposer dans un partage `rw` d'exécutable setuid ou setgid au nom de l'utilisateur : un filtre seccomp interdit ces bits à virtiofsd (qui perd aussi `CAP_FSETID` et `CAP_MKNOD` si Virtum est lancé en root). | `fsutil.rs`, `ssh.rs`, `mounts.rs` (`restrict_share_root`), `hypervisor/libvirt/setid_filter.rs` |
| **G5** | Le Virtumfile est validé avant usage : noms (lab, machines, volumes, groupes, instantanés), chemins hôte relatifs et sous le Virtumfile, chemins invité sous `/home/virtum`, partages non imbriqués. Les valeurs passées à `virsh`, `ssh` et cloud-init le sont en arguments séparés, sans shell. | `virtumfile.rs`, `mounts.rs`, `cloud_init.rs` |
| **G6** | Chaque lab a son réseau libvirt isolé (`virtum-lab-<nom>`). Les `ports:` n'écoutent que sur `127.0.0.1`, sauf `bind: lan` explicite (confirmé). Chaque redirection relaie au plus 64 connexions à la fois. Un changement de cartes réseau d'une machine déployée (bridge ↔ lab) bloque `plan`, `apply` et `up` : il demande `destroy` puis `up`. | `hypervisor/libvirt/network.rs`, `port_forward.rs`, `hypervisor/libvirt/ports.rs`, `lab_diff.rs` |
| **G7** | Aucun secret n'est affiché ni écrit dans les journaux : la clé privée de l'utilisateur n'est jamais lue par Virtum, seulement passée par chemin à `ssh`. La clé d'hôte d'une VM n'existe sur l'hôte que dans `user-data` et l'ISO cloud-init de son instance. Le texte venu d'une VM (erreur d'une commande `provision`, sortie d'`ansible-playbook` et d'`ansible-galaxy`) est affiché sans ses caractères de contrôle (seules les couleurs de texte d'Ansible sont gardées) : une VM ne peut pas envoyer de séquences au terminal de l'utilisateur. | `ssh.rs`, `ansible.rs` (`run_inherited`), `output.rs` (`sanitize_terminal`) |

## Limites

Ce que Virtum ne protège pas, et ce qu'il faut faire à la place :

- **Accéder à `qemu:///system`, c'est presque être root.** Être membre du groupe `libvirt` permet de créer une VM qui monte n'importe quel disque de l'hôte. Ne mettez dans ce groupe que des comptes de confiance.
- **Un Virtumfile est du code.** Lancer le Virtumfile ou le playbook d'un inconnu revient à exécuter son code sur votre machine.
- **Partage `rw`** : la VM peut y écrire n'importe quoi. N'exécutez pas sur l'hôte ce qu'elle y dépose, et ne placez pas dans un partage `rw` un dossier que l'hôte lit (dépôt Git avec hooks, configuration d'un outil…). Root dans la VM peut aussi changer les droits du dossier partagé, et donc le rouvrir aux autres comptes de l'hôte : n'y mettez rien qu'ils ne doivent pas lire. Le filtre setuid ne distingue pas les dossiers : `chmod g+s` est refusé aussi sur un dossier, depuis la VM.
- **Ansible** : seul le dossier du playbook est copié. Un fichier chargé par chemin absolu, ou par `../` hors de ce dossier, n'est pas protégé par la copie (un `../` échoue, un chemin absolu vers un partage `rw` serait lu tel quel).
- **Partages créés avant la lecture seule par défaut** : le virtiofsd déjà lancé reste en écriture jusqu'à `virtum destroy` puis `virtum up`.
- **VM en bridge** : elle est sur le LAN comme une machine physique et toutes les machines du réseau peuvent la joindre. Virtum n'y filtre rien : le pare-feu et les services de la VM sont à la charge de l'invité. Préférez un réseau de lab avec des `ports:` locaux quand la VM n'a pas à être vue du LAN.
- **VM créées avant la version 1.2.0** : leur clé d'hôte a été enregistrée à la première connexion (confiance au premier usage), et une VM jamais jointe l'enregistrera encore ainsi. Recréez-les (`virtum destroy` puis `virtum run` ou `virtum up`) pour profiter de l'épinglage dès la création.
- **Clé d'hôte d'une VM** : quiconque lit le dossier de l'instance (l'utilisateur, et QEMU pour l'ISO cloud-init) peut se faire passer pour cette VM. Les membres du groupe `libvirt` contrôlent déjà toutes les VM.
- **`--insecure-ssh`** désactive la vérification de la clé d'hôte. Réservé aux scripts de confiance.
- **virtiofsd tourne toujours avec `--sandbox=none`**, avec ou sans `uidmap` : il n'est pas confiné au dossier partagé, et une faille de virtiofsd donnerait les droits de l'utilisateur. La lecture seule reste imposée (`--readonly` ou bubblewrap).
- **socat antérieur à 1.8** (Debian 12, Ubuntu 22.04) : socat ne sait pas recevoir le port déjà ouvert par Virtum, il l'ouvre lui-même. Un autre compte local qui prendrait le port dans l'intervalle ne peut pas détourner la redirection (socat ne démarre pas et la commande échoue), mais peut l'empêcher. Avec socat ≥ 1.8, le port n'est jamais libre.
- **Ubuntu 24.04 : pas de partage en lecture seule par défaut.** Son virtiofsd (1.10) n'a pas `--readonly`, et AppArmor y bloque bubblewrap. Virtum refuse alors les partages en lecture seule plutôt que de les monter en écriture. Voir la section suivante.
- **Sessions SSH vers une VM** : chaque commande a une échéance côté hôte (2 minutes, 30 minutes pour une commande `provision`, 60 secondes pour une panne `tc`) et une sortie plafonnée. Une VM qui garde la session ouverte ou répond sans fin est coupée, mais peut retarder la commande jusqu'à l'échéance. `virtum shell` (session interactive) n'a pas d'échéance.
- **Pannes provoquées (`virtum chaos`)** : latence, perte et partition sont des règles `tc` posées dans l'invité ; root dans l'invité peut les retirer ou les modifier. Elles servent à tester, jamais à isoler une VM. Virtum n'y envoie que des valeurs qu'il a validées (adresses IPv4, nombres, nom de carte), par `sudo -n tc -batch -`, sans shell. Les pannes côté hôte (gel, débit, coupure, disque) ne touchent que la VM en marche, jamais sa définition.
- **Failles de QEMU, libvirt, virtiofsd, du noyau ou des images cloud** : hors de portée de Virtum. Tenez l'hôte et les images à jour (`virtum pull`).

## Ubuntu 24.04 : partages en lecture seule et AppArmor

Sur Ubuntu 24.04, virtiofsd (1.10) n'a pas l'option `--readonly`. Virtum impose alors la lecture seule en lançant virtiofsd sous bubblewrap, dans un espace de noms où le dossier partagé est monté en lecture seule. Mais Ubuntu 24.04 interdit les espaces de noms utilisateur aux programmes qui n'ont pas de profil AppArmor (`kernel.apparmor_restrict_unprivileged_userns = 1`) : bubblewrap échoue, et Virtum refuse les partages en lecture seule (`virtum doctor` le signale). Les partages `rw` fonctionnent.

**Option : autoriser bubblewrap par un profil AppArmor.** Testé sur Ubuntu 24.04.5 avec Virtum 1.4.2 : la lecture seule est de nouveau imposée côté hôte.

```bash
sudo tee /etc/apparmor.d/bwrap > /dev/null <<'EOF'
abi <abi/4.0>,
include <tunables/global>

profile bwrap /usr/bin/bwrap flags=(unconfined) {
  userns,

  include if exists <local/bwrap>
}
EOF
sudo apparmor_parser -r /etc/apparmor.d/bwrap
virtum doctor     # la ligne virtiofsd ne signale plus de limite
```

> **Avertissement.** Ce profil ne concerne pas que Virtum : **tout programme et tout compte** de la machine peut alors utiliser bubblewrap pour créer des espaces de noms utilisateur. Ubuntu les a restreints volontairement, parce que de nombreuses failles d'élévation de privilèges du noyau passent par eux. Ce profil rouvre cette surface d'attaque pour toute la machine. Ne l'installez que sur un poste dont vous êtes le seul utilisateur et que vous tenez à jour, pas sur un serveur partagé.

Pour revenir en arrière :

```bash
sudo apparmor_parser -R /etc/apparmor.d/bwrap && sudo rm /etc/apparmor.d/bwrap
```

Sans ce profil, deux alternatives qui ne touchent pas à la sécurité de l'hôte :

- déclarer le partage en écriture (`./dossier:~/chemin:rw`), en sachant que la VM peut alors y écrire (voir Limites, partage `rw`) ;
- utiliser un système dont virtiofsd a `--readonly` (1.11 ou plus récent) : Ubuntu 26.04, Debian 13, Fedora, Arch.

## Serveur commun : une VM par personne

Virtum reste un outil à un seul utilisateur. Pour le partager entre plusieurs personnes (une école, une équipe), donnez à chacune sa propre VM Linux, avec Virtum installé dedans (README, Installation, « Dans une VM »). Chaque personne est root dans sa VM : ce qui protège le serveur et les autres VM, c'est l'hyperviseur, pas Virtum.

- **Virtum ne donne aucun accès à l'hyperviseur** : il tourne entièrement dans la VM, sans compte, API ni stockage de l'hôte.
- **Réseau d'administration séparé** : les VM des utilisateurs ne doivent pas joindre l'interface d'administration de l'hyperviseur (pour Proxmox : port 8006 et SSH). C'est le risque le plus réaliste.
- **VM cloisonnées entre elles** : pare-feu de l'hyperviseur sur chaque VM, pour qu'une personne n'atteigne pas la VM d'une autre.
- **Virtualisation imbriquée** : Virtum en a besoin dans ce montage, et elle ajoute de la surface d'attaque au noyau de l'hôte (des failles d'évasion de VM ont déjà touché ce code). Tenez l'hyperviseur à jour et ne l'activez que pour les VM qui en ont besoin.
- **`bind: lan` et `bridge`** exposent des VM de lab sur le réseau des utilisateurs. Un lab de formation contient souvent des machines volontairement vulnérables : gardez les `ports:` locaux (par défaut) ou cloisonnez ce réseau.
- **Hyperviseur testé** : KVM/libvirt. Proxmox (lui aussi basé sur KVM), VMware et Hyper-V ne sont pas testés.

## Signaler une faille

Écrivez à **security@virtum.dev**, ou ouvrez un signalement privé (security advisory) sur le [dépôt GitHub](https://github.com/Marvinviverge/virtum/security/advisories/new), avec les étapes pour reproduire et la version concernée (`virtum --version`). Ne publiez pas de détails d'exploitation avant le correctif.
