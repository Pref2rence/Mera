use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=binaries");

    let target_triple = std::env::var("TARGET").expect("Cargo sets TARGET for build scripts");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS")
        .expect("Cargo sets CARGO_CFG_TARGET_OS for build scripts");
    let ext = if target_os == "windows" { ".exe" } else { "" };
    let sidecar = format!("binaries/text-mod-{target_triple}{ext}");

    // Under Cargo >= 1.100, `OUT_DIR` sits one level deeper (`target/<profile>/build/<pkg>/<hash>/out`),
    // so `tauri-build`'s 3-parent walk resolves to `target/<profile>/build/`, which collides with
    // the workspace crate's `build/text-mod/` artifact directory when copying the sidecar binary.
    let sidecar_target_collides_with_build_dir = std::env::var_os("OUT_DIR")
        .map(std::path::PathBuf::from)
        .and_then(|out_dir| {
            out_dir
                .parent()?
                .parent()?
                .parent()
                .map(|dir| dir.join(format!("text-mod{ext}")).is_dir())
        })
        .unwrap_or(false);

    if (!Path::new(&sidecar).is_file() || sidecar_target_collides_with_build_dir)
        && std::env::var_os("TAURI_CONFIG").is_none()
    {
        // SAFETY: build.rs executes single-threaded here before tauri_build::build() runs,
        // so mutating the process environment does not race with other threads.
        unsafe {
            std::env::set_var("TAURI_CONFIG", r#"{"bundle":{"externalBin":null}}"#);
        }
    }

    tauri_build::build()
}
