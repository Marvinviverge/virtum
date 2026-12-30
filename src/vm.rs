//! VM lifecycle orchestration (steps 15–20).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tokio::fs;
use tokio::time::sleep;
use uuid::Uuid;

use crate::bridge_network;
use crate::cli::{RunArgs, RunNetworkMode};
use crate::cloud_init::{write_meta_data, write_user_data};
use crate::config::{self, VirtumPaths};
use crate::disk::{format_virtual_size_label, parse_disk_size, plan_disk_size};
use crate::hypervisor::{self, IpLookup, NetworkArgs, Nic, ShareSpec, VmSpec, VmState};
use crate::images::{ensure_image, resolve_image};
use crate::lab_network;
use crate::metadata::{self, Instance, InstanceStatus};
use crate::mounts::{self, ResolvedMount};
use crate::port_forward::{self, PortForward};
use crate::ssh::{
    ensure_ssh_keypair, read_public_key, run_provision_commands, ssh_auth_probe, ssh_ports_to_try,
    SshSessionOpts,
};
use crate::tr;
use crate::virtumfile::RestartPolicy;

// v0.9 : sondages rapides, sans pause fixe sur un réseau libvirt (baux DHCP surveillés).
const IP_POLL_INTERVAL: Duration = Duration::from_millis(500);
const IP_TIMEOUT: Duration = Duration::from_secs(60);
/// Premier boot + DHCP macvtap + guest-agent : plus long que le réseau libvirt NAT.
const IP_TIMEOUT_BRIDGE: Duration = Duration::from_secs(180);
const IP_BOOT_GRACE: Duration = Duration::ZERO;
const IP_BOOT_GRACE_BRIDGE: Duration = Duration::from_secs(15);
const SSH_POLL_INTERVAL: Duration = Duration::from_millis(500);
const SSH_TIMEOUT: Duration = Duration::from_secs(120);
const SSH_TIMEOUT_GROW_ROOT: Duration = Duration::from_secs(300);
const SSH_TIMEOUT_PROVISION: Duration = Duration::from_secs(600);
const SSH_BOOT_GRACE: Duration = Duration::ZERO;
const STOP_POLL_INTERVAL: Duration = Duration::from_secs(2);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const SSH_PORT: u16 = 22;

/// Paramètres de création d'une VM (CLI `run` ou Virtumfile).
#[derive(Debug, Clone)]
pub struct VmLaunchConfig {
    pub os: String,
    pub ram: u32,
    pub cpu: u32,
    pub user: String,
    pub name: Option<String>,
    pub disk_size: Option<String>,
    pub provision: Vec<String>,
    pub lab_name: Option<String>,
    pub machine_name: Option<String>,
    pub port_forwards: Vec<PortForward>,
    pub port_bind: port_forward::PortBind,
    /// Réseau libvirt (`virtum-lab-…` pour un lab, sinon `default` via `None`).
    pub libvirt_network: Option<String>,
    /// Interface hôte macvtap (`virtum run --network bridge`).
    pub bridge_host_interface: Option<String>,
    /// Volumes virtiofs résolus (lab `virtum up` uniquement en v0.4).
    pub resolved_mounts: Vec<ResolvedMount>,
    /// Mode SSH (--insecure-ssh global).
    pub insecure_ssh: bool,
    /// Port sshd déclaré (Virtumfile `ssh_port`) ; 22 essayé en repli.
    pub ssh_port: u16,
    /// Démarrage au boot de l'hôte (Virtumfile `restart`).
    pub restart: Option<RestartPolicy>,
    /// MAC imposée à la carte principale (machine de lab neuve) ; `None` = libvirt la choisit.
    pub nic_mac: Option<String>,
    /// Virtumfile `ip:` (réservation déjà posée sur le réseau du lab).
    pub static_ip: Option<String>,
    /// Dossier (canonique) du Virtumfile d'une machine de lab : enregistré dans le dossier
    /// d'instance, même sans partage, pour qu'aucun partage inscriptible ne vienne le couvrir.
    pub project_dir: Option<PathBuf>,
}

impl VmLaunchConfig {
    pub fn from_run_args(args: &RunArgs) -> Self {
        Self {
            os: args.os.clone(),
            ram: args.ram,
            cpu: args.cpu,
            user: args.user.clone(),
            name: args.name.clone(),
            disk_size: args.disk_size.clone(),
            provision: Vec::new(),
            lab_name: None,
            machine_name: None,
            port_forwards: Vec::new(),
            port_bind: port_forward::PortBind::Local,
            libvirt_network: None,
            bridge_host_interface: None,
            resolved_mounts: Vec::new(),
            insecure_ssh: false,
            ssh_port: SSH_PORT,
            restart: None,
            nic_mac: None,
            static_ip: None,
            project_dir: None,
        }
    }

    pub fn hostname_for_vm(&self, vm_id: &str) -> String {
        if let Some(ref lab) = self.lab_name {
            if let Some(ref machine) = self.machine_name {
                return format!("{lab}-{machine}");
            }
        }
        self.name.clone().unwrap_or_else(|| vm_id.to_string())
    }
}

/// Aligne l'autostart libvirt sur `restart` (VM `running` ou arrêtée volontairement).
/// Sans `restart` déclaré, l'autostart n'est pas touché (réglage manuel `virsh autostart` respecté).
pub fn sync_autostart(instance: &Instance, running: bool) -> Result<()> {
    match instance.restart {
        Some(policy) => {
            hypervisor::current().set_autostart(&instance.id, policy.autostart(running))
        }
        None => Ok(()),
    }
}

/// `Instance.ssh_port` : absent pour 22 (metadata inchangée pour les labs existants).
pub fn stored_ssh_port(port: u16) -> Option<u16> {
    (port != SSH_PORT).then_some(port)
}

/// Id libvirt stable pour une machine de lab (`virtum up`).
pub fn lab_vm_id(lab_name: &str, machine_name: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(lab_name.as_bytes());
    hasher.update(b":");
    hasher.update(machine_name.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("vm-{}", &digest[..12])
}

pub fn run_vm(args: RunArgs) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .context(tr!(fr: "Impossible de démarrer le runtime Tokio", en: "Cannot start the Tokio runtime"))?
        .block_on(run_vm_async(args))
}

pub async fn run_vm_async(args: RunArgs) -> Result<()> {
    let paths = config::ensure_layout().await?;
    if let Some(ref name) = args.name {
        let metadata = metadata::load_metadata(&paths.metadata).await?;
        metadata::ensure_name_available(&metadata, name)?;
    }
    let keys = ensure_ssh_keypair(&paths.keys)?;
    let public_key = read_public_key(&keys.public_key)?;

    let vm_id = generate_vm_id();
    if hypervisor::current().exists(&vm_id) {
        bail!(tr!(
            fr: "Collision de nom libvirt improbable mais détectée pour '{vm_id}'. Relancez virtum run.",
            en: "Unlikely but detected libvirt name collision for '{vm_id}'. Run virtum run again."
        ));
    }

    let mut config = VmLaunchConfig::from_run_args(&args);
    config.insecure_ssh = args.insecure_ssh;
    if args.network == RunNetworkMode::Bridge {
        let iface =
            bridge_network::resolve_bridge_interface(args.bridge_interface.as_deref())
                .with_context(|| {
                    tr!(
                        fr: "Impossible d'utiliser `--network bridge`. Lancez `virtum doctor` pour diagnostiquer l'hôte.",
                        en: "Cannot use `--network bridge`. Run `virtum doctor` to diagnose the host."
                    )
                })?;
        crate::verr!(fr: "Réseau bridge (macvtap) sur l'interface hôte {iface}…", en: "Bridge network (macvtap) on host interface {iface}…");
        config.bridge_host_interface = Some(iface);
    }
    let hostname = args
        .hostname
        .clone()
        .unwrap_or_else(|| config.hostname_for_vm(&vm_id));
    let instance_dir = paths.instances.join(&vm_id);

    let mut retain_vm_on_error = false;
    let run_result = tokio::select! {
        res = launch_vm_inner(
            &config,
            &paths,
            &instance_dir,
            &vm_id,
            &hostname,
            &public_key,
            &mut retain_vm_on_error,
        ) => res,
        _ = tokio::signal::ctrl_c() => {
            if !retain_vm_on_error {
                cleanup_failed_run(&vm_id, &instance_dir).await;
            }
            bail!(tr!(
                fr: "Interrompu (Ctrl+C).{}",
                en: "Interrupted (Ctrl+C).{}",
                if retain_vm_on_error {
                    tr!(
                        fr: " La VM '{vm_id}' peut encore tourner ; utilisez `virtum destroy {vm_id}`.",
                        en: " VM '{vm_id}' may still be running; use `virtum destroy {vm_id}`."
                    )
                } else {
                    String::new()
                }
            ));
        }
    };

    if let Err(err) = run_result {
        if retain_vm_on_error {
            crate::verr!(
                fr: "Avertissement: la VM '{vm_id}' est démarrée mais l'opération a échoué.\n\
                 Utilisez `virtum destroy {vm_id}` pour libérer les ressources.",
                en: "Warning: VM '{vm_id}' is running but the operation failed.\n\
                 Use `virtum destroy {vm_id}` to free its resources."
            );
        } else {
            cleanup_failed_run(&vm_id, &instance_dir).await;
        }
        return Err(err);
    }

    Ok(())
}

