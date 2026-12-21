fn main() {
    println!("cargo:rerun-if-changed=../../assets/icons");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "macos" {
        println!("cargo:rerun-if-changed=src/platform/macos/window.m");
        println!("cargo:rerun-if-changed=src/platform/notifications/macos.m");
        println!("cargo:rerun-if-changed=src/workspace/plugin_focus.m");
        cc::Build::new()
            .file("src/platform/macos/window.m")
            .file("src/platform/notifications/macos.m")
            .file("src/workspace/plugin_focus.m")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("corvid_desktop_macos");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=UserNotifications");
    }
    if os == "windows" {
        embed_resource::compile_for(
            "../../assets/icons/app.rc",
            ["corvid-desktop"],
            embed_resource::NONE,
        )
        .manifest_required()
        .expect("compile Corvid Desktop icon");
    }
}
