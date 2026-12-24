//! Provisionnement Ansible d'un lab depuis l'hôte (`ansible:`, `virtum provision`, v0.8).

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{self, VirtumPaths};
use crate::inventory;
use crate::ssh::{self, SshSessionOpts};
use crate::tr;
use crate::virtumfile::{self, Virtumfile};

/// État du provisionnement d'un lab (`ansible-<lab>.json`, à côté de `firewall-<lab>.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnsibleState {
    /// Date du dernier provisionnement réussi.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisioned_at: Option<String>,
    /// `success` ou `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<String>,
    #[serde(default)]
    pub playbook: String,
    /// Empreinte du fichier requirements lors de la dernière installation réussie.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirements_sha256: Option<String>,
    /// Instantané pris après provisionnement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
}

impl AnsibleState {
    pub fn succeeded(&self) -> bool {
        self.last_run.as_deref() == Some("success")
    }
}

pub fn state_path(paths: &VirtumPaths, lab_name: &str) -> PathBuf {
    paths.root.join(format!("ansible-{lab_name}.json"))
}

/// Inventaire utilisé par le dernier provisionnement (réécrit à chaque exécution,
/// réutilisable à la main : `ansible -i <ce fichier> …`).
pub fn inventory_path(paths: &VirtumPaths, lab_name: &str) -> PathBuf {
    paths.root.join(format!("ansible-{lab_name}.inventory.ini"))
}

pub fn load_state(paths: &VirtumPaths, lab_name: &str) -> Result<Option<AnsibleState>> {
    let path = state_path(paths, lab_name);
    let Some(text) = crate::fsutil::read_owned(&path)? else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_str(&text).with_context(|| {
        tr!(
            fr: "État Ansible illisible : {}",
            en: "Unreadable Ansible state: {}",
            path.display()
        )
    })?))
}

pub fn save_state(paths: &VirtumPaths, lab_name: &str, state: &AnsibleState) -> Result<()> {
    let text = serde_json::to_string_pretty(state)?;
    inventory::write_atomic(&state_path(paths, lab_name), &format!("{text}\n"))
}

/// Supprime l'état et l'inventaire du lab (`virtum down --destroy`). Idempotent.
pub fn remove_state(paths: &VirtumPaths, lab_name: &str) {
    let _ = std::fs::remove_file(state_path(paths, lab_name));
    let _ = std::fs::remove_file(inventory_path(paths, lab_name));
    remove_workspace(paths, lab_name);
}

/// Raison de jouer le playbook à la fin de `up`, `None` s'il ne faut pas le rejouer.
pub fn provision_reason(
    previous: Option<&AnsibleState>,
    created_machines: bool,
) -> Option<&'static str> {
    match previous {
        None => {
            return Some(crate::tr_static!(fr: "lab non provisionné", en: "lab not provisioned"))
        }
        Some(state) if !state.succeeded() => {
            return Some(crate::tr_static!(
                fr: "dernier provisionnement en échec",
                en: "last provisioning failed"
            ))
        }
        Some(_) => {}
    }
    if created_machines {
        Some(crate::tr_static!(fr: "machines ajoutées", en: "machines added"))
    } else {
        None
    }
}

/// Programme présent dans le PATH.
pub fn command_in_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| {
            let candidate = dir.join(program);
            candidate.is_file()
                && std::fs::metadata(&candidate)
                    .map(|m| {
                        use std::os::unix::fs::PermissionsExt;
                        m.permissions().mode() & 0o111 != 0
                    })
                    .unwrap_or(false)
        })
    })
}

/// Outils Ansible requis par la section `ansible:` (erreur claire sinon).
pub fn require_tools(spec: &virtumfile::AnsibleSpec) -> Result<()> {
    if !command_in_path("ansible-playbook") {
        bail!(tr!(
            fr: "`ansible-playbook` est introuvable : installez Ansible \
             (`{}`) ou retirez la section `ansible:` du Virtumfile.",
            en: "`ansible-playbook` not found: install Ansible \
             (`{}`) or remove the `ansible:` section \
             from the Virtumfile.",
            crate::host_packages::install_command(crate::host_packages::ANSIBLE)
        ));
    }
    if spec.requirements.is_some() && !command_in_path("ansible-galaxy") {
        bail!(tr!(
            fr: "`ansible-galaxy` est introuvable alors que `ansible.requirements` est déclaré.",
            en: "`ansible-galaxy` not found although `ansible.requirements` is declared."
        ));
    }
    Ok(())
}

