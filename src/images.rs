//! Cloud image resolution, download (`virtum pull`) and cache (steps 8–9, 26).

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256, Sha512};
use tokio::fs;
use tokio::io::AsyncWriteExt;

use crate::hypervisor;
use crate::tr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DigestAlgo {
    Sha512,
    Sha256,
}

#[derive(Debug, Clone, Copy)]
struct OsImageSpec {
    id: &'static str,
    /// Architecture de l'image, au sens des distributions (`amd64`, `arm64`).
    arch: &'static str,
    filename: &'static str,
    url: &'static str,
    digest: &'static str,
    algo: DigestAlgo,
    source_label: &'static str,
}

// Toujours une image datée : une adresse « latest » ou « release/ » change à chaque nouvelle
// image publiée, et l'empreinte épinglée ici ne correspond plus (téléchargement refusé).
// Le nom du fichier local porte la date : changer d'image en crée un nouveau, sans toucher à
// l'ancien, dont dépendent les disques des VM déjà créées.
// Debian : SHA512SUMS du dossier daté (servi en HTTPS, non signé).
// Ubuntu : SHA256SUMS vérifié avec la clé de signature des images Ubuntu (ubuntu-cloudimage-keyring).
const OS_REGISTRY: &[OsImageSpec] = &[
    OsImageSpec {
        id: "debian-12",
        arch: "amd64",
        filename: "debian-12-20261117.qcow2",
        url: "https://cloud.debian.org/images/cloud/bookworm/20261117-2665/debian-12-generic-amd64-20261117-2665.qcow2",
        digest: "d597a8b422a0fa7f7cf1a0477d23be7f7514f32e57ccb8d0c69156e1be4a7e1712fb64aee6298520d70aa573b801d0cfe3392ab5de39829728760c0cf99ef4ec",
        algo: DigestAlgo::Sha512,
        source_label: "Debian Cloud",
    },
    OsImageSpec {
        id: "debian-13",
        arch: "amd64",
        filename: "debian-13-20261116.qcow2",
        url: "https://cloud.debian.org/images/cloud/trixie/20261116-2664/debian-13-generic-amd64-20261116-2664.qcow2",
        digest: "e53a93ef33f828ceed0e7278c2cc2753bdc7d5098fbfae15bd64b6d878db350ea3744247763a1c8ecb6b4019a0f623c38caf6038ad6f9c357fb4e01493ddf1a3",
        algo: DigestAlgo::Sha512,
        source_label: "Debian Cloud",
    },
    OsImageSpec {
        id: "ubuntu-24.04",
        arch: "amd64",
        filename: "ubuntu-24.04-20261017.qcow2",
        url: "https://cloud-images.ubuntu.com/releases/noble/release-20261017/ubuntu-24.04-server-cloudimg-amd64.img",
        digest: "04e8f2461a16a44e78a370284471f29616cdd9baf1893df25807b71f985b6c94",
        algo: DigestAlgo::Sha256,
        source_label: "Ubuntu Cloud Images",
    },
    OsImageSpec {
        id: "ubuntu-26.04",
        arch: "amd64",
        filename: "ubuntu-26.04.qcow2",
        url: "https://cloud-images.ubuntu.com/releases/26.04/release-20261108/ubuntu-26.04-server-cloudimg-amd64.img",
        digest: "7b90593f5532b49b7e3fe3d2743f0d1f0d822e5b07cebcd8e00c0df8069ecab9",
        algo: DigestAlgo::Sha256,
        source_label: "Ubuntu Cloud Images",
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedImage {
    pub os: String,
    pub local_path: PathBuf,
    pub url: &'static str,
    pub digest: &'static str,
    algo: DigestAlgo,
    source_label: &'static str,
}

/// Architecture des images à utiliser sur cet hôte (`amd64` sur x86_64, `arm64` sur ARM).
fn host_image_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// Liste des identifiants `os` supportés sur cet hôte (Virtumfile, `run`, `pull`).
pub fn supported_os_ids() -> Vec<&'static str> {
    os_ids_for(host_image_arch())
}

fn os_ids_for(arch: &str) -> Vec<&'static str> {
    OS_REGISTRY
        .iter()
        .filter(|s| s.arch == arch)
        .map(|s| s.id)
        .collect()
}

