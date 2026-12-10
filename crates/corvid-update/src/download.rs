use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

#[cfg(windows)]
pub(crate) fn system_directory() -> Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    let mut directory = [0u16; 1024];
    let len =
        unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) } as usize;
    ensure!(
        (1..directory.len()).contains(&len),
        "Windows system directory is unavailable"
    );
    Ok(PathBuf::from(OsString::from_wide(&directory[..len])))
}

pub fn command(program: impl AsRef<OsStr>) -> Command {
    let command = Command::new(program);
    #[cfg(windows)]
    let command = {
        use std::os::windows::process::CommandExt;
        let mut command = command;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        command
    };
    command
}

fn curl_command() -> Result<Command> {
    #[cfg(windows)]
    let program = system_directory()?.join("curl.exe");
    #[cfg(not(windows))]
    let program = PathBuf::from("curl");

    let mut cmd = command(program);
    cmd.arg("--disable");
    Ok(cmd)
}

pub fn file(url: &str, destination: &Path, limit: u64) -> Result<()> {
    ensure!(url.starts_with("https://"), "downloads require HTTPS");
    let output = curl_command()?
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "15",
            "--max-time",
            "300",
            "--retry",
            "2",
            "--user-agent",
            "corvid-updater",
            "--max-filesize",
        ])
        .arg(limit.to_string())
        .arg("--output")
        .arg(destination)
        .arg(url)
        .output()
        .context("starting curl; install curl to check for updates")?;
    ensure!(
        output.status.success(),
        "download failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    ensure!(
        fs::metadata(destination)?.len() <= limit,
        "download exceeds size limit"
    );
    Ok(())
}

pub fn bytes(url: &str, limit: u64) -> Result<Vec<u8>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("download");
    file(url, &path, limit)?;
    fs::read(path).context("reading download")
}

pub fn verify(bytes: &[u8], size: u64, sha256: &str) -> Result<()> {
    ensure!(bytes.len() as u64 == size, "download size mismatch");
    ensure!(
        hex::encode(Sha256::digest(bytes)) == sha256,
        "download SHA-256 mismatch"
    );
    Ok(())
}

pub fn verify_file(path: &Path, size: u64, sha256: &str) -> Result<()> {
    let file = fs::File::open(path)?;
    ensure!(file.metadata()?.len() == size, "download size mismatch");

    let mut file = file.take(size.saturating_add(1));
    let mut digest = Sha256::new();
    let mut buffer = [0; 8192];
    let mut bytes_read = 0;
    loop {
        let count = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        digest.update(&buffer[..count]);
        bytes_read += count as u64;
    }

    ensure!(bytes_read == size, "download size mismatch");
    ensure!(
        hex::encode(digest.finalize()) == sha256,
        "download SHA-256 mismatch"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn rejects_modified_downloads() {
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        super::verify(b"abc", 3, hash).unwrap();
        assert!(super::verify(b"abd", 3, hash).is_err());
        assert!(super::verify(b"abc", 4, hash).is_err());
    }

    #[test]
    fn verifies_archive_checksums_across_multiple_reads() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut bytes = vec![b'a'; 1_000_000];
        let size = bytes.len() as u64;
        let hash = "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0";
        std::fs::write(file.path(), &bytes).unwrap();
        super::verify_file(file.path(), size, hash).unwrap();
        assert!(super::verify_file(file.path(), size - 1, hash).is_err());

        *bytes.last_mut().unwrap() = b'b';
        std::fs::write(file.path(), &bytes).unwrap();
        assert!(super::verify_file(file.path(), size, hash).is_err());
    }
}
