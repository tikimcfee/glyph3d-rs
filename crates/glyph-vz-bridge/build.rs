fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=include/vz_bridge.h");
    println!("cargo:rerun-if-changed=objc/vz_internal.h");
    println!("cargo:rerun-if-changed=objc/vm.m");
    println!("cargo:rerun-if-changed=objc/vsock.m");
    println!("cargo:rerun-if-changed=objc/guest_mem.m");
    println!("cargo:rerun-if-changed=objc/power.m");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    cc::Build::new()
        .include("include")
        .include("objc")
        .file("objc/vm.m")
        .file("objc/vsock.m")
        .file("objc/guest_mem.m")
        .file("objc/power.m")
        .flag("-fobjc-arc")
        .flag("-Wall")
        .flag("-Wextra")
        .flag("-Wno-unused-parameter")
        .compile("glyph_vz_bridge_objc");

    println!("cargo:rustc-link-lib=framework=Virtualization");
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=IOKit");
}
