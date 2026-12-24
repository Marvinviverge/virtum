//! Écriture sur la sortie standard et la sortie d'erreur, sans planter si le lecteur part.
//!
//! Les macros `println!` et `eprintln!` de la bibliothèque standard paniquent quand l'autre
//! bout du tube est fermé (`virtum ps | head -1`). Celles-ci les remplacent dans tout le
//! crate : la fin de l'affichage est perdue, mais la commande va au bout de son travail.
//! Rétablir SIGPIPE ne conviendrait pas : `virtum up | head` serait tué en pleine création.

use std::fmt::Arguments;
use std::io::{self, ErrorKind};

/// Un lecteur parti est sans conséquence ; toute autre erreur (disque plein, par exemple)
/// reste fatale, comme avec `println!` : une sortie tronquée ne doit pas passer inaperçue.
#[cfg_attr(test, allow(dead_code))]
fn check(result: io::Result<()>, stream: &str) {
    if let Err(err) = result {
        if err.kind() != ErrorKind::BrokenPipe {
            panic!("failed printing to {stream}: {err}");
        }
    }
}

#[doc(hidden)]
pub fn write_stdout(args: Arguments<'_>) {
    // Dans les tests unitaires, la macro standard laisse cargo capturer la sortie.
    #[cfg(test)]
    std::print!("{args}");
    #[cfg(not(test))]
    check(io::Write::write_fmt(&mut io::stdout(), args), "stdout");
}

#[doc(hidden)]
pub fn write_stderr(args: Arguments<'_>) {
    #[cfg(test)]
    std::eprint!("{args}");
    #[cfg(not(test))]
    check(io::Write::write_fmt(&mut io::stderr(), args), "stderr");
}

macro_rules! print {
    ($($arg:tt)*) => { $crate::console::write_stdout(format_args!($($arg)*)) };
}

macro_rules! println {
    () => { $crate::console::write_stdout(format_args!("\n")) };
    ($($arg:tt)*) => {
        $crate::console::write_stdout(format_args!("{}\n", format_args!($($arg)*)))
    };
}

macro_rules! eprint {
    ($($arg:tt)*) => { $crate::console::write_stderr(format_args!($($arg)*)) };
}

macro_rules! eprintln {
    () => { $crate::console::write_stderr(format_args!("\n")) };
    ($($arg:tt)*) => {
        $crate::console::write_stderr(format_args!("{}\n", format_args!($($arg)*)))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_closed_pipe_is_ignored() {
        check(Err(ErrorKind::BrokenPipe.into()), "stdout");
        let full = std::panic::catch_unwind(|| {
            check(Err(ErrorKind::StorageFull.into()), "stdout");
        });
        assert!(full.is_err());
    }
}
