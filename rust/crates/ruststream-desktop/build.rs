fn main() {
    slint_build::compile("ui/app.slint").expect("Slint build failed");

    #[cfg(target_os = "windows")]
    {
        println!("cargo:rerun-if-changed=assets/icon.rc");
        println!("cargo:rerun-if-changed=assets/icon.ico");
        let out_dir = std::env::var("OUT_DIR").unwrap();
        let res_path = std::path::Path::new(&out_dir).join("icon.res");
        let status = std::process::Command::new("windres")
            .args([
                "-i",
                "assets/icon.rc",
                "-o",
                res_path.to_str().unwrap(),
                "-O",
                "coff",
                "--target=pe-x86-64",
            ])
            .status();
        if let Ok(s) = status {
            if s.success() {
                println!("cargo:rustc-link-arg={}", res_path.display());
            }
        }
    }
}