pub async fn launch_vm_inner(
    config: &VmLaunchConfig,
    paths: &VirtumPaths,
    instance_dir: &Path,
    vm_id: &str,
    hostname: &str,
    public_key: &str,
    retain_vm_on_error: &mut bool,
) -> Result<()> {
    // Partages demandés mais virtiofsd inutilisable : refus net avant de créer quoi que ce soit.
    hypervisor::current().check_shares(&config.resolved_mounts)?;
    prepare_new_instance_dir(instance_dir)?;
    if let Some(dir) = &config.project_dir {
        mounts::save_project_dir(instance_dir, dir)?;
    }

    let image = resolve_image(&config.os, &paths.images)?;
    let base_image = ensure_image(&image).await?;

    let disk_path = instance_dir.join("disk.qcow2");
    let grow_root = if let Some(ref size_str) = config.disk_size {
        let size = parse_disk_size(size_str)?;
        let grow = plan_disk_size(&base_image, &size)?;
        hypervisor::current().create_disk(&base_image, &disk_path, Some(&size))?;
        grow
    } else {
        hypervisor::current().create_disk(&base_image, &disk_path, None)?;
        false
    };

    let mut resolved_mounts = config.resolved_mounts.clone();
    if !resolved_mounts.is_empty() {
        hypervisor::current().prepare_shares(instance_dir, &mut resolved_mounts)?;
    }

    // qemu-guest-agent seulement avec une carte bridge (IP introuvable par les baux DHCP).
    let install_agent = config.bridge_host_interface.is_some();
    // Clé d'hôte de la VM choisie ici et épinglée avant le premier démarrage.
    let host_key = crate::ssh::generate_guest_host_key(instance_dir)?;
    write_user_data(
        instance_dir,
        crate::cloud_init::GuestUser {
            name: &config.user,
            ids: crate::cloud_init::guest_ids_for_host(
                crate::fsutil::current_uid(),
                crate::fsutil::current_gid(),
            ),
        },
        public_key,
        grow_root,
        install_agent,
        &resolved_mounts,
        Some(&host_key),
    )?;
    crate::ssh::pin_guest_host_key(instance_dir, &host_key)?;

    let disk_size_label = if let Some(ref size_str) = config.disk_size {
        size_str.clone()
    } else {
        format_virtual_size_label(hypervisor::current().disk_size(&disk_path)?)
    };

    write_meta_data(instance_dir, vm_id, hostname)?;
    hypervisor::current().build_seed(instance_dir)?;
    let iso_path = instance_dir.join("cloud-init.iso");

    hypervisor::current().prepare_instance_storage(
        paths,
        &base_image,
        instance_dir,
        &disk_path,
        &iso_path,
        !resolved_mounts.is_empty(),
    )?;

    if !config.port_forwards.is_empty() {
        port_forward::ensure_ports_available(&config.port_forwards, config.port_bind)?;
        let metadata = metadata::load_metadata(&paths.metadata).await?;
        port_forward::ensure_ports_not_in_metadata(&metadata, Some(vm_id), &config.port_forwards)?;
    }

    let network_attach = resolve_network_attach(config)?;
    let mut spec = build_vm_spec(
        instance_dir,
        vm_id,
        config.ram,
        config.cpu,
        &disk_path,
        &iso_path,
        &network_attach,
        &resolved_mounts,
    );
    if spec.mac.is_none() {
        spec.mac = config.nic_mac.clone();
    }
    let xml_path = hypervisor::current().write_definition(instance_dir, &spec)?;

    hypervisor::current()
        .define(vm_id, &xml_path, false)
        .with_context(|| {
            tr!(
                fr: "virsh define a échoué pour {vm_id}. \
                 Vérifiez libvirt avec virtum doctor.",
                en: "virsh define failed for {vm_id}. \
                 Check libvirt with virtum doctor."
            )
        })?;

    if !resolved_mounts.is_empty() {
        hypervisor::current()
            .prepare_shares(instance_dir, &mut resolved_mounts)
            .with_context(|| {
                tr!(
                    fr: "virtiofsd n'est plus joignable avant virsh start (socket orphelin ?)",
                    en: "virtiofsd is no longer reachable before virsh start (orphaned socket?)"
                )
            })?;
    }

    let hv = hypervisor::current();
    let lease_watch = LeaseWatch::before_start(
        network_attach.libvirt_network_name(),
        hv.nic_mac(instance_dir, vm_id).as_deref(),
    );
    hv.start(vm_id).with_context(|| {
        tr!(
            fr: "virsh start a échoué pour {vm_id}.\n{}",
            en: "virsh start failed for {vm_id}.\n{}",
            hv.start_failure_hint(paths)
        )
    })?;

    let state = hv.state(vm_id)?.label().to_string();
    if state != "running" {
        bail!(tr!(
            fr: "La VM {vm_id} n'est pas en état running (état actuel: {state}).",
            en: "VM {vm_id} is not in the running state (current state: {state})."
        ));
    }

    let ip_timeout = network_attach.ip_timeout();
    crate::verr!(
        fr: "Attente de l'adresse IP ({}, max {} s)…",
        en: "Waiting for the IP address ({}, max {} s)…",
        network_attach.label(),
        ip_timeout.as_secs()
    );
    let ip = match wait_for_ip(
        vm_id,
        hostname,
        &network_attach,
        ip_timeout,
        None,
        config.static_ip.as_deref(),
        &lease_watch,
    )
    .await
    {
        Ok(ip) => ip,
        Err(err) => {
            if config.bridge_host_interface.is_some() {
                *retain_vm_on_error = true;
                crate::verr!(
                    fr: "La VM '{vm_id}' reste démarrée pour diagnostic bridge. \
                     Essayez `virsh domifaddr {vm_id}` puis `virtum destroy {vm_id}`.",
                    en: "VM '{vm_id}' stays running for bridge diagnostics. \
                     Try `virsh domifaddr {vm_id}`, then `virtum destroy {vm_id}`."
                );
            }
            return Err(err);
        }
    };
    let lan_ip = network_attach
        .lan_interface_after_ssh()
        .and_then(|iface| try_discover_ip_bridge(vm_id, iface));
    if !is_usable_ssh_ip(&ip, network_attach.prefer_non_libvirt_default()) {
        bail!(tr!(
            fr: "Adresse IP invalide pour '{vm_id}': {ip}. \
             Vérifiez `virsh domifaddr {vm_id}` et le DHCP du réseau cible.",
            en: "Invalid IP address for '{vm_id}': {ip}. \
             Check `virsh domifaddr {vm_id}` and the DHCP of the target network."
        ));
    }

    let ssh_timeout = if grow_root {
        SSH_TIMEOUT_GROW_ROOT
    } else {
        SSH_TIMEOUT
    };
    if grow_root {
        crate::verr!(
            fr: "Attente de SSH sur {ip} (cloud-init + agrandissement disque, max {} s)…",
            en: "Waiting for SSH on {ip} (cloud-init + disk growth, max {} s)…",
            ssh_timeout.as_secs()
        );
    } else {
        crate::verr!(
            fr: "Attente de SSH sur {ip} (cloud-init, max {} s)…",
            en: "Waiting for SSH on {ip} (cloud-init, max {} s)…",
            ssh_timeout.as_secs()
        );
    }
    let keys = ensure_ssh_keypair(&paths.keys)?;
    let private_key = keys.private_key.display();
    let ssh_opts = SshSessionOpts::new(instance_dir, config.insecure_ssh);
    let ssh_port = wait_for_ssh_login(
        &keys.private_key,
        &config.user,
        &ip,
        &ssh_ports_to_try(config.ssh_port),
        ssh_timeout,
        &ssh_opts,
    )
    .await
    .with_context(|| {
        let (strict, kh) = crate::ssh::ssh_option_strings(&ssh_opts);
        tr!(
            fr: "Instance : {}/{}\n\
             user-data : {}/user-data\n\
             Test manuel : ssh -i {private_key} -o IdentitiesOnly=yes -o {strict} -o {kh} \
             {user}@{ip}",
            en: "Instance: {}/{}\n\
             user-data: {}/user-data\n\
             Manual test: ssh -i {private_key} -o IdentitiesOnly=yes -o {strict} -o {kh} \
             {user}@{ip}",
            paths.root.display(),
            instance_dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
            instance_dir.display(),
            user = config.user,
        )
    })?;
    *retain_vm_on_error = true;

    // Avant la provision : sans accès à Internet, ses `apt-get` échoueraient sans dire pourquoi.
    if network_attach.libvirt_network_name().is_some() {
        crate::outbound::warn_if_blocked(&keys.private_key, &config.user, &ip, ssh_port, &ssh_opts);
    }

    if !config.provision.is_empty() {
        let mut post_boot: Vec<String> = Vec::new();
        if grow_root && install_agent {
            post_boot.push(
                "DEBIAN_FRONTEND=noninteractive apt-get update -qq && \
                 apt-get install -y -qq qemu-guest-agent && \
                 systemctl enable --now qemu-guest-agent"
                    .to_string(),
            );
        }
        post_boot.extend(config.provision.iter().cloned());
        crate::verr!(
            fr: "Provision post-SSH ({} commande(s), max {} s)…",
            en: "Post-SSH provisioning ({} command(s), max {} s)…",
            post_boot.len(),
            SSH_TIMEOUT_PROVISION.as_secs()
        );
        run_provision_commands(
            &keys.private_key,
            &config.user,
            &ip,
            ssh_port,
            &post_boot,
            SSH_TIMEOUT_PROVISION,
            &ssh_opts,
        )?;
    } else if grow_root && install_agent {
        crate::verr!(fr: "Installation qemu-guest-agent post-SSH…", en: "Installing qemu-guest-agent after SSH…");
        run_provision_commands(
            &keys.private_key,
            &config.user,
            &ip,
            ssh_port,
            &["DEBIAN_FRONTEND=noninteractive apt-get update -qq && \
               apt-get install -y -qq qemu-guest-agent && \
               systemctl enable --now qemu-guest-agent"
                .to_string()],
            SSH_TIMEOUT_PROVISION,
            &ssh_opts,
        )?;
    }

    flush_guest_writes(&keys.private_key, &config.user, &ip, ssh_port, &ssh_opts);

    let instance = Instance {
        id: vm_id.to_string(),
        name: config.name.clone(),
        os: config.os.clone(),
        status: InstanceStatus::Running,
        ip: Some(ip.clone()),
        ssh_port: stored_ssh_port(config.ssh_port),
        user: config.user.clone(),
        hostname: hostname.to_string(),
        disk_size: Some(disk_size_label),
        lab_name: config.lab_name.clone(),
        machine_name: config.machine_name.clone(),
        port_forwards: if config.port_forwards.is_empty() {
            None
        } else {
            Some(config.port_forwards.clone())
        },
        port_bind: if config.port_forwards.is_empty() {
            None
        } else {
            Some(config.port_bind)
        },
        bridge_host_interface: config.bridge_host_interface.clone(),
        lan_ip: lan_ip.clone(),
        mounts: if resolved_mounts.is_empty() {
            None
        } else {
            Some(mounts::mounts_to_instance_specs(&resolved_mounts))
        },
        restart: config.restart,
        static_ip: config.static_ip.clone(),
        created_at: crate::fsutil::now_rfc3339(),
    };
    sync_autostart(&instance, true)?;
    metadata::upsert_instance(&paths.metadata, instance).await?;

    if !config.port_forwards.is_empty() {
        hypervisor::current().start_port_forwards(
            instance_dir,
            &ip,
            &config.port_forwards,
            config.port_bind,
        )?;
    }

    if let Err(err) = hypervisor::current().refresh_definition(
        instance_dir,
        vm_id,
        NetworkArgs {
            network: config.libvirt_network.as_deref(),
            bridge_interface: config.bridge_host_interface.as_deref(),
        },
    ) {
        crate::verr!(
            fr: "Avertissement: impossible d'enregistrer la MAC dans config.xml: {err:#}",
            en: "Warning: cannot save the MAC address in config.xml: {err:#}"
        );
    }

    let shell_ref = config.name.as_deref().unwrap_or(vm_id);
    crate::vout!(fr: "VM démarrée: {vm_id}", en: "VM started: {vm_id}");
    if let Some(ref name) = config.name {
        crate::vout!("  Name:     {name}"); // i18n-ok : identique en anglais
    }
    if let Some(ref lab) = config.lab_name {
        crate::vout!("  Lab:      {lab}"); // i18n-ok : identique en anglais
    }
    crate::vout!("  OS:       {}", config.os); // i18n-ok : identique en anglais
    match &network_attach {
        NetworkAttach::MacvtapBridge { .. } => {
            crate::vout!(fr: "  Réseau:   bridge (LAN)", en: "  Network:  bridge (LAN)")
        }
        NetworkAttach::LabAndBridge { .. } => {
            crate::vout!(fr: "  Réseau:   lab + bridge (LAN)", en: "  Network:  lab + bridge (LAN)")
        }
        NetworkAttach::LibvirtNetwork { name } => {
            if config.lab_name.is_some() {
                crate::vout!(fr: "  Réseau:   {name}", en: "  Network:  {name}");
            }
        }
    }
    if let Some(ref lan) = lan_ip {
        crate::vout!("  IP (lab): {ip}"); // i18n-ok : identique en anglais
        crate::vout!("  IP (LAN): {lan}"); // i18n-ok : identique en anglais
    } else {
        crate::vout!("  IP:       {ip}"); // i18n-ok : identique en anglais
    }
    port_forward::print_forward_lines(&config.port_forwards, config.port_bind);
    crate::vout!("  SSH:      virtum shell {shell_ref}"); // i18n-ok : identique en anglais
    Ok(())
}

