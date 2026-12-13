use super::*;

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
