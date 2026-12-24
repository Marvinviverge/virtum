//! Commande d'installation à conseiller, selon la distribution de l'hôte : le nom des
//! paquets change autant que le gestionnaire (`sudo apt install` n'aide pas sur Fedora).

use std::sync::OnceLock;

use crate::tr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Debian,
    Fedora,
    Arch,
    Other,
}

/// Famille de l'hôte, d'après `/etc/os-release`.
pub fn family() -> Family {
    static FAMILY: OnceLock<Family> = OnceLock::new();
    *FAMILY.get_or_init(|| {
        parse_family(&std::fs::read_to_string("/etc/os-release").unwrap_or_default())
    })
}

/// `ID` d'abord, puis `ID_LIKE` (dérivées : Mint, Rocky, Manjaro…).
fn parse_family(os_release: &str) -> Family {
    let value = |key: &str| {
        os_release
            .lines()
            .find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='))
            .map(|v| v.trim_matches(['"', '\'']).to_ascii_lowercase())
            .unwrap_or_default()
    };
    let ids = format!("{} {}", value("ID"), value("ID_LIKE"));
    ids.split_whitespace()
        .find_map(|id| match id {
            "debian" | "ubuntu" => Some(Family::Debian),
            "fedora" | "rhel" | "centos" => Some(Family::Fedora),
            "arch" => Some(Family::Arch),
            _ => None,
        })
        .unwrap_or(Family::Other)
}

/// Nom d'un paquet sur Debian/Ubuntu, Fedora et Arch, dans cet ordre.
pub type Packages = [&'static str; 3];

pub const SSH_CLIENT: Packages = ["openssh-client", "openssh-clients", "openssh"];
pub const ANSIBLE: Packages = ["ansible-core"; 3];

/// Ex. `sudo dnf install openssh-clients`.
pub fn install_command(packages: Packages) -> String {
    command_for(family(), packages)
}

/// Phrase prête pour `virtum doctor`.
pub fn install_hint(packages: Packages) -> String {
    tr!(
        fr: "Installez-le : {}.",
        en: "Install it: {}.",
        install_command(packages)
    )
}

fn command_for(family: Family, [debian, fedora, arch]: Packages) -> String {
    match family {
        Family::Debian => format!("sudo apt install {debian}"),
        Family::Fedora => format!("sudo dnf install {fedora}"),
        Family::Arch => format!("sudo pacman -S {arch}"),
        Family::Other => tr!(
            fr: "paquet {debian} sur Debian, {fedora} sur Fedora",
            en: "package {debian} on Debian, {fedora} on Fedora"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_comes_from_os_release() {
        assert_eq!(parse_family("NAME=x\nID=debian\n"), Family::Debian);
        assert_eq!(
            parse_family("ID=linuxmint\nID_LIKE=\"ubuntu debian\"\n"),
            Family::Debian
        );
        assert_eq!(parse_family("ID=fedora\nVERSION_ID=45\n"), Family::Fedora);
        assert_eq!(
            parse_family("ID=\"rocky\"\nID_LIKE=\"rhel centos fedora\"\n"),
            Family::Fedora
        );
        assert_eq!(parse_family("ID=arch\n"), Family::Arch);
        assert_eq!(parse_family("VERSION_ID=debian\nID=nixos\n"), Family::Other);
        assert_eq!(parse_family(""), Family::Other);
    }

    #[test]
    fn install_command_uses_the_package_names_of_the_host() {
        let command = |family| command_for(family, SSH_CLIENT);
        assert_eq!(command(Family::Debian), "sudo apt install openssh-client");
        assert_eq!(command(Family::Fedora), "sudo dnf install openssh-clients");
        assert_eq!(command(Family::Arch), "sudo pacman -S openssh");
        assert!(command(Family::Other).contains("openssh-clients"));
    }
}
