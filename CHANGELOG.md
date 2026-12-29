# Changelog

Les versions suivent le [versionnage sémantique](https://semver.org/lang/fr/).

## [1.5.4] - 2026-12-29

### Corrigé

- **VM sans accès à Internet avec Docker** (signalé et analysé par Téo Franoux, #65) : quand Docker passe la politique de la chaîne iptables `FORWARD` à `DROP` et que libvirt utilise son pare-feu nftables (par défaut sur Fedora 41 et plus récent, et sur Arch), les VM joignent l'hôte mais pas Internet. `virtum run`, `up` et `start` le détectent depuis la VM, avant la provision, et donnent la commande à lancer. Le nouveau script `setup-docker-libvirt.sh` règle libvirt sur iptables (`/etc/libvirt/network.conf`), la solution documentée par Fedora ; `--remove` retire le réglage.
- **Commandes conseillées à copier telles quelles** : après une installation par l'archive ou les sources, Virtum affichait `<dossier de l'archive ou des sources>/scripts/…`. `setup-var-lib.sh` garde maintenant une copie des scripts dans `/usr/local/share/virtum`, et Virtum donne leur vrai chemin.

## [1.5.3] - 2026-12-24

### Sécurité

Correctifs des deux derniers constats de l'audit de la 1.5.0, reproduits dans de vraies VM.

- **Partages `rw`** : root dans la VM pouvait rouvrir le dossier partagé aux autres comptes de l'hôte (`chmod 0777` du point de montage) et y poser un exécutable setuid au nom de l'utilisateur, qu'un autre compte local pouvait lancer. virtiofsd tourne maintenant sous un filtre seccomp qui lui interdit les bits setuid et setgid. Si Virtum est lancé en root, virtiofsd perd aussi les droits de garder ces bits à l'écriture et de créer des fichiers de périphérique. Conséquence : depuis la VM, `chmod g+s` échoue aussi sur un dossier d'un partage `rw`. Les VM en marche doivent être arrêtées puis relancées. Pour chercher un fichier posé avant la mise à jour : `find <dossier partagé> -type f -perm /6000`.
- **Agent invité hostile** : une VM en bridge dont l'agent ne répondait jamais bloquait `virtum up` et `virtum start` sans limite, malgré le délai annoncé. Virtum n'utilise plus la source de libvirt qui attend l'agent sans limite, et lui laisse 5 secondes ailleurs.
- **`virtum stop`** : l'arrêt passe par ACPI, sans attendre l'agent invité. Un agent qui ne répondait pas le retardait d'une minute.

## [1.5.2] - 2026-12-24

### Corrections

- **Poste dans une autre langue que l'anglais** : Virtum lisait la sortie de `virsh` en anglais, alors que `virsh` la traduit quand les traductions de libvirt sont installées (Fedora, Debian, Arch ; Ubuntu ne les fournit pas). `virtum doctor` déclarait le réseau `default` arrêté, et l'état des VM n'était pas reconnu. Les outils dont Virtum lit la sortie sont maintenant toujours lancés en anglais (issue 36).
- **Fedora avec `setfacl`** : aucune VM ne pouvait être créée (« setfacl u:libvirt-qemu:rx failed »). Le compte de QEMU s'appelle `qemu` sur Fedora, RHEL et openSUSE, `libvirt-qemu` ailleurs : Virtum prend celui qui existe (issue 37).
- **Instantanés d'une VM en marche sur Debian, Fedora et Arch** : depuis la 1.5.1, `virtum snapshot` échouait (« Permission denied » sur `disk.qcow2`), car libvirt y attribue le disque à un groupe propre à QEMU. L'utilisateur garde maintenant un accès à son nom au disque de ses VM ; les autres comptes n'en ont toujours aucun. Le paquet `acl` devient nécessaire : le `.deb` l'installe, `virtum doctor` le vérifie. Une VM déjà en marche pendant la mise à jour doit être arrêtée puis relancée une fois.
- **`virtum doctor` avec une VM en marche** : sur ces mêmes systèmes, le contrôle « Images de base des VM » échouait et conseillait à tort de recréer la VM. Il ne donne plus ce conseil que si l'image de base manque vraiment.
- **Conseils d'installation** : `virtum doctor` et les messages d'erreur donnent la commande et le nom de paquet de la distribution (`apt`, `dnf` ou `pacman`), au lieu de `sudo apt install` partout. `doctor` ne réclame plus la règle AppArmor sur un hôte sans AppArmor.
- **Sortie coupée** : une commande dont la sortie est fermée avant la fin (`virtum ps | head -1`) ne plante plus avec « failed printing to stdout: Broken pipe » et le code 101. La fin de l'affichage est perdue, mais la commande va au bout de son travail : `virtum up | head` ne laisse pas un lab à moitié créé.

## [1.5.1] - 2026-12-24

### Sécurité

Correctifs des cinq constats de gravité moyenne d'un nouvel audit de la 1.5.0.

- **`ansible.requirements`** : chaque source est lue comme ansible-galaxy la lit (préfixes `git+`, suffixes `,version` et `#fragment`, noms nus, URL `file://` avec hôte ou encodée) et refusée si elle est dans un partage `rw` ou en contient un. Une source qui a la forme d'un chemin mais reste introuvable est refusée, et les fichiers `include:` sont vérifiés. ansible-galaxy tourne désormais dans le dossier du Virtumfile : un `./ansible.cfg` du dossier courant n'est plus lu.
- **Copie Ansible** : un lien qui sort du dossier du playbook est copié comme un lien interne, au lieu de rester un lien actif. Un partage `rw` atteint derrière lui, même par un lien imbriqué, est omis.
- **Stockage dans `~/.virtum`** : le disque et l'ISO cloud-init de chaque VM (qui contient sa clé privée d'hôte) passent en 0660, sans aucun droit pour les autres comptes. Les VM existantes sont corrigées à leur prochain démarrage.
- **Racine des partages** : groupe et « autres » sont toujours retirés (0700), sans chercher qui appartient au groupe. Cette énumération n'était fiable ni avec un annuaire (AD, LDAP), ni avec `virtum up --parallel`. Une entrée ACL de groupe nommée sur la racine fait refuser le partage.
- **Journal de virtiofsd** : vidé à chaque démarrage et plafonné à 1 Mio. virtiofsd 1.10 (Ubuntu 24.04) écrit deux lignes par fichier créé dans un partage : un invité pouvait remplir le disque.

Correctifs des constats de faible gravité du même audit.

- **SSH vers les VM** : chaque commande a une échéance côté hôte et une sortie plafonnée (1 Mio et 60 s pour les échanges `tc` de `virtum chaos`, 16 Mio et 120 s par défaut pour `chaos::exec` et `ssh::ssh_exec`, nouvelle `ssh::ssh_exec_limited` pour d'autres limites). Une commande `provision` est arrêtée au bout de 30 minutes. La sonde d'authentification a une entrée nulle : ce que vous tapez pendant l'attente ne part plus vers la VM. `virtum chaos heal` lève les pannes côté hôte de toutes les machines avant de passer par les invités : une VM qui bloque sa session ne retarde plus les autres.
- **Sortie d'Ansible** : `ansible-playbook` et `ansible-galaxy` écrivent par Virtum, qui retire les caractères de contrôle. Un avertissement de module renvoyé par la VM ne peut plus piloter le terminal (changer le titre, écrire dans le presse-papiers). Les couleurs d'Ansible sont gardées, et les invites (`vars_prompt`, mot de passe `become`) restent interactives.
- **Redirections de ports** : au plus 64 connexions relayées à la fois par redirection, et 10 s pour joindre la VM. `stop`, `destroy` et `up` arrêtent aussi les relais en cours.
- **`up` et `apply`** : un volume dont l'accès ou les chemins ont changé, ou une machine passée de `bridge` à `lab` (ou l'inverse), bloque désormais `up` comme `plan`, avant tout effet, au lieu de relancer la VM avec son ancien partage ou son ancienne carte. Une redéfinition (RAM, vCPU, volume ajouté) garde les cartes enregistrées.
- **Projets sans partage** : le dossier du Virtumfile de chaque machine de lab est enregistré, partages ou non. Un autre lab ne peut plus déclarer un partage `rw` qui le contient. `down`, `apply`, `open`, `close`, `snapshot` et `chaos` refusent un Virtumfile situé dans un partage `rw` actif, comme `up` et `provision`.
- **Tests** : les dossiers temporaires des tests sont créés en exclusif, en 0700, avec un nom imprévisible.

## [1.5.0] - 2026-12-20

### Nouveautés

- **`virtum chaos` : pannes provoquées.** Casser volontairement un lab en marche pour voir comment ses services réagissent, puis tout remettre en ordre.
  - Huit pannes : `latency`, `loss` et `partition` (dans l'invité, avec `tc`, par le SSH de Virtum) ; `bandwidth`, `disconnect`, `freeze`, `crash` et `slow-disk` (côté hôte, par libvirt, sur la VM en marche seulement).
  - `--to` limite latence et perte à certaines machines du lab ; `--duration` reste au premier plan et lève la panne à l'échéance ou à Ctrl-C.
  - `virtum chaos status` vérifie que chaque panne est bien en place (et signale celles qu'un redémarrage a effacées) ; `--json` donne un format stable. `virtum chaos heal` lève tout, ou une panne précise (`web/2`).
  - `virtum chaos run chaos.yml` applique un scénario d'un coup, dans l'ordre du fichier, validé en entier avant, avec le numéro de ligne de chaque erreur ([exemple](examples/chaos.yml)).
  - Le trafic SSH de Virtum n'est jamais ralenti. Arrêter, prendre un instantané ou détruire une VM lève ses pannes ; `virtum ps` et `virtum plan` signalent les machines en panne.
  - Le module `virtum::chaos` et `ssh::ssh_exec` sont publics et documentés, pour piloter le moteur depuis un autre programme (`examples/chaos_api.rs`).

## [1.4.3] - 2026-12-20

### Corrections

- **VM coupée brutalement juste après sa création** (coupure de courant, `virsh destroy`, arrêt de WSL) : elle redémarrait sans réseau, à chaque fois (« Aucune adresse IP trouvée … après 60 secondes »), même après `virtum stop` et `virtum start`. cloud-init écrit la configuration réseau au premier démarrage, et ces écritures étaient encore en mémoire dans la VM quand Virtum l'annonçait prête. Virtum lance désormais `sync` dans la VM avant de l'annoncer prête. Reproduit sur Linux natif (2 fois sur 2) et sous WSL2 (3 sur 3) ; plus aucun échec avec le correctif. Un test d'intégration coupe une VM aussitôt créée et vérifie qu'elle redémarre.

### Sécurité

- `serde_json` passe de 1.0.154 à 1.0.157 : corrige trois failles publiées le 06/12/2026 (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659), dont un débordement de pile à l'analyse d'un JSON hostile. Virtum ne lit du JSON que dans ses propres fichiers d'état et dans la sortie de libvirt et de `qemu-img` : le risque était faible.

### Plateformes

- **Windows 11 (WSL2)** : Virtum tourne tel quel dans une distribution Ubuntu de WSL2, y compris sur Windows Famille (validé sur Windows 11 Famille 26H2, WSL 2.6.1, Ubuntu 24.04 ; voir le README). `virtum doctor` détecte WSL2 et vérifie les deux réglages de `.wslconfig` sans lesquels WSL s'arrête, avec les VM, quelques secondes après la fermeture du dernier terminal. Quand un réseau ne démarre pas à cause d'un pont resté d'une session précédente de WSL, `virtum doctor` et `virtum up` conseillent `wsl --shutdown` au lieu de `sudo virsh net-start`. Sous WSL2, `doctor` ne recommande plus le réseau bridge, qui n'atteint pas le réseau local.

### Changements

- **Hôte non x86_64** (ARM, par exemple) : le catalogue d'images ne propose que des images `amd64`. Un `os:` du catalogue y produit désormais un message clair, au lieu de télécharger une image d'une autre architecture. Rien ne change sur x86_64.

### Interne

- **Couche hyperviseur** : toutes les commandes passent désormais par un contrat interne (`src/hypervisor/`) au lieu d'appeler libvirt, `virsh`, `qemu-img`, `virtiofsd`, `socat` ou `cloud-localds` directement. Le moteur libvirt reprend le code existant, sans changement de comportement : mêmes commandes, sorties, messages et fichiers, et les VM et labs déjà créés se pilotent sans migration. Tout le code propre à libvirt est regroupé dans `src/hypervisor/libvirt/` ; les modules `libvirt`, `libvirt_access` et `ownership` ne sont plus exposés par la bibliothèque. Cette réorganisation prépare d'autres moteurs, en particulier macOS. Un test vérifie qu'aucun fichier hors du moteur ne lance les outils de libvirt.
- La CI compile aussi Virtum sur macOS (sans tests ni VM : seul Linux est pris en charge).

## [1.4.2] - 2026-11-28

### Corrections

- **Ubuntu 22.04 et QEMU antérieur à 7.2** : aucune VM ne démarrait (« does not support machine type 'pc-q35-7.2' »). Les nouvelles VM demandent `q35`, que libvirt remplace par la version la plus récente que connaît le QEMU installé. Une VM existante garde son type de machine, même après `virtum apply`.
- **Dossiers partagés avec un compte dont l'UID n'est pas 1000** (comptes d'annuaire LDAP/AD, deuxième compte, CI) : la VM ne pouvait ni lire ni écrire les partages (« Permission denied », « Operation not permitted »), car son utilisateur avait toujours l'UID et le GID 1000. L'utilisateur des nouvelles VM reçoit désormais l'UID et le GID du compte qui lance Virtum (sauf root et comptes système). Testé avec un compte UID 1234567 / GID 1001 et un compte UID 2000123 / groupe `users` (GID 100) : lecture seule imposée, fichiers écrits par la VM appartenant au compte de l'hôte. Les VM existantes gardent leur utilisateur.
- **Ubuntu 24.04 : partages en lecture seule** : son virtiofsd (1.10) n'a pas `--readonly`, et Virtum impose alors la lecture seule avec bubblewrap ; or Ubuntu 24.04 restreint les espaces de noms utilisateur (AppArmor), ce qui bloque bubblewrap dans une session normale. Le partage échouait après 5 s (« Timed out waiting for the virtiofsd socket »). Virtum essaie désormais réellement bubblewrap : si la lecture seule ne peut pas être imposée, `virtum doctor` le signale et le partage est refusé avant toute création, avec un message clair. Les partages `rw` fonctionnent. Les autres systèmes validés ont un virtiofsd avec `--readonly` et ne sont pas concernés. SECURITY.md documente l'option d'un profil AppArmor pour bubblewrap, avec son coût en sécurité.
- **Dossiers partagés : virtiofsd qui ne démarre pas** : le message renvoyait vers le journal de virtiofsd, que Virtum supprime aussitôt en nettoyant la VM ratée. Les dernières lignes de ce journal sont désormais recopiées dans le message d'erreur.

### Plateformes

- **Ubuntu 22.04** (paquet `.deb`) : validé avec Virtum 1.4.2, dans une VM (6 vCPU, 8 Go, virtualisation imbriquée) sur un hôte Ubuntu 24.04. Noyau 5.15, libvirt 8.0.0, QEMU 6.2, socat 1.7.4 (repli `TCP-LISTEN`). `virtum doctor` (15/15), VM seule, lab d'exemple avec ports et provision, instantané de lab, `make smoke-lab`. Dossiers partagés indisponibles, comme sur Debian 12 : pas de paquet `virtiofsd` (Virtum les refuse avec un message clair). Le réseau `default` d'Ubuntu choisit seul un sous-réseau libre. Avec Virtum 1.4.1, aucune VM ne démarre sur ce système (type de machine).
- **Ubuntu 26.04** (paquet `.deb`) : validé comme hôte avec Virtum 1.4.2, même protocole, dossiers partagés compris (noyau 7.0, libvirt 12.0, QEMU 10.2, socat 1.8.1).
- Revérifiés avec la 1.4.2, même protocole : Debian 13, Fedora 45 et Arch Linux (résultats identiques à la 1.4.1), et Ubuntu 24.04 (`make smoke-lab`). Type de machine choisi par libvirt : `pc-q35-6.2` (Ubuntu 22.04), `pc-q35-noble` (Ubuntu 24.04), `pc-q35-10.0` (Debian 13), `pc-q35-10.2` (Ubuntu 26.04), `pc-q35-11.1` (Fedora, Arch). Les VM existantes gardent le leur.

### Documentation

- Code de conduite (`CODE_OF_CONDUCT.md`, en anglais, et `CODE_OF_CONDUCT.fr.md`), signalements à contact@virtum.dev, et modèle de pull request bilingue reprenant les vérifications de CONTRIBUTING.
- Le guide de contribution par défaut est en anglais (`CONTRIBUTING.md`), comme le README ; la version française passe dans `CONTRIBUTING.fr.md`.
- En-tête du README (anglais et français) : bannière aux couleurs de Virtum, en clair et en sombre selon le thème de GitHub, liens vers le site, la documentation et le téléchargement, et badges (version, CI, licence, plateforme).

## [1.4.1] - 2026-11-26

### Corrections

- **Fedora, Arch et systèmes sans la commande `which`** : les `ports:` échouaient (« socat est requis ») alors que socat était installé, et `virtum plan` pouvait signaler à tort socat, cloud-localds ou ufw manquants. Virtum cherche désormais les commandes dans le `PATH` lui-même.
- **virtiofsd sur Arch** (`/usr/lib/virtiofsd`) : il est trouvé, et les dossiers partagés fonctionnent.
- **SELinux en mode enforcing** (Fedora, RHEL) : il empêche QEMU de se connecter au virtiofsd lancé par Virtum. Les dossiers partagés sont désormais refusés tout de suite, avec un message clair, au lieu d'un échec « Permission denied » au démarrage de la VM ; `virtum doctor` le signale.
- Messages d'aide : le chemin des scripts de préparation de l'hôte (`setup-var-lib.sh`, `setup-apparmor-virtiofs.sh`) est celui du paquet `.deb` (`/usr/share/virtum/`) ou du dossier de l'archive, et non plus un chemin de la machine de compilation.

### Documentation

- Le README par défaut du dépôt est désormais en anglais (`README.md`) ; la version française passe dans `README.fr.md`, à un clic depuis l'en-tête. Le paquet `.deb` et l'archive `.tar.gz` contiennent les deux.

### Plateformes

- **VM imbriquée** : validé avec Virtum 1.4.0 dans une VM Debian 13 (6 vCPU, 8 Go, CPU `host-passthrough`) sur un hôte Ubuntu 24.04 (Ryzen 5 3550H, `kvm_amd nested=1`) : paquet `.deb`, `virtum doctor` (15/15), VM seule, lab d'exemple avec ports et provision, instantané de lab, dossiers partagés, `make smoke-lab`. Création d'une VM environ 40 % plus lente que sur l'hôte nu. Si la VM est sur le réseau `default` de l'hôte (`192.168.122.0/24`), déplacer le réseau `default` de la VM sur un autre sous-réseau (voir README). Réseau bridge non testé dans ce montage. Hyperviseur testé : KVM/libvirt (Proxmox, VMware, Hyper-V non testés). SECURITY.md : recommandations pour un serveur commun avec une VM par personne.
- **Fedora 45** (archive `.tar.gz`, SELinux en mode enforcing) et **Arch Linux** (archive, système à jour au 25/11/2026) : validés avec Virtum 1.4.1, chacun dans une VM (6 vCPU, 8 Go, virtualisation imbriquée) sur un hôte Ubuntu 24.04. `virtum doctor` (15/15), VM seule, lab d'exemple avec ports et provision, instantané de lab, `make smoke-lab`, sans la commande `which`. Dossiers partagés : fonctionnent sur Arch ; indisponibles sur Fedora avec SELinux en mode enforcing. Paquets à installer : voir README (`setup-host.sh` ne gère que Debian et Ubuntu). Avec Virtum 1.4.0, les `ports:` échouent sur ces deux systèmes sans `which`, et les dossiers partagés sur Arch.

## [1.4.0] - 2026-11-24

### Ajouts

- **Virtum en français ou en anglais.** Tous les messages (progression, erreurs et leurs pistes de résolution, `virtum doctor`, `virtum plan`, questions de confirmation) et l'aide (`--help`) existent dans les deux langues.
  - Sans réglage, Virtum suit la langue du système : français si la locale est française (`LC_ALL`, `LC_MESSAGES`, `LANG`), anglais sinon.
  - `virtum config set language en|fr` enregistre un choix dans `~/.config/virtum/config.yml` ; `virtum config get language` affiche la langue active et son origine ; `virtum config unset language` revient à la langue du système.
  - `VIRTUM_LANG=en` ou `fr` force la langue d'une seule commande.
- Questions de confirmation : `[o/N]` en français (`o` ou `y` acceptés), `[y/N]` en anglais.

### Changements

- **Sur un système qui n'est pas en français, Virtum s'affiche désormais en anglais.** Sur un système en français, la sortie ne change pas, à deux détails près : le préfixe d'erreur devient « erreur : » et les confirmations « [o/N] ».
- Les formats lus par des programmes ne changent pas : en-têtes de `virtum ps` et `virtum snapshot ls`, inventaire Ansible, codes de sortie.
- Limite : les erreurs de syntaxe de la ligne de commande produites par clap (« unexpected argument ») restent en anglais.

## [1.3.0] - 2026-11-23

### Ajouts

- **Image Debian 13** (`debian-13`), la version stable de Debian. Elle devient l'OS par défaut de `virtum run`, et le README, l'exemple et la documentation utilisent désormais `debian-13` et `ubuntu-26.04`. `debian-12` et `ubuntu-24.04` restent acceptées : aucun Virtumfile existant n'est cassé.
- **Debian 13 comme hôte**, testé de bout en bout, dossiers partagés compris (`virtiofsd` et socat 1.8 y sont empaquetés).

### Corrections

- **VM Debian 13 qui redémarraient en boucle** : leur GRUB plante quand la VM n'a aucune carte graphique, et libvirt n'en ajoute pas d'office. Les VM reçoivent une carte VGA sans affichage.
- **Images Debian 12 et Ubuntu 24.04 introuvables** : Virtum les téléchargeait depuis une adresse « dernière version », qui change à chaque nouvelle image publiée, alors que leur empreinte attendue est fixe. Depuis les images publiées en novembre, le téléchargement était refusé (« Checksum invalide ») pour tout nouvel utilisateur. Les images sont maintenant épinglées sur une version datée (Debian 12 du 17/11/2026, Ubuntu 24.04 du 17/10/2026), dans un fichier qui porte la date.
- **Les VM existantes gardent leur image** : une VM qui redémarre, ou dont le disque est agrandi, utilise l'image de base de son disque, et non l'image actuelle de son OS. Rien n'est re-téléchargé ni remplacé.
- **Libvirt système toujours utilisé** : Virtum appelle `virsh -c qemu:///system`. Jusqu'ici, il comptait sur `LIBVIRT_DEFAULT_URI`, que seul Ubuntu pose, et seulement dans un shell de connexion : sur Debian, ou depuis cron ou `ssh hôte virtum …`, virsh visait le libvirt de session.
- **Ports sur Debian 12 et Ubuntu 22.04** : avec socat antérieur à 1.8 (sans `ACCEPT-FD`), les `ports:` échouaient. socat ouvre alors le port lui-même (voir SECURITY.md, Limites).
- **Dossiers partagés sans virtiofsd compatible** : refus immédiat avec un message clair, au lieu d'une attente puis d'une erreur de socket. `virtum doctor` signale virtiofsd comme optionnel : son absence ne bloque plus le diagnostic.
- Commandes proposées par `virtum doctor` pour le réseau `default` : `virsh -c qemu:///system …`.

### Plateformes

Testé de bout en bout comme hôte sur Ubuntu 24.04, Debian 13 et Debian 12 (paquet `.deb`, `virtum doctor`, VM, lab avec ports et provision ; dossiers partagés sur Ubuntu 24.04 et Debian 13). Sur Debian, démarrer une fois le réseau `default` (voir README). KVM est indispensable : un VPS classique n'en donne généralement pas.

## [1.2.0] - 2026-11-22

### Sécurité

- **Clé d'hôte SSH épinglée dès la création** : Virtum génère la clé d'hôte de chaque nouvelle VM, la lui remet par cloud-init et l'inscrit dans son `known_hosts` avant le premier démarrage. La première connexion n'accepte plus une clé inconnue : une machine qui répondrait à la place de la VM (autre VM du lab, machine du LAN en bridge) est refusée. Les VM créées par une version antérieure gardent leur clé enregistrée au premier contact.
- **Sortie des VM filtrée** : les messages d'erreur venus d'une VM ou d'un outil externe sont affichés sans caractères de contrôle. Une VM ne peut plus changer le titre du terminal, effacer l'écran ou écrire dans le presse-papiers via une séquence d'échappement.
- Dépendance `url` 2.5.9 (RUSTSEC-2026-0592).

### Changements

- Le site du projet est https://virtum.dev : lien dans `Cargo.toml` et champ `Homepage` du paquet Debian.
- Modèles d'issues (bug, idée) en français et en anglais ; les failles sont renvoyées vers le signalement privé.

### Mise à jour

Rien à faire pour les labs existants : ils continuent de fonctionner. Pour qu'une VM existante profite de la clé d'hôte épinglée dès la création, recréez-la (`virtum destroy` puis `virtum run`, ou `virtum down --destroy` puis `virtum up`).

## [1.1.0] - 2026-11-20

### Ajouts

- **Paquet Debian** `virtum_<version>_amd64.deb` dans chaque release, avec sa propre empreinte dans `SHA256SUMS` et son attestation de provenance. `apt` installe libvirt, QEMU, qemu-utils, cloud-image-utils, openssh-client et socat ; `virtiofsd` et `bubblewrap` (dossiers partagés) sont recommandés. Les scripts de préparation de l'hôte sont installés dans `/usr/share/virtum/`.
- README et guide de contribution en anglais.

### Changements

- Binaire de release sans symboles de débogage : environ 8 Mo.

### Plateformes

Paquet installé et vérifié sur Ubuntu 24.04. Sur Ubuntu 22.04 et Debian 12, ses dépendances se résolvent, mais `virtiofsd` n'y existe pas en paquet séparé : les dossiers partagés n'y sont pas pris en charge.

## [1.0.0] - 2026-11-17

Première version publiée. Virtum lance des VM KVM locales et des labs multi-VM décrits dans un `Virtumfile`, sur libvirt (`qemu:///system`).

### Fonctions

- VM seules : `run`, `ps`, `shell`, `stop`, `start`, `destroy`, `pull`, `doctor`. Images Debian 12, Ubuntu 24.04 et Ubuntu 26.04, téléchargées et vérifiées par empreinte.
- Labs : `up`, `down`, `plan`, `apply [--prune]`, création en parallèle, réseau isolé par lab, `subnet:` et `ip:` déclarables.
- Réseau : ports locaux (`ports:`), exposition au LAN confirmée (`bind: lan`, `open` / `close`), carte bridge (macvtap) et labs hybrides.
- Dossiers partagés hôte ↔ VM (virtiofs), **en lecture seule par défaut** (`rw` explicite).
- Ansible intégré : `groups:`, `virtum inventory`, section `ansible:` jouée par `up`, `virtum provision`.
- Instantanés de VM ou de lab (`snapshot`), `ssh_port`, redémarrage au boot de l'hôte (`restart:`).

### Sécurité

Modèle de menace, garanties G1 à G7 et limites : [`SECURITY.md`](./SECURITY.md). Quatre audits de sécurité ont été menés avant cette version ; tous les constats confirmés sont corrigés.

- Partages en lecture seule imposée côté hôte ; un partage `rw` ne peut contenir ni le Virtumfile, ni le playbook, ni le fichier `requirements`, et les partages ne s'imbriquent pas.
- Ansible tourne sur une copie privée du dossier du playbook, sans les partages inscriptibles.
- Clé d'hôte SSH épinglée par VM (`HostKeyAlias`).
- Ressources libvirt marquées : Virtum ne touche pas aux domaines et réseaux d'un autre Virtum.
- Fichiers d'état écrits sans suivre de lien symbolique.
- Dépendances contrôlées en CI (`cargo audit`, `cargo deny`), aucune crate non maintenue ; binaire de release accompagné de `SHA256SUMS` et d'une attestation de provenance GitHub.

### Plateformes

Linux x86_64 avec KVM, libvirt, virtiofsd et bubblewrap. Testé sur Ubuntu 24.04 ; le binaire demande glibc 2.34 ou plus récente (Debian 12, Ubuntu 22.04 et suivantes, non encore validés de bout en bout).

### Licence

Apache-2.0.