fn format_supported_os_list() -> String {
    supported_os_ids().join(", ")
}

/// Maps `--os` / `virtum pull <os>` to local path, download URL and pinned digest.
pub fn resolve_image(os: &str, images_dir: &Path) -> Result<ResolvedImage> {
    resolve_image_for(os, images_dir, host_image_arch())
}

fn resolve_image_for(os: &str, images_dir: &Path, arch: &str) -> Result<ResolvedImage> {
    let os = os.trim();
    for spec in OS_REGISTRY.iter().filter(|s| s.arch == arch) {
        if spec.id == os {
            return Ok(ResolvedImage {
                os: os.to_string(),
                local_path: images_dir.join(spec.filename),
                url: spec.url,
                digest: spec.digest,
                algo: spec.algo,
                source_label: spec.source_label,
            });
        }
    }
    if OS_REGISTRY.iter().any(|s| s.id == os) {
        bail!(tr!(
            fr: "Pas encore d'image {os} pour l'architecture {arch} de cet hôte (images \
                 disponibles : amd64).",
            en: "No {os} image yet for this host's {arch} architecture (available images: \
                 amd64)."
        ));
    }
    bail!(tr!(
        fr: "OS non supporté: '{os}'. OS disponibles : {}.",
        en: "Unsupported OS: '{os}'. Available OSes: {}.",
        format_supported_os_list()
    ));
}

/// Télécharge et met en cache l'image sans lancer de VM (`virtum pull`).
pub async fn pull_image(os: &str, images_dir: &Path) -> Result<PathBuf> {
    let image = resolve_image(os, images_dir)?;
    if fs::try_exists(&image.local_path).await? {
        set_libvirt_image_access(&image.local_path).await?;
        validate_base_image(&image).await?;
        crate::verr!(
            fr: "Image {} déjà en cache: {}",
            en: "Image {} already cached: {}",
            image.os,
            image.local_path.display()
        );
        return Ok(image.local_path);
    }
    ensure_image_download(&image).await
}

/// Ensures the cloud image is cached under `~/.virtum/images/`.
pub async fn ensure_image(image: &ResolvedImage) -> Result<PathBuf> {
    if fs::try_exists(&image.local_path).await? {
        set_libvirt_image_access(&image.local_path).await?;
        validate_base_image(image).await?;
        return Ok(image.local_path.clone());
    }
    ensure_image_download(image).await
}

async fn ensure_image_download(image: &ResolvedImage) -> Result<PathBuf> {
    let parent = image.local_path.parent().context(tr!(
        fr: "Chemin image sans répertoire parent",
        en: "Image path has no parent directory"
    ))?;
    fs::create_dir_all(parent).await?;

    let tmp_path = image.local_path.with_extension("qcow2.tmp");
    if fs::try_exists(&tmp_path).await? {
        fs::remove_file(&tmp_path).await.ok();
    }

    crate::verr!(
        fr: "Téléchargement de l'image {} depuis {}…",
        en: "Downloading image {} from {}…",
        image.os,
        image.source_label
    );
    crate::verr!("URL: {}", image.url); // i18n-ok : identique dans les deux langues

    download_and_verify(image, &tmp_path).await?;
    validate_downloaded_format(&tmp_path).await?;

    fs::rename(&tmp_path, &image.local_path)
        .await
        .with_context(|| {
            tr!(
                fr: "Impossible de finaliser l'image vers {}",
                en: "Cannot finalize the image to {}",
                image.local_path.display()
            )
        })?;

    set_libvirt_image_access(&image.local_path).await?;
    record_verified(image)?;

    crate::verr!(
        fr: "Image {} installée: {}",
        en: "Image {} installed: {}",
        image.os,
        image.local_path.display()
    );
    Ok(image.local_path.clone())
}

