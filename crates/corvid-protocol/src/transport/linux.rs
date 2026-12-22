//! Linux OS queries shared by the local transport and its clients.
use std::io;
use std::path::Path;

pub fn boot_session() -> io::Result<String> {
    let raw = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    Ok(raw.trim().to_owned())
}

pub fn is_wsl_kernel() -> bool {
    let osrelease_matches = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .is_some_and(|value| is_wsl_osrelease(&value));
    if osrelease_matches {
        return true;
    }

    Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
        || Path::new("/proc/sys/fs/binfmt_misc/WSLInterop-late").exists()
}

fn is_wsl_osrelease(osrelease: &str) -> bool {
    let lower = osrelease.to_ascii_lowercase();
    lower.contains("microsoft") || lower.contains("wsl")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_wsl_and_non_wsl_osrelease_strings() {
        assert!(is_wsl_osrelease("6.18.33.2-microsoft-standard-WSL2"));
        assert!(is_wsl_osrelease("4.4.0-19041-Microsoft"));
        assert!(!is_wsl_osrelease("6.8.0-1021-azure"));
        assert!(!is_wsl_osrelease("6.12.10-arch1-1"));
    }
}