/// Contexte de découverte d'IP selon le type de NIC.
#[derive(Debug, Clone)]
enum NetworkAttach {
    LibvirtNetwork {
        name: String,
    },
    MacvtapBridge {
        host_interface: String,
    },
    /// NIC lab (SSH) + macvtap LAN (`virtum ps` affiche les deux IP).
    LabAndBridge {
        lab_network: String,
        host_interface: String,
    },
}

impl NetworkAttach {
    fn label(&self) -> String {
        match self {
            Self::LibvirtNetwork { name } => format!("libvirt {name}"),
            Self::MacvtapBridge { host_interface } => {
                tr!(fr: "bridge macvtap sur {host_interface} (LAN)", en: "bridge macvtap on {host_interface} (LAN)")
            }
            Self::LabAndBridge {
                lab_network,
                host_interface,
            } => tr!(
                fr: "lab {lab_network} + bridge macvtap sur {host_interface} (LAN)",
                en: "lab {lab_network} + bridge macvtap on {host_interface} (LAN)"
            ),
        }
    }

    fn prefer_non_libvirt_default(&self) -> bool {
        matches!(self, Self::MacvtapBridge { .. })
    }

    /// Où le moteur cherche l'adresse de la VM (réseau virtuel en priorité).
    fn ip_lookup(&self) -> IpLookup<'_> {
        match self {
            Self::LibvirtNetwork { name } => IpLookup::Network { name },
            Self::LabAndBridge { lab_network, .. } => IpLookup::Network { name: lab_network },
            Self::MacvtapBridge { host_interface } => IpLookup::Bridge { host_interface },
        }
    }

    fn libvirt_network_name(&self) -> Option<&str> {
        match self {
            Self::LibvirtNetwork { name } => Some(name.as_str()),
            Self::LabAndBridge { lab_network, .. } => Some(lab_network.as_str()),
            Self::MacvtapBridge { .. } => None,
        }
    }

    fn ip_timeout(&self) -> Duration {
        match self {
            Self::MacvtapBridge { .. } => IP_TIMEOUT_BRIDGE,
            Self::LabAndBridge { .. } => Duration::from_secs(120),
            Self::LibvirtNetwork { .. } => IP_TIMEOUT,
        }
    }

    fn ip_boot_grace(&self) -> Duration {
        match self {
            Self::MacvtapBridge { .. } => IP_BOOT_GRACE_BRIDGE,
            Self::LabAndBridge { .. } => IP_BOOT_GRACE,
            Self::LibvirtNetwork { .. } => IP_BOOT_GRACE,
        }
    }

    /// Interface hôte de la carte LAN, dont l'adresse se cherche une fois SSH joignable.
    fn lan_interface_after_ssh(&self) -> Option<&str> {
        match self {
            Self::LabAndBridge { host_interface, .. } => Some(host_interface),
            Self::LibvirtNetwork { .. } | Self::MacvtapBridge { .. } => None,
        }
    }
}

fn resolve_network_attach(config: &VmLaunchConfig) -> Result<NetworkAttach> {
    if let (Some(lab_net), Some(iface)) = (
        config.libvirt_network.as_ref(),
        config.bridge_host_interface.as_ref(),
    ) {
        return Ok(NetworkAttach::LabAndBridge {
            lab_network: lab_net.clone(),
            host_interface: iface.clone(),
        });
    }
    if let Some(iface) = &config.bridge_host_interface {
        return Ok(NetworkAttach::MacvtapBridge {
            host_interface: iface.clone(),
        });
    }
    let name = config
        .libvirt_network
        .clone()
        .unwrap_or_else(|| hypervisor::current().default_network().to_string());
    Ok(NetworkAttach::LibvirtNetwork { name })
}

#[allow(clippy::too_many_arguments)]
fn build_vm_spec(
    instance_dir: &Path,
    vm_id: &str,
    ram_mb: u32,
    vcpus: u32,
    disk_path: &Path,
    iso_path: &Path,
    attach: &NetworkAttach,
    resolved_mounts: &[ResolvedMount],
) -> VmSpec {
    let nics = match attach {
        NetworkAttach::LibvirtNetwork { name } => vec![Nic::Network { name: name.clone() }],
        NetworkAttach::MacvtapBridge { host_interface } => vec![Nic::Bridge {
            host_interface: host_interface.clone(),
        }],
        NetworkAttach::LabAndBridge {
            lab_network,
            host_interface,
        } => vec![
            Nic::Network {
                name: lab_network.clone(),
            },
            Nic::Bridge {
                host_interface: host_interface.clone(),
            },
        ],
    };
    let shares = resolved_mounts
        .iter()
        .map(|m| ShareSpec {
            tag: m.name.clone(),
            socket: m.socket_path.clone(),
        })
        .collect();
    VmSpec {
        vm_id: vm_id.to_string(),
        ram_mb,
        vcpus,
        disk: disk_path.to_path_buf(),
        seed: iso_path.to_path_buf(),
        nics,
        mac: hypervisor::current().nic_mac(instance_dir, vm_id),
        shares,
    }
}

/// Baux DHCP déjà connus pour la carte de la VM **avant** son démarrage.
///
/// Une VM recréée avec la même MAC (MAC stables des labs) peut avoir d'anciens baux
/// encore valides ; juste après un redémarrage, libvirt affiche aussi l'ancien bail tant
/// que l'invité n'a pas redemandé d'adresse. Seul un bail nouveau ou renouvelé (adresse
/// ou échéance différente) désigne l'adresse de ce démarrage.
pub(crate) struct LeaseWatch {
    network: Option<String>,
    mac: Option<String>,
    known: Vec<lab_network::DhcpLease>,
}

impl LeaseWatch {
    /// À appeler juste avant `virsh start`.
    pub(crate) fn before_start(network: Option<&str>, mac: Option<&str>) -> Self {
        let mac = mac.map(str::to_lowercase);
        let known = match (network, mac.as_deref()) {
            (Some(net), Some(mac)) => hypervisor::current()
                .leases(net)
                .into_iter()
                .filter(|l| l.mac == mac)
                .collect(),
            _ => Vec::new(),
        };
        Self {
            network: network.map(str::to_string),
            mac,
            known,
        }
    }

    /// Adresse du bail le plus récent obtenu depuis le démarrage, s'il existe.
    fn fresh_ip(&self) -> Option<String> {
        let (net, mac) = (self.network.as_deref()?, self.mac.as_deref()?);
        fresh_lease_ip(&hypervisor::current().leases(net), mac, &self.known)
    }

    fn watches(&self) -> bool {
        self.network.is_some() && self.mac.is_some()
    }
}

/// Bail de `mac` absent de `known` (nouveau ou renouvelé), le plus récent d'abord.
fn fresh_lease_ip(
    leases: &[lab_network::DhcpLease],
    mac: &str,
    known: &[lab_network::DhcpLease],
) -> Option<String> {
    leases
        .iter()
        .filter(|l| l.mac.eq_ignore_ascii_case(mac) && !known.contains(l))
        .max_by(|a, b| a.expiry.cmp(&b.expiry))
        .map(|l| l.ip.clone())
}

/// Contexte pour réutiliser une IP connue au redémarrage (metadata).
struct ResumeIpHint<'a> {
    known_ip: &'a str,
    private_key: &'a Path,
    user: &'a str,
    ssh_ports: &'a [u16],
    ssh_opts: &'a SshSessionOpts,
}

