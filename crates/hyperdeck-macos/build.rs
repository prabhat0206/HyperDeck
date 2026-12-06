fn main() {
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rerun-if-changed=src/pasteboard_shim.m");
        println!("cargo:rerun-if-changed=src/menubar_shim.m");
        println!("cargo:rerun-if-changed=src/dock_shim.m");
        println!("cargo:rerun-if-changed=src/theme_shim.m");
        println!("cargo:rerun-if-changed=src/wallpaper_shim.m");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=ServiceManagement");
        println!("cargo:rustc-link-lib=framework=IOKit");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
        println!("cargo:rustc-link-lib=framework=CoreAudio");
        println!("cargo:rustc-link-lib=framework=CoreMediaIO");
        println!("cargo:rustc-link-lib=framework=CoreGraphics");
        println!("cargo:rustc-link-lib=framework=ApplicationServices");
        println!("cargo:rustc-link-lib=framework=ImageIO");
        cc::Build::new()
            .file("src/pasteboard_shim.m")
            .file("src/menubar_shim.m")
            .file("src/dock_shim.m")
            .file("src/theme_shim.m")
            .file("src/wallpaper_shim.m")
            .flag("-fobjc-exceptions")
            .compile("pb_pasteboard_shim");
    }
}
