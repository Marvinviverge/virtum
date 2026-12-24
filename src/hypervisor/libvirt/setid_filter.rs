//! Interdit à virtiofsd de poser les bits setuid et setgid.
//!
//! virtiofsd tourne sous le compte de l'utilisateur : sans ce filtre, root dans l'invité peut
//! déposer dans un partage `rw` un exécutable setuid à son nom, puis rouvrir la racine du
//! partage (`chmod 0777`) pour qu'un autre compte de l'hôte le lance. Ni virtiofsd ni le
//! noyau ne filtrent ce `chmod`. Le filtre seccomp, hérité par virtiofsd à son lancement,
//! refuse (EPERM) tout `chmod` dont le mode porte l'un de ces deux bits.
//!
//! Un fichier peut encore être *créé* avec ces bits (`openat2` prend son mode dans une
//! structure, que seccomp ne lit pas), mais il est vide : le noyau les retire à la première
//! écriture. Pour Virtum lancé en root, cela suppose un virtiofsd sans `CAP_FSETID`
//! (`ROOT_DROPPED_CAPS` dans `shares.rs`).
//!
//! seccomp ne distingue pas un fichier d'un dossier : le setgid d'un dossier est refusé aussi.

use std::io;

/// Bits refusés : setuid et setgid.
const SETID_BITS: u32 = 0o6000;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: Option<u32> = Some(0xC000_003E);
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: Option<u32> = Some(0xC000_00B7);
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const AUDIT_ARCH: Option<u32> = None;

/// Appels qui changent le mode d'un fichier, avec la position de l'argument `mode`.
const CHMOD_CALLS: &[(libc::c_long, u32)] = &[
    #[cfg(target_arch = "x86_64")]
    (libc::SYS_chmod, 1),
    (libc::SYS_fchmod, 1),
    (libc::SYS_fchmodat, 2),
    // fchmodat2 (Linux 6.6) : même numéro sur toutes les architectures.
    (452, 2),
];

// Champs de `struct seccomp_data`.
const DATA_NR: u32 = 0;
const DATA_ARCH: u32 = 4;
const DATA_ARGS: u32 = 16;

fn stmt(code: u32, k: u32) -> libc::sock_filter {
    jump(code, k, 0, 0)
}

fn jump(code: u32, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

/// Programme BPF du filtre. Erreur sur une architecture non prévue : le partage est refusé
/// plutôt que servi sans filtre.
pub fn program() -> io::Result<Vec<libc::sock_filter>> {
    let arch = AUDIT_ARCH.ok_or_else(|| io::Error::from_raw_os_error(libc::ENOSYS))?;
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let equals = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let any_bit = libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K;
    let ret = libc::BPF_RET | libc::BPF_K;
    let deny = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;

    let mut prog = vec![
        stmt(load, DATA_ARCH),
        jump(equals, arch, 1, 0),
        stmt(ret, deny),
        stmt(load, DATA_NR),
    ];
    for &(nr, mode_arg) in CHMOD_CALLS {
        prog.extend([
            // Autre appel : passer à la règle suivante.
            jump(equals, nr as u32, 0, 4),
            // Moitié basse de l'argument (architectures petit-boutistes).
            stmt(load, DATA_ARGS + 8 * mode_arg),
            jump(any_bit, SETID_BITS, 0, 1),
            stmt(ret, deny),
            stmt(ret, libc::SECCOMP_RET_ALLOW),
        ]);
    }
    prog.push(stmt(ret, libc::SECCOMP_RET_ALLOW));
    Ok(prog)
}

/// Installe le filtre sur le processus courant ; il survit à `exec`. À appeler entre `fork`
/// et `exec` (`pre_exec`) : aucune allocation.
pub fn install(prog: &[libc::sock_filter]) -> io::Result<()> {
    let fprog = libc::sock_fprog {
        len: prog.len() as libc::c_ushort,
        filter: prog.as_ptr().cast_mut(),
    };
    // SAFETY : `fprog` pointe sur `prog`, vivant pendant l'appel ; le noyau le copie.
    unsafe {
        // Exigé par le noyau pour poser un filtre sans privilège.
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER as libc::c_ulong,
            &fprog as *const libc::sock_fprog,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    /// Audit : sous le filtre, `chmod` ne pose plus setuid ni setgid ; le reste passe, et un
    /// fichier créé avec ces bits les perd dès qu'on y écrit.
    #[test]
    fn filtered_process_cannot_set_setid_bits() {
        let dir = std::env::temp_dir().join(format!("virtum-setid-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("f");
        std::fs::write(&file, "x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mode = || std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777;

        let chmod = |mode: &str| {
            let prog = program().unwrap();
            let mut cmd = Command::new("chmod");
            cmd.arg(mode).arg(&file).stderr(std::process::Stdio::null());
            // SAFETY : `install` n'alloue pas.
            unsafe { cmd.pre_exec(move || install(&prog)) };
            cmd.status().unwrap().success()
        };
        for refused in ["4755", "2755", "6755"] {
            assert!(!chmod(refused), "{refused}");
            assert_eq!(mode(), 0o644, "{refused}");
        }
        assert!(chmod("1755"));
        assert_eq!(mode(), 0o1755);
        assert!(chmod("0600"));
        assert_eq!(mode(), 0o600);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
