//! What the window does to itself first, before it reads anything from a node.
//!
//! It makes itself non-dumpable, so no other process of this user can read its memory
//! through `ptrace` or `/proc/<pid>/mem`, and takes no new privileges, so nothing it starts
//! can gain any through a setuid file. The own node it starts inherits `no_new_privs`, but
//! not the dumpable flag, which exec resets: `nutflixd run` sets its own.
//!
//! What it gives up besides before it shows a node is in [`crate::sandbox`].

use crate::sandbox::Sandbox;

/// What took effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Hardened {
    pub not_dumpable: bool,
    pub no_new_privs: bool,
    pub sandbox: Sandbox,
}

impl Hardened {
    /// One line for the Overview.
    pub fn describe(self) -> String {
        let memory = if self.not_dumpable {
            "its memory is closed to other processes"
        } else {
            "its memory is NOT closed to other processes"
        };
        let privileges = if self.no_new_privs {
            "it can gain no privileges"
        } else {
            "it could gain privileges"
        };
        [memory, privileges, &self.sandbox.describe()].join("; ")
    }
}

/// Do both, and say which worked. Neither failing stops the window: the Overview says so. The
/// sandbox comes later, once the window knows what it shows.
pub fn early() -> Hardened {
    Hardened {
        not_dumpable: rustix::process::set_dumpable_behavior(
            rustix::process::DumpableBehavior::NotDumpable,
        )
        .is_ok(),
        no_new_privs: rustix::thread::set_no_new_privs(true).is_ok(),
        sandbox: Sandbox::Off,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_takes_effect_and_says_so() {
        let h = early();
        assert!(h.not_dumpable && h.no_new_privs, "{h:?}");
        assert_eq!(
            rustix::process::dumpable_behavior().unwrap(),
            rustix::process::DumpableBehavior::NotDumpable
        );
        assert!(rustix::thread::no_new_privs().unwrap());
        assert!(h.describe().starts_with("its memory is closed"));
        assert!(Hardened::default().describe().contains("NOT closed"));
    }
}