async fn download_and_verify(image: &ResolvedImage, dest: &Path) -> Result<()> {
    let response = reqwest::get(image.url).await.with_context(|| {
        tr!(
            fr: "Échec du téléchargement depuis {}",
            en: "Download failed from {}",
            image.url
        )
    })?;
    if !response.status().is_success() {
        bail!(tr!(
            fr: "Téléchargement refusé (HTTP {}): {}",
            en: "Download refused (HTTP {}): {}",
            response.status(),
            image.url
        ));
    }

    // Nouveau fichier uniquement, sans suivre de lien planté à cet emplacement.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dest)
        .await
        .with_context(|| {
            tr!(
                fr: "Impossible de créer {}",
                en: "Cannot create {}",
                dest.display()
            )
        })?;
    let mut hasher: Box<dyn DynDigest> = match image.algo {
        DigestAlgo::Sha512 => Box::new(Sha512::new()),
        DigestAlgo::Sha256 => Box::new(Sha256::new()),
    };
    let mut downloaded: u64 = 0;
    let mut stream = response.bytes_stream();

    use futures_util::StreamExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context(tr!(
            fr: "Erreur pendant le téléchargement de l'image",
            en: "Error while downloading the image"
        ))?;
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
        downloaded += chunk.len() as u64;
        if downloaded > 0 && downloaded.is_multiple_of(50 * 1024 * 1024) {
            crate::verr!(
                fr: "  … {} MiB téléchargés",
                en: "  … {} MiB downloaded",
                downloaded / (1024 * 1024)
            );
        }
    }

    file.sync_all().await?;
    drop(file);

    let digest = hasher.finalize_hex();
    let algo_name = match image.algo {
        DigestAlgo::Sha512 => "SHA512",
        DigestAlgo::Sha256 => "SHA256",
    };
    if digest != image.digest {
        fs::remove_file(dest).await.ok();
        bail!(tr!(
            fr: "Checksum {algo_name} invalide pour l'image téléchargée.\n\
             attendu: {}\n\
             obtenu:  {}\n\
             L'image n'a pas été installée.",
            en: "Invalid {algo_name} checksum for the downloaded image.\n\
             expected: {}\n\
             got:      {}\n\
             The image was not installed.",
            image.digest,
            digest
        ));
    }

    Ok(())
}

trait DynDigest {
    fn update(&mut self, data: &[u8]);
    fn finalize_hex(self: Box<Self>) -> String;
}

impl DynDigest for Sha512 {
    fn update(&mut self, data: &[u8]) {
        Digest::update(self, data);
    }
    fn finalize_hex(self: Box<Self>) -> String {
        hex::encode(self.finalize())
    }
}

impl DynDigest for Sha256 {
    fn update(&mut self, data: &[u8]) {
        Digest::update(self, data);
    }
    fn finalize_hex(self: Box<Self>) -> String {
        hex::encode(self.finalize())
    }
}

/// Format de l'image téléchargée, vérifié par le moteur de VM ; fichier supprimé sinon.
async fn validate_downloaded_format(path: &Path) -> Result<()> {
    if !hypervisor::current()
        .image_info(path, false)?
        .expected_format
    {
        fs::remove_file(path).await.ok();
        bail!(tr!(
            fr: "qemu-img info n'a pas confirmé le format qcow2 pour {}",
            en: "qemu-img info did not confirm the qcow2 format for {}",
            path.display()
        ));
    }
    Ok(())
}

