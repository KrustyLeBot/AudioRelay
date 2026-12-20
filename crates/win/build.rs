// Embeds the application manifest (modern controls, DPI awareness) with the
// MSVC linker, and the icon resource. Nothing to do on other targets.
fn main() {
    println!("cargo:rerun-if-changed=AudioRelay.manifest");
    println!("cargo:rerun-if-changed=AudioRelay.rc");
    println!("cargo:rerun-if-changed=AudioRelay.ico");
    let target = std::env::var("TARGET").unwrap_or_default();
    if target.ends_with("windows-msvc") {
        let path = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("AudioRelay.manifest");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            path.display()
        );
        if std::env::var("HOST")
            .unwrap_or_default()
            .contains("windows")
        {
            embed_resource::compile("AudioRelay.rc", embed_resource::NONE)
                .manifest_optional()
                .unwrap();
        }
    }
}