async fn wait_for_ip(
    vm_id: &str,
    hostname: &str,
    attach: &NetworkAttach,
    timeout: Duration,
    resume_hint: Option<ResumeIpHint<'_>>,
    expected_ip: Option<&str>,
    leases: &LeaseWatch,
) -> Result<String> {
    let started = Instant::now();
    // `ip:` déclarée : juste après un redémarrage, libvirt montre encore l'ancien bail de
    // la MAC tant que l'invité n'a pas redemandé d'adresse. On attend l'adresse déclarée ;
    // une autre adresse n'est retenue qu'au bout du délai (ancien bail d'une autre MAC).
    let mut other_ip: Option<String> = None;
    let grace = if resume_hint.is_some() {
        attach.ip_boot_grace().min(Duration::from_secs(2))
    } else {
        attach.ip_boot_grace()
    };
    sleep(grace).await;

    loop {
        if let Some(ip) = try_discover_ip(vm_id, hostname, attach, leases)? {
            match expected_ip {
                Some(expected) if ip != expected => other_ip = Some(ip),
                _ => return Ok(ip),
            }
        }

        if let Some(hint) = resume_hint.as_ref() {
            // Adresse connue différente de l'adresse déclarée : pas de réutilisation.
            if expected_ip.is_none_or(|e| e == hint.known_ip)
                && is_usable_ssh_ip(hint.known_ip, attach.prefer_non_libvirt_default())
                && hint.ssh_ports.iter().any(|&port| {
                    ssh_auth_probe(
                        hint.private_key,
                        hint.user,
                        hint.known_ip,
                        port,
                        hint.ssh_opts,
                    )
                })
            {
                crate::verr!(
                    fr: "IP réutilisée (metadata / SSH) : {}",
                    en: "Reusing IP (metadata / SSH): {}",
                    hint.known_ip
                );
                return Ok(hint.known_ip.to_string());
            }
        }

        if started.elapsed() >= timeout {
            break;
        }
        sleep(IP_POLL_INTERVAL).await;
    }

    if let (Some(ip), Some(expected)) = (other_ip, expected_ip) {
        crate::verr!(
            fr: "Avertissement: {vm_id} a obtenu {ip} au lieu de l'adresse déclarée {expected}.",
            en: "Warning: {vm_id} got {ip} instead of the declared address {expected}."
        );
        return Ok(ip);
    }

    let dhcp_hint = hypervisor::current().ip_troubleshooting(vm_id, attach.ip_lookup());

    bail!(tr!(
        fr: "Aucune adresse IP trouvée pour '{vm_id}' après {} secondes.\n\
         Suggestions:\n\
         - Exécutez `virtum doctor`\n\
         {dhcp_hint}\
         - Relancez avec `--bridge-interface` si le partage n'utilise pas l'interface détectée",
        en: "No IP address found for '{vm_id}' after {} seconds.\n\
         Suggestions:\n\
         - Run `virtum doctor`\n\
         {dhcp_hint}\
         - Run again with `--bridge-interface` if tethering does not use the detected interface",
        timeout.as_secs()
    ));
}

fn try_discover_ip(
    vm_id: &str,
    hostname: &str,
    attach: &NetworkAttach,
    leases: &LeaseWatch,
) -> Result<Option<String>> {
    if let NetworkAttach::MacvtapBridge { host_interface } = attach {
        return Ok(try_discover_ip_bridge(vm_id, host_interface));
    }

    let prefer_lan = false;

    // MAC connue sur un réseau virtuel : seuls les baux obtenus depuis ce démarrage font
    // foi (les sources du moteur renverraient aussi les anciens), agent en secours.
    if leases.watches() {
        if let Some(ip) = leases
            .fresh_ip()
            .filter(|ip| is_usable_ssh_ip(ip, prefer_lan))
        {
            return Ok(Some(ip));
        }
        return Ok(hypervisor::current()
            .guest_agent_ip(vm_id)
            .filter(|ip| is_usable_ssh_ip(ip, prefer_lan)));
    }

    // Pas de recherche par hostname : réutiliser `--name disk-test` reprendrait
    // une lease DHCP périmée et ferait attendre SSH sur la mauvaise IP.
    let _ = hostname;

    Ok(hypervisor::current()
        .ip_candidates(vm_id, attach.ip_lookup())
        .find(|ip| is_usable_ssh_ip(ip, prefer_lan)))
}

/// Adresse sur le réseau local d'une carte macvtap.
fn try_discover_ip_bridge(vm_id: &str, host_interface: &str) -> Option<String> {
    hypervisor::current()
        .ip_candidates(vm_id, IpLookup::Bridge { host_interface })
        .find(|ip| is_usable_ssh_ip(ip, true))
}

/// IP du réseau libvirt `default` (NAT 192.168.122.0/24).
const LIBVIRT_DEFAULT_SUBNET: &str = "192.168.122.";

fn is_usable_ssh_ip(ip: &str, bridge_lan: bool) -> bool {
    if ip.parse::<std::net::Ipv4Addr>().is_err() {
        return false;
    }
    if ip.starts_with("127.")
        || ip == metadata::LEGACY_SLIRP_GUEST_IPV4
        || ip == "0.0.0.0"
        || ip.starts_with("169.254.")
    {
        return false;
    }
    if bridge_lan && ip.starts_with(LIBVIRT_DEFAULT_SUBNET) {
        return false;
    }
    true
}

