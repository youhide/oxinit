//! How many files a process may have open.
//!
//! Every process inherits the limit of PID 1, whose own is the kernel's:
//! 1024, which a process may raise to 4096. The second number is the one that
//! hurts. It dates from when a server had hundreds of connections, and a
//! program that takes several files for each is full at a few hundred: a
//! container engine's port proxy ends there, and the port is dead until the
//! container starts again.

use rustix::io::Errno;
use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};

/// The kernel's `INR_OPEN_MAX`: what PID 1 may raise itself to when nobody
/// chose anything.
const KERNELS: u64 = 4096;

/// What systemd gives, and so what services are written and tested against.
/// Below the kernel's `fs.nr_open`, over which nobody can go.
const MAXIMUM: u64 = 512 * 1024;

/// Raises how far a process may raise its own limit, for everything PID 1
/// starts. Not the limit itself, which stays at 1024: a program that uses
/// `select(2)` cannot name a descriptor above that, and one that knows better
/// asks for more.
pub fn raise_open_files() -> Result<(), Errno> {
    match raised(getrlimit(Resource::Nofile)) {
        Some(limit) => setrlimit(Resource::Nofile, limit),
        None => Ok(()),
    }
}

/// `None` where someone has chosen already: a container's runtime gives its
/// PID 1 what it was asked to give.
fn raised(limit: Rlimit) -> Option<Rlimit> {
    (limit.maximum == Some(KERNELS)).then_some(Rlimit {
        maximum: Some(MAXIMUM),
        ..limit
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(current: u64, maximum: Option<u64>) -> Rlimit {
        Rlimit {
            current: Some(current),
            maximum,
        }
    }

    #[test]
    fn the_kernels_default_goes_up_and_the_limit_itself_stays() {
        assert_eq!(
            raised(limit(1024, Some(4096))),
            Some(limit(1024, Some(524_288)))
        );
    }

    #[test]
    fn a_limit_someone_chose_stays() {
        for chosen in [Some(1024), Some(65_536), Some(1_048_576), None] {
            assert_eq!(raised(limit(1024, chosen)), None);
        }
    }
}