/// Image en cache réutilisée sans retéléchargement.
///
/// Le condensat épinglé n'est vérifié qu'au téléchargement ; ensuite l'image peut changer
/// de propriétaire (libvirt `dynamic_ownership` la passe souvent à `libvirt-qemu:kvm` en
/// 0664) et donc devenir modifiable par d'autres. Avant chaque réemploi :
/// - fichier régulier (pas un lien), format qcow2, **sans** fichier de base ;
/// - si inode, taille, mtime ou ctime ont changé depuis la dernière vérification (tampon
///   dans un fichier de l'utilisateur), le condensat épinglé est recalculé.
async fn validate_base_image(image: &ResolvedImage) -> Result<()> {
    let path = &image.local_path;
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| tr!(fr: "Impossible de lire {}", en: "Cannot read {}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!(tr!(
            fr: "L'image en cache {} n'est pas un fichier régulier. Supprimez-la puis relancez \
             `virtum pull`.",
            en: "The cached image {} is not a regular file. Delete it, then run \
             `virtum pull` again.",
            path.display()
        ));
    }
    let info = hypervisor::current().image_info(path, true)?;
    if !info.expected_format {
        bail!(tr!(
            fr: "qemu-img info n'a pas confirmé le format qcow2 pour {}",
            en: "qemu-img info did not confirm the qcow2 format for {}",
            path.display()
        ));
    }
    if info.has_base_image {
        bail!(tr!(
            fr: "L'image en cache {} déclare un fichier de base qcow2 : refusée. Supprimez-la puis \
             relancez `virtum pull`.",
            en: "The cached image {} declares a qcow2 backing file: refused. Delete it, then \
             run `virtum pull` again.",
            path.display()
        ));
    }
    if stamp_matches(image, &meta) {
        return Ok(());
    }
    crate::verr!(
        fr: "Vérification du condensat de l'image {} (modifiée depuis la dernière vérification)…",
        en: "Verifying the checksum of image {} (modified since the last check)…",
        image.os
    );
    let (algo, expected) = (image.algo, image.digest);
    let p = path.clone();
    let digest = tokio::task::spawn_blocking(move || hash_file(&p, algo))
        .await
        .context("spawn_blocking hash image")??; // i18n-ok : libellé technique interne
    if digest != expected {
        bail!(tr!(
            fr: "L'image en cache {} ne correspond plus au condensat épinglé (modifiée ?).\n\
             attendu: {expected}\nobtenu:  {digest}\n\
             Supprimez-la puis relancez `virtum pull`.",
            en: "The cached image {} no longer matches the pinned checksum (modified?).\n\
             expected: {expected}\ngot:      {digest}\n\
             Delete it, then run `virtum pull` again.",
            path.display()
        ));
    }
    record_verified(image)
}

/// Tampon de vérification : fichier de l'utilisateur à côté des images.
fn stamp_path(image: &ResolvedImage) -> PathBuf {
    let name = image
        .local_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| image.os.clone());
    image
        .local_path
        .with_file_name(format!(".{name}.verified.json"))
}

fn stamp_of(meta: &std::fs::Metadata, digest: &str) -> String {
    use std::os::unix::fs::MetadataExt;
    format!(
        "{}:{}:{}:{}.{}:{}.{}:{digest}",
        meta.dev(),
        meta.ino(),
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec()
    )
}

fn stamp_matches(image: &ResolvedImage, meta: &std::fs::Metadata) -> bool {
    crate::fsutil::read_owned(&stamp_path(image))
        .ok()
        .flatten()
        .is_some_and(|s| s.trim() == stamp_of(meta, image.digest))
}

fn record_verified(image: &ResolvedImage) -> Result<()> {
    let meta = std::fs::symlink_metadata(&image.local_path).with_context(|| {
        tr!(
            fr: "Impossible de lire {}",
            en: "Cannot read {}",
            image.local_path.display()
        )
    })?;
    crate::fsutil::write_atomic(
        &stamp_path(image),
        format!("{}\n", stamp_of(&meta, image.digest)).as_bytes(),
        0o644,
    )
}

