//! Embeds the application icon and version info into pencilbridge.exe on Windows.

fn main() {
    println!("cargo:rerun-if-changed=pencilbridge.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("pencilbridge.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("failed to compile Windows resources (pencilbridge.rc)");
    }
}