/// `2222` ou `2222, repli 22`.
fn format_ssh_ports(ports: &[u16]) -> String {
    match ports {
        [first, rest @ ..] if !rest.is_empty() => {
            let rest: Vec<String> = rest.iter().map(u16::to_string).collect();
            tr!(fr: "{first}, repli {}", en: "{first}, fallback {}", rest.join(", "))
        }
        _ => ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// Écrit sur le disque de la VM ce que son premier démarrage vient de produire.
///
/// cloud-init écrit au premier démarrage la configuration de la VM, réseau compris ; ces
/// écritures restent quelques secondes en mémoire dans l'invité. Une coupure brutale juste
/// après la création (coupure de courant, `virsh destroy`, arrêt de WSL) les perdait : la VM
/// redémarrait ensuite sans réseau, à chaque fois (« Aucune adresse IP trouvée »). `sync`
/// les écrit avant que la VM soit annoncée prête. Un échec n'arrête pas la création.
fn flush_guest_writes(
    private_key: &Path,
    user: &str,
    ip: &str,
    ssh_port: u16,
    ssh_opts: &SshSessionOpts,
) {
    if let Err(err) = crate::ssh::ssh_run_command(private_key, user, ip, ssh_port, "sync", ssh_opts)
    {
        crate::verr!(
            fr: "Avertissement : `sync` impossible dans la VM ({err:#}). Une coupure brutale \
                 dans les secondes qui viennent pourrait lui faire perdre sa configuration.",
            en: "Warning: `sync` failed in the VM ({err:#}). An abrupt power-off in the next \
                 few seconds could make it lose its configuration."
        );
    }
}

/// Attend une connexion SSH par clé sur l'un des `ports` (dans l'ordre) ; renvoie le port qui a répondu.
pub async fn wait_for_ssh_login(
    private_key: &Path,
    user: &str,
    host: &str,
    ports: &[u16],
    timeout: Duration,
    opts: &SshSessionOpts,
) -> Result<u16> {
    let started = Instant::now();
    let mut last_progress = Instant::now();
    sleep(SSH_BOOT_GRACE).await;

    loop {
        if let Some(&port) = ports
            .iter()
            .find(|&&port| ssh_auth_probe(private_key, user, host, port, opts))
        {
            return Ok(port);
        }

        if last_progress.elapsed() >= Duration::from_secs(30) {
            crate::verr!(
                fr: "  … cloud-init / SSH pas encore prêt ({:.0} s / {} s)",
                en: "  … cloud-init / SSH not ready yet ({:.0} s / {} s)",
                started.elapsed().as_secs_f64(),
                timeout.as_secs()
            );
            last_progress = Instant::now();
        }

        if started.elapsed() >= timeout {
            break;
        }
        sleep(SSH_POLL_INTERVAL).await;
    }

    bail!(tr!(
        fr: "Connexion SSH refusée pour {user}@{host} (port {}) après {} secondes \
         (sshd pas encore joignable ; cloud-init ou growpart peut être en cours, \
         ou `ssh_port` du Virtumfile ne correspond pas au port de sshd).",
        en: "SSH connection refused for {user}@{host} (port {}) after {} seconds \
         (sshd not reachable yet; cloud-init or growpart may still be running, \
         or the Virtumfile `ssh_port` does not match the sshd port).",
        format_ssh_ports(ports),
        timeout.as_secs()
    ));
}

/// Dossier d'une nouvelle instance : créé ici, ou déjà présent mais réel, à l'utilisateur
/// et sans aucun des fichiers que la création va écrire. Un dossier planté d'avance par
/// un autre compte (nom déterministe) redirigerait sinon qemu-img et cloud-localds, qui
/// suivent les liens symboliques, avant le contrôle de propriétaire du stockage.
/// Image de base dont dépend le disque d'une VM existante (lue dans l'en-tête qcow2).
///
/// Les images sont nommées par date : quand Virtum passe à une image plus récente, les VM
/// déjà créées gardent l'ancienne. Celle-ci ne doit jamais être remplacée par une autre
/// (le disque en copie sur écriture deviendrait incohérent).
pub(crate) fn existing_base_image(disk_path: &Path) -> Result<PathBuf> {
    let Some(base) = hypervisor::current().disk_base(disk_path)? else {
        bail!(tr!(
            fr: "{} n'a pas d'image de base : disque inattendu pour une VM Virtum.",
            en: "{} has no base image: unexpected disk for a Virtum VM.",
            disk_path.display()
        ));
    };
    match std::fs::symlink_metadata(&base) {
        Ok(meta) if meta.is_file() => Ok(base),
        Ok(_) => bail!(tr!(
            fr: "L'image de base {} n'est pas un fichier régulier : refusée.",
            en: "Base image {} is not a regular file: refused.",
            base.display()
        )),
        Err(_) => bail!(tr!(
            fr: "Image de base introuvable : {} (disque {}). Restaurez ce fichier ; ne le \
             re-téléchargez pas avec `virtum pull` (une autre image rendrait le disque \
             incohérent). Sinon : virtum destroy puis recréez la VM.",
            en: "Base image not found: {} (disk {}). Restore this file; do not \
             download it again with `virtum pull` (another image would make the disk \
             inconsistent). Otherwise: virtum destroy, then recreate the VM.",
            base.display(),
            disk_path.display()
        )),
    }
}

fn prepare_new_instance_dir(instance_dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    if let Some(parent) = instance_dir.parent() {
        std::fs::create_dir_all(parent).with_context(
            || tr!(fr: "Impossible de créer {}", en: "Cannot create {}", parent.display()),
        )?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(instance_dir) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(
            || tr!(fr: "Impossible de créer {}", en: "Cannot create {}", instance_dir.display()),
        ),
    }
    let meta = std::fs::symlink_metadata(instance_dir)?;
    if !meta.is_dir() || meta.uid() != crate::fsutil::current_uid() {
        bail!(tr!(
            fr: "{} existe déjà et n'est pas un dossier de l'utilisateur courant : refus de l'utiliser.",
            en: "{} already exists and is not a directory owned by the current user: refusing to use it.",
            instance_dir.display()
        ));
    }
    for leaf in [
        "disk.qcow2",
        "cloud-init.iso",
        "user-data",
        "meta-data",
        "known_hosts",
    ] {
        if std::fs::symlink_metadata(instance_dir.join(leaf)).is_ok() {
            bail!(tr!(
                fr: "{} contient déjà {leaf} : refus de créer l'instance par-dessus.",
                en: "{} already contains {leaf}: refusing to create the instance over it.",
                instance_dir.display()
            ));
        }
    }
    Ok(())
}

pub fn start_vm(reference: &str) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .context(tr!(fr: "Impossible de démarrer le runtime Tokio", en: "Cannot start the Tokio runtime"))?
        .block_on(start_vm_async(reference))
}

pub async fn start_vm_async(reference: &str) -> Result<()> {
    let paths = config::ensure_layout().await?;
    let mut instance = require_instance(&paths, reference).await?;
    let vm_id = instance.id.clone();
    // Avant toute écriture (config.xml, virtiofsd) : le domaine de ce nom peut être celui
    // d'un autre Virtum, que define_or_replace_domain détruirait.
    hypervisor::current().ensure_ours(&vm_id, &instance_dir_for(&paths, &vm_id)?)?;

    match instance.status {
        InstanceStatus::Destroyed => {
            bail!(tr!(
                fr: "L'instance '{vm_id}' est supprimée. Lancez `virtum run` pour créer une nouvelle VM.",
                en: "Instance '{vm_id}' is destroyed. Run `virtum run` to create a new VM."
            ));
        }
        InstanceStatus::Creating => {
            bail!(tr!(
                fr: "L'instance '{vm_id}' est encore en cours de création. \
                 Attendez la fin de `virtum run` ou nettoyez avec `virtum destroy {vm_id}`.",
                en: "Instance '{vm_id}' is still being created. \
                 Wait for `virtum run` to finish or clean up with `virtum destroy {vm_id}`."
            ));
        }
        InstanceStatus::Running => {
            if hypervisor::current().exists(&vm_id) {
                let state = hypervisor::current().state(&vm_id)?;
                if state == VmState::Running {
                    bail!(tr!(
                        fr: "La VM '{vm_id}' est déjà démarrée (IP: {}). Utilisez `virtum shell {vm_id}`.",
                        en: "VM '{vm_id}' is already running (IP: {}). Use `virtum shell {vm_id}`.",
                        instance.ip.as_deref().unwrap_or("-")
                    ));
                }
            }
        }
        InstanceStatus::Stopped => {}
    }

    let instance_dir = paths.instances.join(&vm_id);
    if !instance_dir.is_dir() {
        bail!(tr!(
            fr: "Répertoire instance introuvable: {}. \
             La VM a peut-être été supprimée manuellement ; utilisez `virtum destroy {vm_id}` puis `virtum run`.",
            en: "Instance directory not found: {}. \
             The VM may have been deleted manually; use `virtum destroy {vm_id}`, then `virtum run`.",
            instance_dir.display()
        ));
    }

    let disk_path = instance_dir.join("disk.qcow2");
    let iso_path = instance_dir.join("cloud-init.iso");
    let (libvirt_network, bridge_iface) =
        resolve_instance_network_for_refresh(&instance_dir, &instance)?;
    let mut mount_state = mounts::load_mounts_state(&instance_dir)?;
    if mount_state.is_empty() {
        if instance.mounts.as_ref().is_some_and(|m| !m.is_empty()) {
            crate::verr!(
                fr: "Avertissement: metadata contient des mounts mais mounts-state.json est absent. \
                 Les partages virtiofs peuvent être incomplets.",
                en: "Warning: metadata lists mounts but mounts-state.json is missing. \
                 The virtiofs shares may be incomplete."
            );
        }
    } else if let Err(err) = hypervisor::current().prepare_shares(&instance_dir, &mut mount_state) {
        crate::verr!(fr: "Avertissement: virtiofsd : {err:#}", en: "Warning: virtiofsd: {err:#}");
    }
    let definition = hypervisor::current().refresh_definition(
        &instance_dir,
        &vm_id,
        NetworkArgs {
            network: libvirt_network.as_deref(),
            bridge_interface: bridge_iface.as_deref(),
        },
    )?;
    let xml_path = definition.path;
    if let Some(ref mac) = definition.mac {
        crate::verr!(fr: "  Interface MAC conservée : {mac}", en: "  Interface MAC kept: {mac}");
    }
    for path in [&disk_path, &iso_path, &xml_path] {
        if !path.is_file() {
            bail!(tr!(
                fr: "Fichier manquant pour redémarrer '{vm_id}': {}. \
                 Utilisez `virtum destroy {vm_id}` puis `virtum run`.",
                en: "Missing file to restart '{vm_id}': {}. \
                 Use `virtum destroy {vm_id}`, then `virtum run`.",
                path.display()
            ));
        }
    }

    // L'image de base réelle du disque, et non l'image actuelle de l'OS : une VM créée avec
    // une image plus ancienne continue d'utiliser la sienne (rien n'est re-téléchargé).
    let base_image = existing_base_image(&disk_path)?;

    hypervisor::current().prepare_instance_storage(
        &paths,
        &base_image,
        &instance_dir,
        &disk_path,
        &iso_path,
        false,
    )?;

    hypervisor::current()
        .define(&vm_id, &xml_path, true)
        .with_context(|| {
            tr!(
                fr: "virsh define a échoué pour {vm_id}. \
                 Vérifiez {} et virtum doctor.",
                en: "virsh define failed for {vm_id}. \
                 Check {} and virtum doctor.",
                xml_path.display()
            )
        })?;

    let network_attach =
        network_attach_from_resume(libvirt_network.as_deref(), bridge_iface.as_deref())?;
    let hv = hypervisor::current();
    let lease_watch = LeaseWatch::before_start(
        network_attach.libvirt_network_name(),
        hv.nic_mac(&instance_dir, &vm_id).as_deref(),
    );
    hv.start(&vm_id).with_context(|| {
        tr!(
            fr: "virsh start a échoué pour {vm_id}.\n{}",
            en: "virsh start failed for {vm_id}.\n{}",
            hv.start_failure_hint(&paths)
        )
    })?;

    let state = hv.state(&vm_id)?.label().to_string();
    if state != "running" {
        bail!(tr!(
            fr: "La VM {vm_id} n'est pas en état running (état actuel: {state}).",
            en: "VM {vm_id} is not in the running state (current state: {state})."
        ));
    }

    let keys = ensure_ssh_keypair(&paths.keys)?;
    let ssh_ports = ssh_ports_to_try(instance.ssh_port.unwrap_or(SSH_PORT));
    let ssh_opts = SshSessionOpts::new(&instance_dir, false);
    let resume_hint = instance.ip.as_deref().and_then(|known_ip| {
        if is_usable_ssh_ip(known_ip, network_attach.prefer_non_libvirt_default()) {
            Some(ResumeIpHint {
                known_ip,
                private_key: &keys.private_key,
                user: &instance.user,
                ssh_ports: &ssh_ports,
                ssh_opts: &ssh_opts,
            })
        } else {
            None
        }
    });
    if resume_hint.is_some() {
        crate::verr!(
            fr: "Attente de l'adresse IP ({}, max {} s, réutilisation metadata si joignable)…",
            en: "Waiting for the IP address ({}, max {} s, reusing metadata if reachable)…",
            network_attach.label(),
            IP_TIMEOUT.as_secs()
        );
    } else {
        crate::verr!(
            fr: "Attente de l'adresse IP ({}, max {} s)…",
            en: "Waiting for the IP address ({}, max {} s)…",
            network_attach.label(),
            IP_TIMEOUT.as_secs()
        );
    }
    let ip_timeout = network_attach.ip_timeout();
    let ip = wait_for_ip(
        &vm_id,
        &instance.hostname,
        &network_attach,
        ip_timeout,
        resume_hint,
        instance.static_ip.as_deref(),
        &lease_watch,
    )
    .await?;
    if !is_usable_ssh_ip(&ip, network_attach.prefer_non_libvirt_default()) {
        bail!(tr!(
            fr: "Adresse IP invalide pour '{vm_id}': {ip}. \
             Vérifiez `virsh domifaddr {vm_id}`.",
            en: "Invalid IP address for '{vm_id}': {ip}. \
             Check `virsh domifaddr {vm_id}`."
        ));
    }

    crate::verr!(
        fr: "Attente de SSH sur {ip} (port {}, max {} s)…",
        en: "Waiting for SSH on {ip} (port {}, max {} s)…",
        format_ssh_ports(&ssh_ports),
        SSH_TIMEOUT.as_secs()
    );
    let ssh_port = wait_for_ssh_login(
        &keys.private_key,
        &instance.user,
        &ip,
        &ssh_ports,
        SSH_TIMEOUT,
        &ssh_opts,
    )
    .await?;
    if network_attach.libvirt_network_name().is_some() {
        crate::outbound::warn_if_blocked(
            &keys.private_key,
            &instance.user,
            &ip,
            ssh_port,
            &ssh_opts,
        );
    }

    let lan_ip = network_attach
        .lan_interface_after_ssh()
        .and_then(|iface| try_discover_ip_bridge(&vm_id, iface));

    // cloud-init ne monte les partages qu'au premier démarrage : on les remonte ici.
    if !mount_state.is_empty() {
        crate::verr!(
            fr: "Montage virtiofs dans la VM ({} volume(s))…",
            en: "Mounting virtiofs in the VM ({} volume(s))…",
            mount_state.len()
        );
        if let Err(err) = crate::ssh::run_ssh_mount_steps(
            &keys.private_key,
            &instance.user,
            &ip,
            crate::ssh::reachable_ssh_port(&ip, instance.ssh_port.unwrap_or(SSH_PORT)),
            &mount_state,
            &ssh_opts,
        ) {
            crate::verr!(
                fr: "Avertissement: montage des partages dans la VM : {err:#}",
                en: "Warning: mounting the shares in the VM: {err:#}"
            );
        }
    }

    let shell_ref = instance.name.clone().unwrap_or_else(|| vm_id.clone());
    let forwards_snapshot = instance.port_forwards.clone();
    let port_bind = instance.port_bind.unwrap_or(port_forward::PortBind::Local);
    instance.status = InstanceStatus::Running;
    instance.ip = Some(ip.clone());
    instance.lan_ip = lan_ip.clone();
    sync_autostart(&instance, true)?;
    metadata::upsert_instance(&paths.metadata, instance).await?;

    if let Some(ref forwards) = forwards_snapshot {
        let metadata = metadata::load_metadata(&paths.metadata).await?;
        port_forward::ensure_ports_not_in_metadata(&metadata, Some(&vm_id), forwards)?;
        hypervisor::current().start_port_forwards(&instance_dir, &ip, forwards, port_bind)?;
    }

    // Aucune panne ne survit à un démarrage ; un arrêt brutal (`chaos crash`) est levé ici.
    crate::chaos::forget_quietly(&paths.metadata, &instance_dir);
    crate::vout!(fr: "VM démarrée: {vm_id}", en: "VM started: {vm_id}");
    if let Some(ref lan) = lan_ip {
        crate::vout!("  IP (lab): {ip}"); // i18n-ok : identique en anglais
        crate::vout!("  IP (LAN): {lan}"); // i18n-ok : identique en anglais
    } else {
        crate::vout!("  IP:       {ip}"); // i18n-ok : identique en anglais
    }
    if let Some(ref forwards) = forwards_snapshot {
        port_forward::print_forward_lines(forwards, port_bind);
    }
    crate::vout!("  SSH:      virtum shell {shell_ref}"); // i18n-ok : identique en anglais
    Ok(())
}

fn resolve_instance_network_for_refresh(
    instance_dir: &Path,
    instance: &Instance,
) -> Result<(Option<String>, Option<String>)> {
    if let Some((lab_net, bridge)) = hypervisor::current().stored_networks(instance_dir)? {
        if lab_net.is_some() || bridge.is_some() {
            return Ok((lab_net, bridge));
        }
    }
    let bridge = instance.bridge_host_interface.clone();
    let lab_net = if bridge.is_none() || instance.lan_ip.is_some() {
        match instance.lab_name.as_deref() {
            Some(lab) => lab_network::lab_network_name(lab).ok(),
            None => Some(hypervisor::current().default_network().to_string()),
        }
    } else {
        None
    };
    Ok((lab_net, bridge))
}

fn network_attach_from_resume(
    libvirt_network: Option<&str>,
    bridge_iface: Option<&str>,
) -> Result<NetworkAttach> {
    if let (Some(lab), Some(iface)) = (libvirt_network, bridge_iface) {
        return Ok(NetworkAttach::LabAndBridge {
            lab_network: lab.to_string(),
            host_interface: iface.to_string(),
        });
    }
    if let Some(iface) = bridge_iface {
        return Ok(NetworkAttach::MacvtapBridge {
            host_interface: iface.to_string(),
        });
    }
    let name = libvirt_network
        .map(|s| s.to_string())
        .unwrap_or_else(|| hypervisor::current().default_network().to_string());
    Ok(NetworkAttach::LibvirtNetwork { name })
}

pub fn stop_vm(reference: &str) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .context(tr!(fr: "Impossible de démarrer le runtime Tokio", en: "Cannot start the Tokio runtime"))?
        .block_on(stop_vm_async(reference))
}

