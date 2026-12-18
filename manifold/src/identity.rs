//! Who we are, as told to the daemon: the package version plus a *build id*,
//! a hash of this executable's contents. The version says which release;
//! the build id says which exact code, so a reinstall of different code
//! replaces a stale daemon even when the version number is unchanged (and a
//! reinstall of identical code leaves it alone: nothing is stale).

use manifold_core::server::ServerInfo;
use std::io::Read;
use std::sync::OnceLock;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A hash of the running executable (FNV-1a, 64 bits, as 16 hex digits).
/// `/proc/self/exe` names the inode actually running, even if the file on
/// disk was replaced since; `current_exe` is the fallback. Computed once per
/// process. `unknown` if the file cannot be read (it then never matches a
/// daemon, so the daemon is replaced rather than trusted).
pub fn build_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        std::fs::File::open("/proc/self/exe")
            .or_else(|_| std::fs::File::open(std::env::current_exe()?))
            .and_then(hash)
            .map_or_else(|_| "unknown".into(), |h| format!("{h:016x}"))
    })
}

/// FNV-1a over everything `reader` yields.
pub fn hash(mut reader: impl Read) -> std::io::Result<u64> {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(hash);
        }
        for byte in &buf[..n] {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(PRIME);
        }
    }
}

pub fn server_info() -> ServerInfo {
    ServerInfo {
        version: VERSION.into(),
        build: build_id().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hash_is_stable_and_changes_with_any_byte() {
        let a = hash(&b"manifold"[..]).unwrap();
        assert_eq!(a, hash(&b"manifold"[..]).unwrap());
        assert_ne!(a, hash(&b"manifolD"[..]).unwrap());
        assert_ne!(a, hash(&b"manifold "[..]).unwrap());
        // The published FNV-1a test vector for "a".
        assert_eq!(hash(&b"a"[..]).unwrap(), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn this_executable_has_a_build_id() {
        assert_eq!(build_id().len(), 16);
        assert_ne!(build_id(), "unknown");
    }
}
