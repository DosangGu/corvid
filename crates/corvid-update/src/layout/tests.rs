use super::*;
use std::fs;

fn write_file(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[test]
fn derives_paths_from_the_layout_and_executable_platform() {
    let cases = [
        ("linux", "flat", "flat", "flat", "corvid", "corvid-desktop"),
        ("macos", "flat", "flat", "flat", "corvid", "corvid-desktop"),
        (
            "windows",
            "flat",
            "flat",
            "flat",
            "corvid.exe",
            "corvid-desktop.exe",
        ),
        (
            "macos",
            "version/Corvid.app/Contents/MacOS",
            "version/Corvid.app/Contents/Resources",
            "version",
            "corvid",
            "corvid-desktop",
        ),
    ];
    let root = Path::new("Corvid 설치");
    for (os, binaries, resources, package, _daemon, desktop) in cases {
        let executable = root.join(binaries).join(desktop);
        let layout = for_platform(&executable, os).unwrap();
        assert_eq!(layout.package_directory(), root.join(package));
        assert_eq!(layout.desktop(), executable);
        assert_eq!(
            layout.package_metadata(),
            root.join(resources).join("package.json")
        );
        for target in [
            "aarch64-unknown-linux-musl",
            "x86_64-pc-windows-msvc",
            "aarch64-apple-darwin",
        ] {
            assert_eq!(
                layout.remote_runtime(target),
                root.join(resources).join("daemon").join(target)
            );
        }
    }
}

#[test]
fn macos_startup_keeps_the_nested_helper_path_relative_to_the_version() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Managed Corvid");
    let helper = Path::new(
        "Corvid.app/Contents/Helpers/Corvid Agent Deck.app/Contents/MacOS/corvid-agent-deck",
    );
    let running = root.join("versions/0.2.0").join(helper);
    write_file(&running, "");
    assert_eq!(unix_startup_executable(&running), running);

    write_file(
        &root.join("install.json"),
        r#"{"schema_version":1,"product":"desktop"}"#,
    );
    let active = root.join("current").join(helper);
    assert_eq!(unix_startup_executable(&running), active);
    assert_eq!(unix_startup_executable(&active), active);

    #[cfg(unix)]
    {
        let pointer = root.join("current");
        std::os::unix::fs::symlink("versions/0.2.0", &pointer).unwrap();
        assert_eq!(
            active.canonicalize().unwrap(),
            running.canonicalize().unwrap()
        );
        let updated = root.join("versions/0.2.1").join(helper);
        write_file(&updated, "");
        fs::remove_file(&pointer).unwrap();
        std::os::unix::fs::symlink("versions/0.2.1", &pointer).unwrap();
        assert_eq!(
            active.canonicalize().unwrap(),
            updated.canonicalize().unwrap()
        );
    }
}