pub async fn stop_vm_async(reference: &str) -> Result<()> {
    let paths = config::ensure_layout().await?;
    let mut instance = require_instance(&paths, reference).await?;
    let vm_id = instance.id.clone();
    let hv = hypervisor::current();
    hv.ensure_ours(&vm_id, &instance_dir_for(&paths, &vm_id)?)?;
    let label = instance.name.clone().unwrap_or_else(|| vm_id.clone());
    crate::chaos::before_stop(
        &paths.metadata,
        &instance_dir_for(&paths, &vm_id)?,
        &vm_id,
        &label,
    );

    if hv.exists(&vm_id) {
        hv.shutdown(&vm_id).with_context(|| tr!(fr: "virsh shutdown a échoué pour {vm_id}", en: "virsh shutdown failed for {vm_id}"))?;
        if !wait_for_domain_inactive(&vm_id, STOP_TIMEOUT).await {
            crate::verr!(
                fr: "La VM '{vm_id}' ne s'est pas arrêtée en {} s ; arrêt forcé (virsh destroy).",
                en: "VM '{vm_id}' did not stop within {} s; forcing it off (virsh destroy).",
                STOP_TIMEOUT.as_secs()
            );
            hv.kill(&vm_id)
                .with_context(|| tr!(fr: "virsh destroy a échoué pour {vm_id}", en: "virsh destroy failed for {vm_id}"))?;
        }
    } else {
        crate::verr!(
            fr: "Avertissement: le domaine libvirt '{vm_id}' est introuvable ; \
             mise à jour du statut metadata uniquement.",
            en: "Warning: libvirt domain '{vm_id}' not found; \
             updating the metadata status only."
        );
    }

    let instance_dir = paths.instances.join(&vm_id);
    hypervisor::current().stop_port_forwards(&instance_dir);

    instance.status = InstanceStatus::Stopped;
    if hv.exists(&vm_id) {
        sync_autostart(&instance, false)?;
    }
    metadata::upsert_instance(&paths.metadata, instance).await?;

    crate::vout!(fr: "VM arrêtée: {vm_id}", en: "VM stopped: {vm_id}");
    Ok(())
}

/// Arrêt immédiat (`virsh destroy`) : pour `snapshot restore`, où l'état courant est abandonné.
pub async fn kill_vm_async(reference: &str) -> Result<()> {
    let paths = config::ensure_layout().await?;
    let mut instance = require_instance(&paths, reference).await?;
    let vm_id = instance.id.clone();
    let hv = hypervisor::current();
    hv.ensure_ours(&vm_id, &instance_dir_for(&paths, &vm_id)?)?;

    hv.kill(&vm_id).with_context(
        || tr!(fr: "virsh destroy a échoué pour {vm_id}", en: "virsh destroy failed for {vm_id}"),
    )?;
    let label = instance.name.clone().unwrap_or_else(|| vm_id.clone());
    crate::chaos::forget(&paths.metadata, &instance_dir_for(&paths, &vm_id)?, &label);
    hypervisor::current().stop_port_forwards(&paths.instances.join(&vm_id));

    instance.status = InstanceStatus::Stopped;
    if hv.exists(&vm_id) {
        sync_autostart(&instance, false)?;
    }
    metadata::upsert_instance(&paths.metadata, instance).await?;

    crate::vout!(fr: "VM arrêtée (forcé): {vm_id}", en: "VM stopped (forced): {vm_id}");
    Ok(())
}

pub fn destroy_vm(reference: &str, purge_mounts: bool) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .context(tr!(fr: "Impossible de démarrer le runtime Tokio", en: "Cannot start the Tokio runtime"))?
        .block_on(destroy_vm_async(reference, purge_mounts))
}

pub async fn destroy_vm_async(reference: &str, purge_mounts: bool) -> Result<()> {
    let paths = config::ensure_layout().await?;
    let (vm_id, orphan) = resolve_destroy_target(&paths, reference).await?;
    let instance_dir = instance_dir_for(&paths, &vm_id)?;

    if orphan {
        crate::verr!(
            fr: "Domaine Virtum orphelin (libvirt sans entrée metadata.json) : {vm_id}",
            en: "Orphaned Virtum domain (libvirt without a metadata.json entry): {vm_id}"
        );
    }

    hypervisor::current().stop_port_forwards(&instance_dir);

    // Réservation `ip:` du lab : sinon l'adresse resterait bloquée pour cette MAC.
    // Lue avant l'undefine (la MAC vient de config.xml ou du domaine).
    let hv = hypervisor::current();
    let lab_reservation = {
        let metadata = metadata::load_metadata(&paths.metadata).await?;
        metadata::find_instance(&metadata, &vm_id)
            .and_then(|inst| inst.lab_name.clone())
            .and_then(|lab| lab_network::lab_network_name(&lab).ok())
            .zip(hv.nic_mac(&instance_dir, &vm_id))
    };

    if hv.exists(&vm_id) {
        if hv.state(&vm_id)?.is_active() {
            hv.kill(&vm_id)
                .with_context(|| tr!(fr: "virsh destroy a échoué pour {vm_id}", en: "virsh destroy failed for {vm_id}"))?;
        }
        hv.remove(&vm_id).with_context(|| tr!(fr: "virsh undefine a échoué pour {vm_id}", en: "virsh undefine failed for {vm_id}"))?;
    } else {
        crate::verr!(
            fr: "Avertissement: le domaine libvirt '{vm_id}' est déjà absent.",
            en: "Warning: libvirt domain '{vm_id}' is already gone."
        );
    }

    // Racine autorisée = répertoire du Virtumfile enregistré à la création (pas déduite
    // des chemins eux-mêmes) ; calculée avant de supprimer quoi que ce soit.
    let purge_plan = if purge_mounts && instance_dir.is_dir() {
        Some(mounts::purge_targets_from_instance(&instance_dir)?)
    } else {
        None
    };

    if let Some((net, mac)) = lab_reservation {
        match hv.release_ips(&net, &mac) {
            Ok(0) => {}
            Ok(_) => {
                crate::verr!(fr: "Réservation DHCP retirée du réseau {net}.", en: "DHCP reservation removed from network {net}.")
            }
            Err(err) => crate::verr!(
                fr: "Avertissement: réservation DHCP non retirée ({err:#}).",
                en: "Warning: DHCP reservation not removed ({err:#})."
            ),
        }
    }

    if instance_dir.exists() {
        crate::chaos::forget(&paths.metadata, &instance_dir, reference);
        hypervisor::current().teardown_shares(&instance_dir);
        fs::remove_dir_all(&instance_dir)
            .await
            .with_context(|| tr!(fr: "Impossible de supprimer {}", en: "Cannot delete {}", instance_dir.display()))?;
    }

    if let Some((purge_dirs, root)) = purge_plan {
        let n = mounts::purge_host_mount_dirs(&purge_dirs, &root)?;
        if n == 0 {
            crate::verr!(
                fr: "Avertissement: --purge n'a supprimé aucun dossier (déjà absents).",
                en: "Warning: --purge deleted no directory (already gone)."
            );
        }
    }

    let metadata = metadata::load_metadata(&paths.metadata).await?;
    if metadata::find_instance(&metadata, &vm_id).is_some() {
        metadata::remove_instance(&paths.metadata, &vm_id).await?;
    }

    crate::vout!(fr: "VM supprimée: {vm_id}", en: "VM destroyed: {vm_id}");
    Ok(())
}

