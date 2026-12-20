fn main() {
    #[cfg(target_os = "windows")]
    {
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