fn hash_file(path: &Path, algo: DigestAlgo) -> Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)
        .with_context(|| tr!(fr: "Impossible d'ouvrir {}", en: "Cannot open {}", path.display()))?;
    let mut hasher: Box<dyn DynDigest> = match algo {
        DigestAlgo::Sha512 => Box::new(Sha512::new()),
        DigestAlgo::Sha256 => Box::new(Sha256::new()),
    };
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

/// Base image readable by the system libvirt QEMU user (group `libvirt`, then mode 444).
async fn set_libvirt_image_access(path: &Path) -> Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || hypervisor::current().prepare_base_image(&path))
        .await
        .context("spawn_blocking set_image_file_for_libvirt")??; // i18n-ok : libellé technique interne
    Ok(())
}

pub fn pull(os: &str) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .context(tr!(
            fr: "Impossible de démarrer le runtime Tokio",
            en: "Cannot start the Tokio runtime"
        ))?
        .block_on(pull_async(os))
}

async fn pull_async(os: &str) -> Result<()> {
    let paths = crate::config::ensure_layout().await?;
    pull_image(os, &paths.images).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_debian_12() {
        let dir = Path::new("/tmp/virtum-images");
        let image = resolve_image("debian-12", dir).unwrap();
        assert_eq!(image.local_path, dir.join("debian-12-20261117.qcow2"));
        assert_eq!(image.url, OS_REGISTRY[0].url);
        assert_eq!(image.algo, DigestAlgo::Sha512);
    }

    #[test]
    fn resolve_ubuntu_24_04() {
        let dir = Path::new("/tmp/virtum-images");
        let image = resolve_image("ubuntu-24.04", dir).unwrap();
        assert_eq!(image.local_path, dir.join("ubuntu-24.04-20261017.qcow2"));
        assert_eq!(image.algo, DigestAlgo::Sha256);
    }

    #[test]
    fn resolve_unknown_os_fails() {
        let err = resolve_image("arch-linux", Path::new("/tmp")).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("non supporté"));
        assert!(msg.contains("debian-12"));
        assert!(msg.contains("ubuntu-24.04"));
    }

    #[test]
    fn images_follow_the_host_architecture() {
        assert_eq!(os_ids_for("amd64"), supported_os_ids_on_amd64());
        assert!(os_ids_for("arm64").is_empty());
        let dir = Path::new("/var/lib/virtum/images");
        assert!(resolve_image_for("debian-13", dir, "amd64").is_ok());
        let err = crate::i18n::with_lang(crate::i18n::Lang::En, || {
            resolve_image_for("debian-13", dir, "arm64")
                .unwrap_err()
                .to_string()
        });
        assert!(err.contains("debian-13") && err.contains("arm64"), "{err}");
        let err = resolve_image_for("arch-linux", dir, "amd64")
            .unwrap_err()
            .to_string();
        assert!(err.contains("arch-linux"), "{err}");
    }

    fn supported_os_ids_on_amd64() -> Vec<&'static str> {
        vec!["debian-12", "debian-13", "ubuntu-24.04", "ubuntu-26.04"]
    }

    #[test]
    fn supported_os_ids_lists_registry() {
        assert_eq!(
            supported_os_ids(),
            vec!["debian-12", "debian-13", "ubuntu-24.04", "ubuntu-26.04"]
        );
    }

    #[test]
    fn resolve_ubuntu_26_04() {
        let dir = Path::new("/tmp/virtum-images");
        let image = resolve_image("ubuntu-26.04", dir).unwrap();
        assert_eq!(image.local_path, dir.join("ubuntu-26.04.qcow2"));
        assert_eq!(image.algo, DigestAlgo::Sha256);
        // version datée : l'empreinte ne périme pas quand Canonical publie une nouvelle image
        assert!(image.url.contains("/release-20261108/"));
    }
}
