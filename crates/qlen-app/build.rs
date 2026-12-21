fn main() {
    println!("cargo:rerun-if-changed=../../ui/index.html");
    println!("cargo:rerun-if-changed=../../ui/tokens.css");
    println!("cargo:rerun-if-changed=../../ui/app.css");
    println!("cargo:rerun-if-changed=../../ui/app.js");

    #[cfg(target_os = "windows")]
    {
        // WebView2LoaderStatic.lib references ETW symbols from advapi32 in release LTO builds.
        println!("cargo:rustc-link-lib=advapi32");

        let icon_path = "../../assets/icons/qlen.ico";
        println!("cargo:rerun-if-changed={icon_path}");
        if std::path::Path::new(icon_path).exists() {
            let mut res = winresource::WindowsResource::new();
            res.set_icon(icon_path);
            res.set("ProductName", "Qlen");
            res.set("FileDescription", "Qlen Zero-Copy Screen & Game Recorder");
            let _ = res.compile();
        }
    }
}