/// Résout la cible de `destroy` : metadata (id ou name) ou domaine libvirt orphelin `vm-…`.
async fn resolve_destroy_target(paths: &VirtumPaths, reference: &str) -> Result<(String, bool)> {
    let reference = reference.trim();
    let metadata = metadata::load_metadata(&paths.metadata).await?;

    if let Ok(instance) = metadata::resolve_instance_ref(&metadata, reference) {
        // Instance connue, mais le domaine de ce nom peut être celui d'un autre Virtum.
        let id = instance.id.clone();
        hypervisor::current().ensure_ours(&id, &instance_dir_for(paths, &id)?)?;
        return Ok((id, false));
    }

    let hv = hypervisor::current();
    if is_virtum_vm_id(reference) && hv.exists(reference) {
        // Domaine absent de notre metadata : il peut être celui d'un autre Virtum.
        let instance_dir = paths.instances.join(reference);
        if !hv.is_ours(reference, &instance_dir) {
            match hv.foreign_owner(reference) {
                Some(id) => bail!(tr!(
                    fr: "Le domaine {reference} appartient à un autre Virtum ({id}) : refus de le supprimer.",
                    en: "Domain {reference} belongs to another Virtum ({id}): refusing to delete it."
                )),
                None => bail!(tr!(
                    fr: "Le domaine {reference} n'a pas de marqueur Virtum et n'utilise pas le disque \
                     de cet état : refus. S'il est bien à vous, supprimez-le avec \
                     `virsh destroy {reference}` puis `virsh undefine {reference}`.",
                    en: "Domain {reference} has no Virtum marker and does not use the disk \
                     of this state: refused. If it is really yours, delete it with \
                     `virsh destroy {reference}`, then `virsh undefine {reference}`."
                )),
            }
        }
        return Ok((reference.to_string(), true));
    }

    if is_virtum_vm_id(reference) {
        let instance_dir = paths.instances.join(reference);
        if instance_dir.is_dir() {
            return Ok((reference.to_string(), true));
        }
    }

    bail!(tr!(
        fr: "Instance '{reference}' introuvable. Utilisez `virtum ps -a` pour lister les VM (id ou name), \
         `virtum destroy vm-…` si un déploiement a échoué à mi-chemin, ou relancez `virtum up` \
         (les répertoires orphelins sont nettoyés automatiquement).",
        en: "Instance '{reference}' not found. Use `virtum ps -a` to list the VMs (id or name), \
         `virtum destroy vm-…` if a deployment failed halfway, or run `virtum up` again \
         (orphaned directories are cleaned up automatically)."
    ));
}

/// Répertoire d'instance pour un id venant de metadata.json ou de la CLI : un seul
/// composant de chemin (pas de `/`, ni `.`/`..`), sinon refus.
pub fn instance_dir_for(paths: &VirtumPaths, vm_id: &str) -> Result<PathBuf> {
    let valid = !vm_id.is_empty()
        && vm_id != "."
        && vm_id != ".."
        && vm_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !valid {
        bail!(tr!(
            fr: "Identifiant d'instance invalide dans metadata.json : '{vm_id}'.",
            en: "Invalid instance id in metadata.json: '{vm_id}'."
        ));
    }
    Ok(paths.instances.join(vm_id))
}

/// Id libvirt généré par Virtum (`vm-` + 12 hex).
pub fn is_virtum_vm_id(reference: &str) -> bool {
    let Some(suffix) = reference.strip_prefix("vm-") else {
        return false;
    };
    (8..=16).contains(&suffix.len()) && suffix.chars().all(|c| c.is_ascii_hexdigit())
}

/// Aligne `status` sur l'état libvirt réel et persiste l'écart dans `metadata.json`.
pub async fn refresh_instance_status(
    metadata_path: &Path,
    mut instance: Instance,
) -> Result<Instance> {
    let hv = hypervisor::current();
    let domain_active = if hv.exists(&instance.id) {
        Some(hv.state(&instance.id)?.is_active())
    } else {
        None
    };
    let live = metadata::reconcile_status(instance.status, domain_active);
    if live != instance.status {
        instance.status = live;
        metadata::upsert_instance(metadata_path, instance.clone()).await?;
    }
    Ok(instance)
}

async fn require_instance(paths: &VirtumPaths, reference: &str) -> Result<Instance> {
    let metadata = metadata::load_metadata(&paths.metadata).await?;
    metadata::resolve_instance_ref(&metadata, reference).cloned()
}

async fn wait_for_domain_inactive(vm_id: &str, timeout: Duration) -> bool {
    let started = Instant::now();
    loop {
        let hv = hypervisor::current();
        if !hv.exists(vm_id) {
            return true;
        }
        match hv.state(vm_id) {
            Ok(state) if !state.is_active() => return true,
            _ => {}
        }
        if started.elapsed() >= timeout {
            return false;
        }
        sleep(STOP_POLL_INTERVAL).await;
    }
}

pub async fn cleanup_failed_run(vm_id: &str, instance_dir: &Path) {
    crate::verr!(
        fr: "Nettoyage après échec de virtum run pour '{vm_id}'…",
        en: "Cleaning up after the failed virtum run for '{vm_id}'…"
    );
    hypervisor::current().teardown_shares(instance_dir);
    hypervisor::current().stop_port_forwards(instance_dir);
    let hv = hypervisor::current();
    if hv.exists(vm_id) {
        // Même nom de domaine qu'un autre Virtum du même libvirt : ne pas y toucher.
        if hv.is_ours(vm_id, instance_dir) {
            if let Err(err) = hv.kill(vm_id) {
                crate::verr!(fr: "  avertissement destroy: {err:#}", en: "  destroy warning: {err:#}");
            }
            if let Err(err) = hv.remove(vm_id) {
                crate::verr!(fr: "  avertissement undefine: {err:#}", en: "  undefine warning: {err:#}");
            }
        } else {
            crate::verr!(
                fr: "  domaine {vm_id} conservé : il n'appartient pas à cet état Virtum \
                 (fichiers locaux seuls supprimés).",
                en: "  domain {vm_id} kept: it does not belong to this Virtum state \
                 (only local files deleted)."
            );
        }
    }
    if instance_dir.exists() {
        if let Err(err) = fs::remove_dir_all(instance_dir).await {
            crate::verr!(
                fr: "  avertissement suppression {}: {err:#}",
                en: "  deletion warning {}: {err:#}",
                instance_dir.display()
            );
        }
    }
}

fn generate_vm_id() -> String {
    let id = Uuid::new_v4().simple().to_string();
    format!("vm-{}", &id[..12])
}

#[cfg(test)]
mod tests {
    use crate::hypervisor::fake::{FakeHypervisor, FakeVm};
    use crate::hypervisor::VmState;

    fn mount(name: &str, read_only: bool) -> ResolvedMount {
        ResolvedMount {
            name: name.into(),
            host: format!("./{name}"),
            guest: format!("~/{name}"),
            host_abs: PathBuf::from(format!("/srv/{name}")),
            guest_path: format!("/home/virtum/{name}"),
            socket_path: PathBuf::from(format!(
                "/var/lib/virtum/instances/vm-1/virtiofs-{name}.sock"
            )),
            virtiofsd_pid: None,
            virtumfile_dir: None,
            read_only,
        }
    }

    /// La description neutre d'une VM reprend ses cartes (lab puis LAN), ses partages et
    /// la MAC déjà connue du moteur.
    #[test]
    fn vm_spec_lists_nics_shares_and_known_mac() {
        let hv = FakeHypervisor::install();
        let mut vm = FakeVm::new(VmState::ShutOff);
        vm.mac = Some("52:54:00:aa:bb:cc".into());
        hv.add_vm("vm-1", vm);
        let attach = NetworkAttach::LabAndBridge {
            lab_network: "virtum-lab-x".into(),
            host_interface: "eth0".into(),
        };
        let dir = Path::new("/var/lib/virtum/instances/vm-1");
        let spec = build_vm_spec(
            dir,
            "vm-1",
            2048,
            2,
            &dir.join("disk.qcow2"),
            &dir.join("cloud-init.iso"),
            &attach,
            &[mount("app", true)],
        );
        assert_eq!(
            spec.nics,
            vec![
                Nic::Network {
                    name: "virtum-lab-x".into()
                },
                Nic::Bridge {
                    host_interface: "eth0".into()
                }
            ]
        );
        assert_eq!(spec.mac.as_deref(), Some("52:54:00:aa:bb:cc"));
        assert_eq!(spec.shares[0].tag, "app");
        assert_eq!(spec.shares[0].socket, dir.join("virtiofs-app.sock"));
    }