/// Ce que contient un fichier requirements : `(collections, rôles)`.
pub fn requirements_kinds(content: &str) -> (bool, bool) {
    match serde_saphyr::from_str::<serde_json::Value>(content) {
        Ok(serde_json::Value::Object(map)) => {
            let has = |key: &str| {
                map.get(key)
                    .and_then(|v| v.as_array())
                    .is_some_and(|s| !s.is_empty())
            };
            (has("collections"), has("roles"))
        }
        // Ancien format : liste de rôles à la racine.
        Ok(serde_json::Value::Array(seq)) => (false, !seq.is_empty()),
        _ => (false, false),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Résultat d'une exécution du playbook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Success,
    /// Code de sortie d'`ansible-playbook` (130 après Ctrl-C).
    Failed(i32),
}

/// Toutes les machines du Virtumfile tournent et répondent en SSH ; écrit l'inventaire.
async fn prepare_inventory(
    lab: &Virtumfile,
    paths: &VirtumPaths,
    insecure_ssh: bool,
) -> Result<PathBuf> {
    let (inv, warnings) = inventory::lab_inventory(lab, paths, insecure_ssh).await?;
    if !warnings.is_empty() {
        for w in &warnings {
            eprintln!("  ✗ {w}");
        }
        bail!(tr!(
            fr: "Toutes les machines du lab doivent tourner avant le provisionnement Ansible.",
            en: "All machines of the lab must be running before Ansible provisioning."
        ));
    }
    let private_key = ssh::private_key_path(&paths.keys);
    let mut unreachable = Vec::new();
    for host in &inv.hosts {
        let var = |k: &str| {
            host.vars
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        let opts = SshSessionOpts::new(&paths.instances.join(var("virtum_vm_id")), insecure_ssh);
        let port = var("ansible_port")
            .parse()
            .unwrap_or(virtumfile::DEFAULT_SSH_PORT);
        if !ssh::ssh_auth_probe(
            &private_key,
            &var("ansible_user"),
            &var("ansible_host"),
            port,
            &opts,
        ) {
            unreachable.push(format!("{} ({}:{port})", host.name, var("ansible_host")));
        }
    }
    if !unreachable.is_empty() {
        bail!(tr!(
            fr: "Machine(s) injoignable(s) en SSH : {}. Vérifiez avec `virtum shell`.",
            en: "Machine(s) unreachable over SSH: {}. Check with `virtum shell`.",
            unreachable.join(", ")
        ));
    }
    let path = inventory_path(paths, &lab.name);
    inventory::write_atomic(&path, &inventory::render_ini(&inv))?;
    Ok(path)
}

/// Lance un programme (ansible-playbook, ansible-galaxy). stdin est hérité (invites
/// `vars_prompt`, mot de passe `become`) ; stdout et stderr passent par Virtum, qui les
/// recopie au terminal sans caractère de contrôle (G7) : une sortie de module écrite par
/// l'invité (avertissements, exceptions) ne peut pas piloter le terminal. Ctrl-C : le
/// signal atteint aussi l'enfant (même groupe de processus) ; on attend sa fin pour
/// enregistrer l'échec.
async fn run_inherited(mut cmd: tokio::process::Command) -> Result<i32> {
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if wants_ansible_colors(std::io::stdout().is_terminal(), |k| std::env::var_os(k)) {
        cmd.env("ANSIBLE_FORCE_COLOR", "1");
    }
    let mut child = cmd.spawn().context(tr!(
        fr: "Impossible de lancer la commande",
        en: "Cannot run the command"
    ))?;
    let out = child
        .stdout
        .take()
        .map(|r| tokio::spawn(relay_sanitized(r, false)));
    let err = child
        .stderr
        .take()
        .map(|r| tokio::spawn(relay_sanitized(r, true)));
    let status = loop {
        tokio::select! {
            status = child.wait() => break status?,
            _ = tokio::signal::ctrl_c() => {
                eprintln!(
                    "{}",
                    tr!(
                        fr: "\nInterruption : attente de la fin d'Ansible…",
                        en: "\nInterrupted: waiting for Ansible to finish…"
                    )
                );
            }
        }
    };
    for task in [out, err].into_iter().flatten() {
        let _ = task.await;
    }
    Ok(status.code().unwrap_or(130))
}

/// Ansible ne colore que si sa sortie est un terminal, or elle passe par Virtum : les
/// couleurs sont demandées quand celle de Virtum en est un, sauf choix de l'utilisateur
/// (`NO_COLOR`, `ANSIBLE_NOCOLOR`, `ANSIBLE_FORCE_COLOR`) ou terminal sans couleur.
fn wants_ansible_colors(
    stdout_is_terminal: bool,
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> bool {
    stdout_is_terminal
        && var("TERM").is_some_and(|t| !t.is_empty() && t != "dumb")
        && ["NO_COLOR", "ANSIBLE_NOCOLOR", "ANSIBLE_FORCE_COLOR"]
            .iter()
            .all(|k| var(k).is_none())
}

/// Recopie un flux vers stdout ou stderr par morceaux (une invite sans saut de ligne
/// s'affiche tout de suite), neutralisé par
/// [`crate::output::sanitize_terminal_keep_colors`].
async fn relay_sanitized(mut reader: impl tokio::io::AsyncRead + Unpin, to_stderr: bool) {
    use std::io::Write;
    use tokio::io::AsyncReadExt;
    let mut pending = Vec::new();
    let mut buf = vec![0u8; 8192];
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let text = sanitize_stream_chunk(&mut pending, &buf[..n]);
        write_stream(to_stderr, text.as_bytes());
    }
    if !pending.is_empty() {
        let text = crate::output::sanitize_terminal(&String::from_utf8_lossy(&pending));
        write_stream(to_stderr, text.as_bytes());
    }
    fn write_stream(to_stderr: bool, bytes: &[u8]) {
        if to_stderr {
            let mut e = std::io::stderr().lock();
            let _ = e.write_all(bytes);
            let _ = e.flush();
        } else {
            let mut o = std::io::stdout().lock();
            let _ = o.write_all(bytes);
            let _ = o.flush();
        }
    }
}

/// Neutralise un morceau de flux, couleurs de texte gardées. Un caractère UTF-8 ou une
/// séquence de couleur coupés en fin de morceau restent dans `pending` pour le suivant.
fn sanitize_stream_chunk(pending: &mut Vec<u8>, chunk: &[u8]) -> String {
    pending.extend_from_slice(chunk);
    let keep = incomplete_utf8_tail(pending).max(crate::output::incomplete_color_tail(pending));
    let split = pending.len() - keep;
    let text = String::from_utf8_lossy(&pending[..split]).into_owned();
    pending.drain(..split);
    crate::output::sanitize_terminal_keep_colors(&text)
}

/// Longueur d'une séquence UTF-8 commencée mais pas terminée à la fin de `bytes`.
fn incomplete_utf8_tail(bytes: &[u8]) -> usize {
    for k in 1..=3.min(bytes.len()) {
        let b = bytes[bytes.len() - k];
        if b & 0xC0 == 0x80 {
            continue; // octet de continuation : remonter
        }
        let needed = match b {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => return 0,
        };
        return if needed > k { k } else { 0 };
    }
    0
}

/// Chaînes d'un fichier requirements qui peuvent désigner une source, avec la clé qui les
/// porte. Les clés qui ne citent jamais de source (`version`, `type`, `scm`) sont omises,
/// ainsi que le `name` d'un rôle qui a un `src` (c'est alors le nom installé).
///
/// Un fichier illisible est refusé plutôt qu'ignoré : sinon le contrôle des partages
/// serait sauté alors qu'ansible-galaxy, plus tolérant, pourrait encore le lire.
fn requirements_strings(content: &str) -> Result<Vec<(Option<String>, String)>> {
    fn walk(v: &serde_json::Value, key: Option<&str>, out: &mut Vec<(Option<String>, String)>) {
        match v {
            serde_json::Value::String(s) => out.push((key.map(str::to_string), s.clone())),
            serde_json::Value::Array(seq) => seq.iter().for_each(|x| walk(x, key, out)),
            serde_json::Value::Object(map) => {
                let has_src = map.contains_key("src");
                for (k, x) in map {
                    let skip = matches!(k.as_str(), "version" | "type" | "scm")
                        || (k == "name" && has_src);
                    if !skip {
                        walk(x, Some(k), out);
                    }
                }
            }
            _ => {}
        }
    }
    let v: serde_json::Value = serde_saphyr::from_str(content).context(tr!(
        fr: "ansible.requirements : YAML illisible, sources locales non vérifiables",
        en: "ansible.requirements: unreadable YAML, local sources cannot be checked"
    ))?;
    let mut out = Vec::new();
    walk(&v, None, &mut out);
    Ok(out)
}

/// Façons dont ansible-galaxy, ou le git qu'il lance, peut lire une source sur le disque.
#[derive(Debug, PartialEq)]
struct LocalSource {
    /// Chemins à vérifier : la chaîne normalisée, puis sans sa partie `,version` ou
    /// `#fragment` (ansible-galaxy les retire des sources SCM).
    spellings: Vec<PathBuf>,
    /// La chaîne a la forme d'un chemin (`/`, `.`, `~`, une barre oblique, `file://`) :
    /// introuvable, elle est refusée au lieu d'être ignorée.
    explicit: bool,
}

/// Normalise une chaîne comme ansible-galaxy : préfixe `git+`/`hg+` retiré, URL `file://`
/// lue comme git la lit (partie hôte ignorée, chemin décodé), `~` développé. `None` pour
/// une source distante : URL d'un autre schéma, ou `hôte:chemin` (scp, `git@hôte:dépôt`).
fn local_source(raw: &str, home: Option<&Path>) -> Option<LocalSource> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    let s = if lower.starts_with("git+") {
        &s[4..]
    } else if lower.starts_with("hg+") {
        &s[3..]
    } else {
        s
    };
    let mut explicit = false;
    let path = if let Some(i) = s.find("://") {
        if !s[..i].eq_ignore_ascii_case("file") {
            return None;
        }
        explicit = true;
        let rest = &s[i + 3..];
        match rest.find('/') {
            Some(j) => percent_decode(&rest[j..]),
            // `file://hôte` sans chemin : rien de vérifiable, refusé comme introuvable.
            None => {
                return Some(LocalSource {
                    spellings: Vec::new(),
                    explicit,
                })
            }
        }
    } else {
        if let Some(colon) = s.find(':') {
            if !s[..colon].contains('/') {
                return None;
            }
        }
        s.to_string()
    };
    explicit |= path.starts_with('/')
        || path.starts_with('.')
        || path.starts_with('~')
        || path.contains('/');
    let mut forms = vec![path.clone()];
    for cut in [&[','][..], &['#'][..], &[',', '#'][..]] {
        if let Some(i) = path.find(cut) {
            forms.push(path[..i].to_string());
        }
    }
    let mut spellings: Vec<PathBuf> = Vec::new();
    for form in forms {
        if form.is_empty() {
            continue;
        }
        let expanded = match (form.strip_prefix("~/"), home) {
            (Some(rest), Some(home)) => home.join(rest),
            _ if form == "~" => home
                .map(Path::to_path_buf)
                .unwrap_or_else(|| form.clone().into()),
            _ => PathBuf::from(&form),
        };
        if !spellings.contains(&expanded) {
            spellings.push(expanded);
        }
    }
    Some(LocalSource {
        spellings,
        explicit,
    })
}

/// Décode les séquences `%XX` d'un chemin d'URL (les autres octets restent tels quels).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(b) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Profondeur maximale des fichiers `include:` suivis dans un requirements.
const REQUIREMENTS_INCLUDE_DEPTH: usize = 4;
/// Taille maximale d'un fichier `include:` relu.
const REQUIREMENTS_INCLUDE_MAX_BYTES: u64 = 1 << 20;

/// Refuse une source locale de `requirements` située dans un partage inscriptible, ou qui
/// en contient un (un dossier `type: dir` est copié en entier, `type: subdirs` parcouru) :
/// ansible-galaxy installerait dans `~/.ansible` du code écrit par l'invité, que
/// ansible-playbook chargerait. Chaque source est lue comme ansible-galaxy la lit
/// ([`local_source`]) et résolue depuis chacune des bases ; une source qui a la forme d'un
/// chemin mais reste introuvable est refusée (rien ne prouve qu'elle est hors des partages).
/// Les fichiers `include:` (listes de rôles) sont relus et vérifiés de la même façon.
fn ensure_requirements_sources_outside_shares(
    content: &str,
    bases: &[PathBuf],
    shares: &[(String, PathBuf)],
) -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    check_requirements_sources(content, bases, shares, home.as_deref(), 0)
}