    /// Au redémarrage, les réseaux viennent de la définition enregistrée ; sans elle, du
    /// lab de l'instance.
    #[test]
    fn restart_networks_come_from_the_stored_definition() {
        let hv = FakeHypervisor::install();
        let instance: Instance = serde_json::from_str(
            r#"{"id":"vm-1","name":"web","os":"debian-13","status":"stopped","user":"virtum",
                "hostname":"web","lab_name":"demo","created_at":"2026-12-01T09:00:00Z"}"#,
        )
        .unwrap();
        let dir = Path::new("/var/lib/virtum/instances/vm-1");
        assert_eq!(
            resolve_instance_network_for_refresh(dir, &instance).unwrap(),
            (Some("virtum-lab-demo".into()), None)
        );
        let spec = VmSpec {
            vm_id: "vm-1".into(),
            ram_mb: 1024,
            vcpus: 1,
            disk: dir.join("disk.qcow2"),
            seed: dir.join("cloud-init.iso"),
            nics: vec![Nic::Bridge {
                host_interface: "enp3s0".into(),
            }],
            mac: None,
            shares: vec![],
        };
        hypervisor::current().write_definition(dir, &spec).unwrap();
        assert_eq!(
            resolve_instance_network_for_refresh(dir, &instance).unwrap(),
            (None, Some("enp3s0".into()))
        );
        assert!(hv.definition(dir).is_some());
    }

    /// Nettoyage après un `run` raté : la VM, ses partages et ses ports sont retirés si
    /// elle est à cet état Virtum ; une VM d'un autre Virtum est laissée telle quelle.
    #[tokio::test]
    async fn failed_run_cleanup_spares_a_foreign_vm() {
        let hv = FakeHypervisor::install();
        let dir = crate::test_env::private_temp_dir("cleanup");
        hv.add_vm("vm-ours", FakeVm::new(VmState::Running));
        cleanup_failed_run("vm-ours", &dir).await;
        assert!(!hypervisor::current().exists("vm-ours"));
        assert!(!dir.exists(), "dossier d'instance supprimé");
        let calls = hv.calls();
        assert!(calls.iter().any(|c| c.starts_with("teardown_shares")));
        assert!(calls.iter().any(|c| c.starts_with("stop_port_forwards")));
        assert!(calls.contains(&"kill vm-ours".to_string()));
        assert!(calls.contains(&"remove vm-ours".to_string()));

        let mut foreign = FakeVm::new(VmState::Running);
        foreign.foreign_owner = Some("autre".into());
        hv.add_vm("vm-foreign", foreign);
        cleanup_failed_run("vm-foreign", &dir).await;
        assert!(hypervisor::current().exists("vm-foreign"));
        assert!(!hv.calls().contains(&"kill vm-foreign".to_string()));
    }

    /// Le moteur propose ses adresses dans l'ordre ; Virtum garde la première utilisable
    /// (ni boucle locale, ni ancienne adresse SLIRP, ni `default` pour une carte LAN).
    #[test]
    fn discovered_ip_is_the_first_usable_candidate() {
        let hv = FakeHypervisor::install();
        let mut vm = FakeVm::new(VmState::Running);
        vm.ip_candidates = vec![
            "127.0.0.1".into(),
            "10.0.2.15".into(),
            "192.168.122.40".into(),
            "192.168.1.60".into(),
        ];
        hv.add_vm("vm-ip", vm);
        let no_watch = LeaseWatch::before_start(None, None);
        let nat = NetworkAttach::LibvirtNetwork {
            name: "default".into(),
        };
        assert_eq!(
            try_discover_ip("vm-ip", "h", &nat, &no_watch).unwrap(),
            Some("192.168.122.40".into())
        );
        let lan = NetworkAttach::MacvtapBridge {
            host_interface: "eth0".into(),
        };
        assert_eq!(
            try_discover_ip("vm-ip", "h", &lan, &no_watch).unwrap(),
            Some("192.168.1.60".into()),
            "carte LAN : pas d'adresse du réseau default"
        );
        assert_eq!(
            try_discover_ip("vm-absente", "h", &nat, &no_watch).unwrap(),
            None
        );
    }

    /// MAC connue sur un réseau de lab : seul un bail obtenu depuis le démarrage compte,
    /// puis l'agent invité ; les autres sources du moteur ne sont pas consultées.
    #[test]
    fn watched_mac_uses_fresh_lease_then_agent() {
        let hv = FakeHypervisor::install();
        let lease = |ip: &str, expiry: &str| lab_network::DhcpLease {
            mac: "52:54:00:aa:bb:cc".into(),
            ip: ip.into(),
            expiry: Some(expiry.into()),
        };
        let mut vm = FakeVm::new(VmState::Running);
        vm.ip_candidates = vec!["192.168.68.99".into()];
        hv.add_vm("vm-lab", vm);
        hv.add_lease("virtum-lab-x", lease("192.168.68.5", "2026-12-01 10:00:00"));
        let attach = NetworkAttach::LibvirtNetwork {
            name: "virtum-lab-x".into(),
        };
        let watch = LeaseWatch::before_start(Some("virtum-lab-x"), Some("52:54:00:AA:BB:CC"));

        // Ancien bail seulement, pas d'agent : rien (pas de repli sur les autres sources).
        assert_eq!(
            try_discover_ip("vm-lab", "h", &attach, &watch).unwrap(),
            None
        );

        let mut with_agent = hv.vm("vm-lab").unwrap();
        with_agent.agent_ip = Some("192.168.68.7".into());
        hv.add_vm("vm-lab", with_agent);
        assert_eq!(
            try_discover_ip("vm-lab", "h", &attach, &watch).unwrap(),
            Some("192.168.68.7".into())
        );

        hv.add_lease("virtum-lab-x", lease("192.168.68.6", "2026-12-01 11:00:00"));
        assert_eq!(
            try_discover_ip("vm-lab", "h", &attach, &watch).unwrap(),
            Some("192.168.68.6".into()),
            "le bail neuf l'emporte sur l'agent"
        );
    }

    /// Une VM existante garde l'image de base de son disque, même quand l'image de son OS
    /// change (nouveau nom de fichier daté) ; une image absente est signalée sans
    /// proposer de la re-télécharger.
    #[test]
    fn existing_vm_keeps_its_own_base_image() {
        if std::process::Command::new("qemu-img")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let d = crate::test_env::private_temp_dir("basekeep");
        let old_base = d.join("debian-12.qcow2");
        crate::command::run_command(
            "qemu-img",
            &["create", "-f", "qcow2", old_base.to_str().unwrap(), "16M"],
        )
        .unwrap();
        let disk = d.join("disk.qcow2");
        crate::hypervisor::current()
            .create_disk(&old_base, &disk, None)
            .unwrap();

        assert_eq!(existing_base_image(&disk).unwrap(), old_base);

        std::fs::remove_file(&old_base).unwrap();
        let err = format!("{:#}", existing_base_image(&disk).unwrap_err());
        assert!(err.contains("introuvable"), "{err}");
        assert!(err.contains("ne le re-téléchargez pas"), "{err}");
    }

    /// Audit run-4 : un dossier d'instance déjà peuplé (planté d'avance) est refusé avant
    /// toute écriture ; un dossier neuf est créé en 0700.
    #[test]
    fn new_instance_dir_refuses_preplanted_entries() {
        use std::os::unix::fs::PermissionsExt;
        let d = crate::test_env::private_temp_dir("instdir");
        let inst = d.join("vm-0123456789ab");
        prepare_new_instance_dir(&inst).unwrap();
        assert_eq!(
            std::fs::metadata(&inst).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::os::unix::fs::symlink(d.join("victim"), inst.join("cloud-init.iso")).unwrap();
        let err = prepare_new_instance_dir(&inst).unwrap_err();
        assert!(format!("{err:#}").contains("cloud-init.iso"), "{err:#}");
        assert!(!d.join("victim").exists());
        std::fs::remove_dir_all(&d).ok();
    }

    use super::*;

    #[test]
    fn only_fresh_leases_designate_the_new_boot() {
        let lease = |ip: &str, expiry: &str| lab_network::DhcpLease {
            mac: "52:54:00:5d:10:b0".into(),
            ip: ip.into(),
            expiry: Some(expiry.into()),
        };
        let other_mac = lab_network::DhcpLease {
            mac: "52:54:00:aa:aa:aa".into(),
            ..lease("192.168.78.99", "2026-11-13 21:00:00")
        };
        // Avant le démarrage : deux anciens baux de la même MAC (VM détruites).
        let known = vec![
            lease("192.168.78.40", "2026-11-13 20:35:59"),
            lease("192.168.78.41", "2026-11-13 20:36:42"),
        ];
        let mut now = known.clone();
        now.push(other_mac);
        assert_eq!(fresh_lease_ip(&now, "52:54:00:5D:10:B0", &known), None);
        // Nouveau bail : c'est lui, pas le premier de la liste.
        now.push(lease("192.168.78.43", "2026-11-13 20:40:58"));
        assert_eq!(
            fresh_lease_ip(&now, "52:54:00:5d:10:b0", &known).as_deref(),
            Some("192.168.78.43")
        );
        // Même adresse renouvelée (dhcp-ignore-clid, redémarrage) : échéance différente.
        let renewed = vec![lease("192.168.78.40", "2026-11-13 21:40:00")];
        assert_eq!(
            fresh_lease_ip(&renewed, "52:54:00:5d:10:b0", &known).as_deref(),
            Some("192.168.78.40")
        );
    }

    #[test]
    fn ssh_port_storage_and_label() {
        assert_eq!(stored_ssh_port(22), None);
        assert_eq!(stored_ssh_port(2222), Some(2222));
        assert_eq!(format_ssh_ports(&[22]), "22");
        assert_eq!(format_ssh_ports(&[2222, 22]), "2222, repli 22");
    }

    #[test]
    fn generate_vm_id_has_prefix() {
        let id = generate_vm_id();
        assert!(id.starts_with("vm-"));
        assert!(id.len() > 4);
    }

    #[test]
    fn is_usable_ssh_ip_filters_loopback_and_slirp() {
        assert!(is_usable_ssh_ip("192.168.122.45", false));
        assert!(is_usable_ssh_ip("192.168.1.50", true));
        assert!(!is_usable_ssh_ip("192.168.122.45", true));
        assert!(!is_usable_ssh_ip("127.0.0.1", false));
        assert!(!is_usable_ssh_ip("10.0.2.15", false));
        // Audit : une « IP » de l'agent invité qui casserait l'inventaire Ansible.
        assert!(!is_usable_ssh_ip(
            "192.168.1.50' ansible_connection='local",
            true
        ));
    }

    #[test]
    fn is_virtum_vm_id_recognizes_generated_ids() {
        assert!(is_virtum_vm_id("vm-9161ed10ea7a"));
        assert!(is_virtum_vm_id("vm-21b60413a3fa"));
        assert!(!is_virtum_vm_id("disk-test"));
        assert!(!is_virtum_vm_id("vm-short"));
    }
}