fn check_requirements_sources(
    content: &str,
    bases: &[PathBuf],
    shares: &[(String, PathBuf)],
    home: Option<&Path>,
    depth: usize,
) -> Result<()> {
    for (key, raw) in requirements_strings(content)? {
        let Some(source) = local_source(&raw, home) else {
            continue;
        };
        let mut found: Option<PathBuf> = None;
        for spelling in &source.spellings {
            let candidates: Vec<PathBuf> = if spelling.is_absolute() {
                vec![spelling.clone()]
            } else {
                bases.iter().map(|b| b.join(spelling)).collect()
            };
            for candidate in candidates {
                let Ok(resolved) = candidate.canonicalize() else {
                    continue;
                };
                if let Some((label, share)) = shares
                    .iter()
                    .find(|(_, s)| resolved.starts_with(s) || s.starts_with(&resolved))
                {
                    bail!(tr!(
                        fr: "ansible.requirements : la source locale '{raw}' ({}) est ou contient \
                         le partage inscriptible '{label}' ({}) : ansible-galaxy installerait \
                         du code écrit par l'invité. Retirez `rw` de ce partage ou déplacez la \
                         source.",
                        en: "ansible.requirements: local source '{raw}' ({}) is or contains \
                         the writable share '{label}' ({}): ansible-galaxy would install code \
                         written by the guest. Remove `rw` from this share or move the source.",
                        resolved.display(),
                        share.display()
                    ));
                }
                found.get_or_insert(resolved);
            }
        }
        match found {
            None if source.explicit => bail!(tr!(
                fr: "ansible.requirements : source locale '{raw}' introuvable. Virtum ne peut \
                 pas vérifier qu'elle est hors des partages inscriptibles : corrigez le chemin \
                 (relatif au dossier du Virtumfile).",
                en: "ansible.requirements: local source '{raw}' not found. Virtum cannot check \
                 that it is outside the writable shares: fix the path (relative to the \
                 Virtumfile folder)."
            )),
            Some(path) if key.as_deref() == Some("include") && path.is_file() => {
                if depth >= REQUIREMENTS_INCLUDE_DEPTH {
                    bail!(tr!(
                        fr: "ansible.requirements : trop d'`include:` imbriqués ({raw}).",
                        en: "ansible.requirements: too many nested `include:` ({raw})."
                    ));
                }
                let text = read_include(&path)?;
                check_requirements_sources(&text, bases, shares, home, depth + 1)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn read_include(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| {
            f.take(REQUIREMENTS_INCLUDE_MAX_BYTES + 1)
                .read_to_end(&mut buf)
        })
        .with_context(|| tr!(fr: "Impossible de lire {}", en: "Cannot read {}", path.display()))?;
    if buf.len() as u64 > REQUIREMENTS_INCLUDE_MAX_BYTES {
        bail!(tr!(
            fr: "ansible.requirements : fichier inclus trop gros ({}).",
            en: "ansible.requirements: included file too large ({}).",
            path.display()
        ));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Installe les requirements si le fichier a changé depuis la dernière installation réussie.
async fn install_requirements(
    requirements: &Path,
    vf_dir: &Path,
    shares: &[(String, PathBuf)],
    state: &mut AnsibleState,
) -> Result<()> {
    let content = std::fs::read(requirements).with_context(
        || tr!(fr: "Impossible de lire {}", en: "Cannot read {}", requirements.display()),
    )?;
    // ansible-galaxy tourne dans le dossier du Virtumfile (hors de tout partage
    // inscriptible) : les sources relatives se lisent depuis là, et aucun ./ansible.cfg du
    // dossier courant de l'utilisateur, peut-être dans un partage, n'est chargé.
    let mut bases = vec![vf_dir.to_path_buf()];
    if let Some(dir) = requirements.parent() {
        bases.push(dir.to_path_buf());
    }
    ensure_requirements_sources_outside_shares(&String::from_utf8_lossy(&content), &bases, shares)?;
    let sha = sha256_hex(&content);
    if state.requirements_sha256.as_deref() == Some(sha.as_str()) {
        return Ok(());
    }
    let (collections, roles) = requirements_kinds(&String::from_utf8_lossy(&content));
    for (kind, wanted) in [("collection", collections), ("role", roles)] {
        if !wanted {
            continue;
        }
        eprintln!(
            "  ansible-galaxy {kind} install -r {}", // i18n-ok : commande affichée
            requirements.display()
        );
        let mut cmd = tokio::process::Command::new("ansible-galaxy");
        cmd.arg(kind)
            .arg("install")
            .arg("-r")
            .arg(requirements)
            .current_dir(vf_dir);
        let code = run_inherited(cmd).await?;
        if code != 0 {
            bail!(tr!(
                fr: "ansible-galaxy {kind} install a échoué (code {code}).",
                en: "ansible-galaxy {kind} install failed (code {code})."
            ));
        }
    }
    state.requirements_sha256 = Some(sha);
    Ok(())
}

/// Partages inscriptibles par un invité : ceux déclarés `rw` dans le Virtumfile et tous
/// ceux que servent les instances Virtum de cet état (tout lab confondu, y compris ceux
/// retirés du Virtumfile mais encore actifs). Chemins canoniques.
async fn writable_shares(
    lab: &Virtumfile,
    vf_dir: &Path,
    paths: &VirtumPaths,
) -> Result<Vec<(String, PathBuf)>> {
    let mut shares = Vec::new();
    for machine in lab.machines.keys() {
        for m in crate::mounts::resolve_machine_mounts(lab, machine, vf_dir)? {
            if !m.read_only {
                shares.push((format!("{machine}/{}", m.name), m.host_abs));
            }
        }
    }
    let metadata = crate::metadata::load_metadata(&paths.metadata).await?;
    for inst in &metadata.instances {
        let dir = crate::vm::instance_dir_for(paths, &inst.id)?;
        if !dir.is_dir() {
            continue;
        }
        for m in crate::mounts::load_mounts_state(&dir)? {
            if !m.read_only {
                let machine = inst.machine_name.as_deref().unwrap_or(&inst.id);
                shares.push((format!("{machine}/{}", m.name), m.host_abs));
            }
        }
    }
    for (_, path) in shares.iter_mut() {
        if let Ok(canonical) = path.canonicalize() {
            *path = canonical;
        }
    }
    Ok(shares)
}

/// Taille maximale de la copie privée du dossier du playbook.
const SNAPSHOT_MAX_BYTES: u64 = 1 << 30;

/// Dossier de travail Ansible du lab : copie privée du dossier du playbook, recréée à
/// chaque exécution.
pub fn workspace_path(paths: &VirtumPaths, lab_name: &str) -> PathBuf {
    paths.root.join("ansible-work").join(lab_name)
}

/// Résultat de [`snapshot_project`].
#[derive(Debug, Default)]
pub struct SnapshotReport {
    /// Chemins (relatifs au dossier copié) non copiés car dans un partage inscriptible.
    pub skipped: Vec<PathBuf>,
    pub bytes: u64,
}

/// Copie le dossier `root` (canonique) dans `dest` (à créer) pour qu'`ansible-playbook`
/// n'exécute rien qu'un invité puisse modifier :
/// - tout ce qui se trouve dans un partage inscriptible (`excluded`, canoniques) est omis,
///   y compris à travers un lien symbolique ;
/// - tout lien est suivi et son contenu copié, qu'il pointe dans `root` ou en dehors :
///   la copie ne garde aucun lien actif, et chaque entrée atteinte (liens imbriqués
///   compris) passe par la même exclusion des partages ;
/// - `.git`, les sockets, FIFO et périphériques sont ignorés.
///
/// La copie est figée : l'invité ne peut plus rien y changer pendant l'exécution.
pub fn snapshot_project(root: &Path, dest: &Path, excluded: &[PathBuf]) -> Result<SnapshotReport> {
    if excluded.iter().any(|e| root.starts_with(e)) {
        bail!(tr!(
            fr: "Le répertoire du Virtumfile ({}) est dans un partage inscriptible.",
            en: "The Virtumfile directory ({}) is in a writable share.",
            root.display()
        ));
    }
    create_private_dir(dest)?;
    let mut report = SnapshotReport::default();
    let mut ancestors = vec![root.to_path_buf()];
    copy_tree(
        root,
        dest,
        Path::new(""),
        excluded,
        &mut ancestors,
        &mut report,
    )?;
    Ok(report)
}

fn create_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .with_context(|| tr!(fr: "Impossible de créer {}", en: "Cannot create {}", path.display()))
}

fn copy_tree(
    src: &Path,
    dest: &Path,
    rel: &Path,
    excluded: &[PathBuf],
    ancestors: &mut Vec<PathBuf>,
    report: &mut SnapshotReport,
) -> Result<()> {
    let entries = std::fs::read_dir(src)
        .with_context(|| tr!(fr: "Impossible de lire {}", en: "Cannot read {}", src.display()))?;
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let path = src.join(&name);
        let rel_entry = rel.join(&name);
        let target = dest.join(&name);
        // Cible réelle : un lien ou un dossier qui mène dans un partage est écarté.
        let Ok(canonical) = path.canonicalize() else {
            continue; // lien cassé
        };
        if excluded.iter().any(|e| canonical.starts_with(e)) {
            report.skipped.push(rel_entry);
            continue;
        }
        let meta = std::fs::metadata(&canonical)?;
        if meta.is_dir() {
            if ancestors.contains(&canonical) {
                continue; // boucle de liens
            }
            create_private_dir(&target)?;
            ancestors.push(canonical.clone());
            let result = copy_tree(&canonical, &target, &rel_entry, excluded, ancestors, report);
            ancestors.pop();
            result?;
        } else if meta.is_file() {
            report.bytes += meta.len();
            if report.bytes > SNAPSHOT_MAX_BYTES {
                bail!(tr!(
                    fr: "Dossier du playbook trop volumineux pour la copie Ansible (> {} Mio). \
                     Placez le playbook dans un sous-dossier dédié (ex. ansible/).",
                    en: "Playbook folder too large for the Ansible copy (> {} MiB). \
                     Put the playbook in a dedicated subfolder (e.g. ansible/).",
                    SNAPSHOT_MAX_BYTES >> 20
                ));
            }
            std::fs::copy(&canonical, &target).with_context(|| {
                tr!(
                    fr: "Impossible de copier {} vers {}",
                    en: "Cannot copy {} to {}",
                    canonical.display(),
                    target.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Recrée le dossier de travail du lab (jamais à travers un lien symbolique).
fn reset_workspace(ws: &Path) -> Result<()> {
    match std::fs::symlink_metadata(ws) {
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => std::fs::remove_file(ws)?,
        Ok(_) => std::fs::remove_dir_all(ws).with_context(
            || tr!(fr: "Impossible de vider {}", en: "Cannot empty {}", ws.display()),
        )?,
        Err(_) => {}
    }
    if let Some(parent) = ws.parent() {
        if !parent.is_dir() {
            create_private_dir(parent)?;
        }
    }
    Ok(())
}

/// Supprime le dossier de travail du lab. Idempotent.
fn remove_workspace(paths: &VirtumPaths, lab_name: &str) {
    let ws = workspace_path(paths, lab_name);
    if std::fs::symlink_metadata(&ws).is_ok_and(|m| m.is_dir()) {
        let _ = std::fs::remove_dir_all(&ws);
    }
}

/// Joue le playbook du lab (inventaire, requirements, `ansible-playbook`) et met à jour
/// l'état. `extra_args` est transmis tel quel à `ansible-playbook`.
pub async fn run_playbook(
    lab: &Virtumfile,
    virtumfile_path: &Path,
    paths: &VirtumPaths,
    extra_args: &[String],
    insecure_ssh: bool,
) -> Result<RunOutcome> {
    let spec = lab.ansible.as_ref().context(tr!(
        fr: "Pas de section `ansible:` dans le Virtumfile.",
        en: "No `ansible:` section in the Virtumfile."
    ))?;
    require_tools(spec)?;
    let vf_dir = virtumfile::virtumfile_dir(virtumfile_path);
    let playbook = virtumfile::resolve_ansible_path(&vf_dir, "playbook", &spec.playbook)?;
    let shares = writable_shares(lab, &vf_dir, paths).await?;
    virtumfile::ensure_host_code_outside_shares(lab, &vf_dir, &shares)
        .context(tr!(fr: "Provisionnement refusé", en: "Provisioning refused"))?;

    let inventory = prepare_inventory(lab, paths, insecure_ssh).await?;

    let mut state = load_state(paths, &lab.name)?.unwrap_or_default();
    state.playbook = spec.playbook.clone();
    if let Some(ref req) = spec.requirements {
        let req = virtumfile::resolve_ansible_path(&vf_dir, "requirements", req)?;
        if let Err(err) = install_requirements(&req, &vf_dir, &shares, &mut state).await {
            state.last_run = Some("failed".into());
            save_state(paths, &lab.name, &state)?;
            return Err(err);
        }
    }

    // ansible-playbook tourne sur une copie privée du dossier du playbook, sans les
    // partages inscriptibles : rien de ce qu'il charge à côté du playbook (rôles, tâches,
    // modèles, variables, plugins) ne peut avoir été écrit par un invité. Un chemin qui
    // sort de ce dossier (`../commun`) n'existe pas dans la copie : échec, pas d'exécution.
    let ws = workspace_path(paths, &lab.name);
    reset_workspace(&ws)?;
    create_private_dir(&ws)?;
    let copy = ws.join("playbook");
    let playbook_dir = playbook
        .parent()
        .context(tr!(fr: "Playbook sans dossier parent", en: "Playbook has no parent folder"))?
        .to_path_buf();
    let excluded: Vec<PathBuf> = shares.iter().map(|(_, p)| p.clone()).collect();
    let report = snapshot_project(&playbook_dir, &copy, &excluded)?;
    if !report.skipped.is_empty() {
        let list: Vec<String> = report
            .skipped
            .iter()
            .map(|p| format!("./{}", p.display()))
            .collect();
        eprintln!(
            "{}",
            tr!(
                fr: "  Ansible : partages inscriptibles exclus de la copie du playbook : {}",
                en: "  Ansible: writable shares excluded from the playbook copy: {}",
                list.join(", ")
            )
        );
    }
    let copied_playbook = copy.join(
        playbook
            .file_name()
            .context(tr!(fr: "Playbook sans nom", en: "Playbook has no name"))?,
    );

    eprintln!(
        "{}",
        tr!(
            fr: "Ansible : {} sur le lab '{}' (inventaire {})",
            en: "Ansible: {} on lab '{}' (inventory {})",
            spec.playbook,
            lab.name,
            inventory.display()
        )
    );
    let mut cmd = tokio::process::Command::new("ansible-playbook");
    cmd.arg("-i")
        .arg(&inventory)
        .arg(&copied_playbook)
        .args(extra_args)
        // ansible.cfg placé à côté du playbook est lu ; `-i` remplace son `inventory =`.
        .current_dir(copied_playbook.parent().unwrap_or(&copy));
    let code = run_inherited(cmd).await;
    remove_workspace(paths, &lab.name);
    let code = code?;

    let outcome = if code == 0 {
        state.last_run = Some("success".into());
        state.provisioned_at = Some(crate::fsutil::now_rfc3339());
        RunOutcome::Success
    } else {
        state.last_run = Some("failed".into());
        RunOutcome::Failed(code)
    };
    save_state(paths, &lab.name, &state)?;
    Ok(outcome)
}

/// `virtum provision` : rejoue le playbook ; code de sortie d'Ansible repris.
pub fn provision(file: Option<PathBuf>, args: Vec<String>, insecure_ssh: bool) -> Result<()> {
    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .context(tr!(
            fr: "Impossible de démarrer le runtime Tokio",
            en: "Cannot start the Tokio runtime"
        ))?
        .block_on(async {
            let path = virtumfile::resolve_virtumfile_path(file)?;
            let lab = virtumfile::load(&path)?;
            let paths = config::ensure_layout().await?;
            run_playbook(&lab, &path, &paths, &args, insecure_ssh).await
        })?;
    match outcome {
        RunOutcome::Success => {
            println!(
                "{}",
                tr!(fr: "Provisionnement réussi.", en: "Provisioning succeeded.")
            );
            Ok(())
        }
        RunOutcome::Failed(code) => {
            eprintln!(
                "{}",
                tr!(
                    fr: "Provisionnement en échec (ansible-playbook, code {code}).",
                    en: "Provisioning failed (ansible-playbook, code {code})."
                )
            );
            std::process::exit(code);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Les couleurs d'Ansible passent, même coupées entre deux morceaux ; le reste non.
    #[test]
    fn ansible_colors_survive_the_relay() {
        let raw = b"\x1b[0;32mok: [web]\x1b[0m \x1b[38;5;208mx \x1b[8mcache\x1b[2J\x1b]0;t\x07";
        let expected =
            "\x1b[0;32mok: [web]\x1b[0m \x1b[38;5;208mx \\u{1b}[8mcache\\u{1b}[2J\\u{1b}]0;t\\u{7}";
        for cut in 0..raw.len() {
            let mut pending = Vec::new();
            let mut text = sanitize_stream_chunk(&mut pending, &raw[..cut]);
            text.push_str(&sanitize_stream_chunk(&mut pending, &raw[cut..]));
            assert_eq!(text, expected, "coupure à {cut}");
            assert!(pending.is_empty());
        }
    }

    #[test]
    fn colors_are_requested_only_for_a_color_terminal() {
        let env = |vars: &'static [(&str, &str)]| {
            move |k: &str| {
                vars.iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| std::ffi::OsString::from(v))
            }
        };
        assert!(wants_ansible_colors(true, env(&[("TERM", "xterm")])));
        assert!(!wants_ansible_colors(false, env(&[("TERM", "xterm")])));
        assert!(!wants_ansible_colors(true, env(&[("TERM", "dumb")])));
        assert!(!wants_ansible_colors(true, env(&[])));
        for k in ["NO_COLOR", "ANSIBLE_NOCOLOR", "ANSIBLE_FORCE_COLOR"] {
            let var = |name: &str| (name == k || name == "TERM").then(|| "1".into());
            assert!(!wants_ansible_colors(true, var), "{k}");
        }
    }

    /// Audit run-5 : la sortie d'Ansible (avertissements de module écrits par l'invité) est
    /// neutralisée avant d'atteindre le terminal, même coupée au milieu d'un caractère.
    #[test]
    fn ansible_stream_is_sanitized_across_chunks() {
        let mut pending = Vec::new();
        let raw = "[WARNING]: \x1b]0;PWNED\x07 é\n".as_bytes();
        // Coupure au milieu de « é » (2 octets).
        let cut = raw.len() - 2;
        let mut text = sanitize_stream_chunk(&mut pending, &raw[..cut]);
        assert_eq!(pending.len(), 1);
        text.push_str(&sanitize_stream_chunk(&mut pending, &raw[cut..]));
        assert!(pending.is_empty());
        assert!(!text.contains('\x1b') && !text.contains('\x07'));
        assert!(text.contains("\\u{1b}]0;PWNED\\u{7} é\n"), "{text}");
    }

    #[test]
    fn requirements_kinds_detects_collections_and_roles() {
        assert_eq!(
            requirements_kinds("---\ncollections:\n  - name: ansible.posix\n"),
            (true, false)
        );
        assert_eq!(
            requirements_kinds("roles:\n  - name: geerlingguy.docker\ncollections: []\n"),
            (false, true)
        );
        assert_eq!(
            requirements_kinds("- src: geerlingguy.docker\n"),
            (false, true)
        );
        assert_eq!(requirements_kinds("---\n"), (false, false));
    }

    #[test]
    fn state_roundtrip_and_paths() {
        let root = crate::test_env::private_temp_dir("ansible-state");
        let paths = VirtumPaths {
            root: root.clone(),
            images: root.join("images"),
            instances: root.join("instances"),
            keys: root.join("keys"),
            metadata: root.join("metadata.json"),
        };
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(load_state(&paths, "k8s").unwrap(), None);
        let state = AnsibleState {
            provisioned_at: Some("2026-11-20T10:12:00Z".into()),
            last_run: Some("success".into()),
            playbook: "pb/site.yml".into(),
            requirements_sha256: None,
            snapshot: Some("provisioned".into()),
        };
        save_state(&paths, "k8s", &state).unwrap();
        assert_eq!(load_state(&paths, "k8s").unwrap(), Some(state.clone()));
        assert!(state.succeeded());
        assert!(state_path(&paths, "k8s").ends_with("ansible-k8s.json"));
        remove_state(&paths, "k8s");
        assert_eq!(load_state(&paths, "k8s").unwrap(), None);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn provision_reason_rules() {
        let ok = AnsibleState {
            last_run: Some("success".into()),
            ..Default::default()
        };
        let failed = AnsibleState {
            last_run: Some("failed".into()),
            provisioned_at: Some("2026-11-20T10:12:00Z".into()),
            ..Default::default()
        };
        assert_eq!(provision_reason(None, false), Some("lab non provisionné"));
        assert_eq!(
            provision_reason(Some(&failed), false),
            Some("dernier provisionnement en échec")
        );
        assert_eq!(provision_reason(Some(&ok), true), Some("machines ajoutées"));
        assert_eq!(provision_reason(Some(&ok), false), None);
    }

    /// La copie privée du playbook omet tout ce qui est dans un partage inscriptible, même
    /// atteint par un lien, et fige le reste.
    #[test]
    fn snapshot_excludes_writable_shares() {
        use std::os::unix::fs::symlink;
        let d = crate::test_env::private_temp_dir("snapshot");
        let pb = d.join("pb");
        for sub in ["roles/web/tasks", "roles/shared", ".git"] {
            std::fs::create_dir_all(pb.join(sub)).unwrap();
        }
        std::fs::create_dir_all(d.join("data")).unwrap();
        std::fs::create_dir_all(d.join("outside")).unwrap();
        std::fs::write(pb.join("site.yml"), "---\n").unwrap();
        std::fs::write(pb.join("roles/web/tasks/main.yml"), "- debug: msg=ok\n").unwrap();
        std::fs::write(pb.join("roles/shared/evil.yml"), "- shell: id\n").unwrap();
        std::fs::write(pb.join(".git/config"), "").unwrap();
        std::fs::write(d.join("data/all.yml"), "x: 1\n").unwrap();
        symlink(d.join("data"), pb.join("group_vars")).unwrap();
        symlink(pb.join("roles/web"), pb.join("web_alias")).unwrap();
        symlink(d.join("outside"), pb.join("ext")).unwrap();
        symlink(&pb, pb.join("loop")).unwrap();

        let root = pb.canonicalize().unwrap();
        let excluded = vec![
            pb.join("roles/shared").canonicalize().unwrap(),
            d.join("data").canonicalize().unwrap(),
        ];
        let dest = d.join("copy");
        let report = snapshot_project(&root, &dest, &excluded).unwrap();
        let mut skipped: Vec<_> = report
            .skipped
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        skipped.sort();
        assert!(skipped.contains(&"group_vars".to_string()), "{skipped:?}");
        assert!(skipped.contains(&"roles/shared".to_string()), "{skipped:?}");
        assert!(dest.join("site.yml").is_file());
        assert!(dest.join("roles/web/tasks/main.yml").is_file());
        assert!(!dest.join("roles/shared").exists());
        assert!(!dest.join("group_vars").exists());
        assert!(!dest.join(".git").exists());
        // Liens interne et externe : contenu copié, aucun lien gardé.
        for name in ["web_alias", "ext"] {
            assert!(!std::fs::symlink_metadata(dest.join(name))
                .unwrap()
                .file_type()
                .is_symlink());
        }
        assert!(dest.join("web_alias/tasks/main.yml").is_file());
        assert!(dest.join("ext").is_dir());
        // Une modification après la copie ne l'atteint pas.
        std::fs::write(pb.join("roles/web/tasks/main.yml"), "- shell: id\n").unwrap();
        assert!(
            std::fs::read_to_string(dest.join("roles/web/tasks/main.yml"))
                .unwrap()
                .contains("debug")
        );
        // Le dossier lui-même dans un partage inscriptible : refusé.
        let err = snapshot_project(&root, &d.join("copy2"), std::slice::from_ref(&root));
        assert!(err.is_err());
        std::fs::remove_dir_all(&d).ok();
    }

    /// Audit run-5 : un lien qui sort du dossier du playbook est suivi et copié comme un
    /// lien interne ; un partage inscriptible atteint sous sa cible, directement ou par un
    /// lien imbriqué, est omis. La copie ne garde aucun lien vers l'extérieur.
    #[test]
    fn snapshot_follows_external_links_and_skips_nested_shares() {
        use std::os::unix::fs::symlink;
        let d = crate::test_env::private_temp_dir("snapshot-link")
            .canonicalize()
            .unwrap();
        for sub in [
            "ansible",
            "common/db/tasks",
            "roles/devrole/tasks",
            "data/tasks",
        ] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        std::fs::write(d.join("ansible/site.yml"), "---\n").unwrap();
        std::fs::write(d.join("common/db/tasks/main.yml"), "- debug: msg=db\n").unwrap();
        std::fs::write(d.join("data/tasks/main.yml"), "- shell: id\n").unwrap();
        // ansible/roles -> ../common ; common/web -> ../data (partage inscriptible).
        symlink("../common", d.join("ansible/roles")).unwrap();
        symlink("../data", d.join("common/web")).unwrap();
        // ansible/dev -> ../roles, dont un sous-dossier est un partage inscriptible.
        symlink("../roles", d.join("ansible/dev")).unwrap();
        let root = d.join("ansible");
        let shares = vec![d.join("data"), d.join("roles/devrole")];
        let dest = d.join("copy");
        let report = snapshot_project(&root, &dest, &shares).unwrap();
        let mut skipped: Vec<_> = report
            .skipped
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        skipped.sort();
        assert_eq!(skipped, ["dev/devrole", "roles/web"]);
        assert!(dest.join("roles/db/tasks/main.yml").is_file());
        assert!(!dest.join("roles/web").exists());
        assert!(!dest.join("dev/devrole").exists());
        for name in ["roles", "dev"] {
            assert!(!std::fs::symlink_metadata(dest.join(name))
                .unwrap()
                .file_type()
                .is_symlink());
        }
        std::fs::remove_dir_all(&d).ok();
    }

    /// Audit run-4 : une source locale de requirements dans un partage inscriptible est
    /// refusée, quelle que soit la base de résolution.
    #[test]
    fn requirements_local_source_in_share_is_refused() {
        let d = crate::test_env::private_temp_dir("req-src")
            .canonicalize()
            .unwrap();
        std::fs::create_dir_all(d.join("out/coll")).unwrap();
        let shares = vec![("web/out".to_string(), d.join("out"))];
        let req = "collections:\n  - name: ./out/coll\n    type: dir\nroles:\n  - src: file://./out/r.tar.gz\n";
        let strings: Vec<String> = requirements_strings(req)
            .unwrap()
            .into_iter()
            .map(|(_, v)| v)
            .collect();
        assert_eq!(strings, ["./out/coll", "file://./out/r.tar.gz"]);
        // Une étiquette YAML ne cache pas le chemin.
        assert_eq!(
            requirements_strings("roles:\n  - src: !local ./out/r\n").unwrap(),
            [(Some("src".to_string()), "./out/r".to_string())]
        );
        // Fichier vide : rien à vérifier. Fichier illisible : refusé.
        assert!(requirements_strings("---\n").unwrap().is_empty());
        assert!(requirements_strings("").unwrap().is_empty());
        assert!(requirements_strings("roles: [\n").is_err());
        let err =
            ensure_requirements_sources_outside_shares(req, std::slice::from_ref(&d), &shares);
        assert!(format!("{:#}", err.unwrap_err()).contains("partage"));
        // Collection Galaxy distante : aucun chemin local, accepté.
        let ok = "collections:\n  - name: community.general\n    version: '>=8'\n";
        ensure_requirements_sources_outside_shares(ok, std::slice::from_ref(&d), &shares).unwrap();
        std::fs::remove_dir_all(&d).ok();
    }

    /// Audit run-5 : chaque graphie qu'ansible-galaxy (ou git) lit comme le partage est
    /// refusée : préfixes `git+`, suffixes `,version` et `#fragment`, noms nus, URL `file://`
    /// avec hôte ou encodée, et dossiers qui contiennent le partage.
    #[test]
    fn requirements_share_spellings_are_all_refused() {
        let d = crate::test_env::private_temp_dir("req-spell")
            .canonicalize()
            .unwrap();
        std::fs::create_dir_all(d.join("data")).unwrap();
        std::fs::create_dir_all(d.join("colls/data")).unwrap();
        std::fs::create_dir_all(d.join("coll/plugins")).unwrap();
        std::fs::create_dir_all(d.join("safe")).unwrap();
        let abs = d.join("data").display().to_string();
        let shares = vec![
            ("web/data".to_string(), d.join("data")),
            ("web/colls".to_string(), d.join("colls/data")),
            ("web/plugins".to_string(), d.join("coll/plugins")),
        ];
        let bases = vec![d.clone()];
        let encoded = abs.replacen("/data", "/%64ata", 1);
        let cases = [
            format!("git+file://{abs}"),
            format!("git+{abs}"),
            format!("git+file://{abs},HEAD"),
            "data".to_string(),
            "./data,HEAD".to_string(),
            format!("{abs},HEAD"),
            format!("file://{abs},HEAD"),
            "./data#frag".to_string(),
            format!("file://localhost{abs}"),
            format!("file://{encoded}"),
            "./coll".to_string(),
            "./colls".to_string(),
            ".".to_string(),
        ];
        for case in cases {
            let req = format!("collections:\n  - name: '{case}'\n    type: dir\n");
            let err = ensure_requirements_sources_outside_shares(&req, &bases, &shares);
            assert!(err.is_err(), "accepté à tort : {case}");
        }
        // Rôle : `src` en git+ ; `name` d'un rôle qui a un `src` n'est pas une source.
        let role = format!("roles:\n  - src: 'git+file://{abs}'\n    name: myrole\n");
        assert!(ensure_requirements_sources_outside_shares(&role, &bases, &shares).is_err());
        let role_ok = "roles:\n  - src: https://example.org/r.tar.gz\n    name: data\n";
        ensure_requirements_sources_outside_shares(role_ok, &bases, &shares).unwrap();
        // Sources sûres : dossier hors partage, distantes, Galaxy.
        for ok in [
            "collections:\n  - name: ./safe\n    type: dir\n",
            "collections:\n  - name: https://github.com/x/y.git\n    type: git\n",
            "collections:\n  - name: git@github.com:x/y.git\n    type: git\n",
            "collections:\n  - name: community.general\n",
        ] {
            ensure_requirements_sources_outside_shares(ok, &bases, &shares).unwrap();
        }
        // Une source qui a la forme d'un chemin mais reste introuvable est refusée.
        let missing = "collections:\n  - name: ./absent\n    type: dir\n";
        let err = ensure_requirements_sources_outside_shares(missing, &bases, &shares);
        assert!(format!("{:#}", err.unwrap_err()).contains("introuvable"));
        std::fs::remove_dir_all(&d).ok();
    }

    /// Audit run-5 : un fichier `include:` hors partage qui cite une source du partage est
    /// relu et refusé.
    #[test]
    fn requirements_include_files_are_checked() {
        let d = crate::test_env::private_temp_dir("req-include")
            .canonicalize()
            .unwrap();
        std::fs::create_dir_all(d.join("data")).unwrap();
        std::fs::write(d.join("more.yml"), "- src: ./data/r.tar.gz\n").unwrap();
        std::fs::write(d.join("data/r.tar.gz"), b"x").unwrap();
        let shares = vec![("web/data".to_string(), d.join("data"))];
        let req = "roles:\n  - include: more.yml\n";
        let err =
            ensure_requirements_sources_outside_shares(req, std::slice::from_ref(&d), &shares);
        assert!(err.is_err());
        std::fs::write(d.join("more.yml"), "- src: https://example.org/r.tar.gz\n").unwrap();
        ensure_requirements_sources_outside_shares(req, std::slice::from_ref(&d), &shares).unwrap();
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn local_source_normalises_like_ansible_galaxy() {
        let home = Path::new("/home/u");
        let src = |s: &str| local_source(s, Some(home));
        assert_eq!(src("https://x/y.git"), None);
        assert_eq!(src("git@host:x/y.git"), None);
        assert!(!src("community.general").unwrap().explicit);
        let s = src("git+file:///a/%64ata,HEAD").unwrap();
        assert!(s.explicit);
        assert_eq!(
            s.spellings,
            [PathBuf::from("/a/data,HEAD"), PathBuf::from("/a/data")]
        );
        assert_eq!(src("~/r").unwrap().spellings, [PathBuf::from("/home/u/r")]);
        assert!(src("file://host").unwrap().spellings.is_empty());
        assert_eq!(src("  "), None);
    }

    #[test]
    fn finds_commands_in_path() {
        assert!(command_in_path("sh"));
        assert!(!command_in_path("virtum-command-qui-n-existe-pas"));
    }
}
