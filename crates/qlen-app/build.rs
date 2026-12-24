fn main() {
    #[cfg(target_os = "windows")]
    {
        // WebView2LoaderStatic.lib references ETW symbols from advapi32 in release LTO builds.
        println!("cargo:rustc-link-lib=advapi32");

        // Loaded on first use. An idle Qlen does not need them, and Windows N has no mf*.dll, which
        // must not stop Qlen from starting (see `check_media_parts`).
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            println!("cargo:rustc-link-arg-bins=delayimp.lib");
            for dll in [
                "mfplat.dll",
                "mfreadwrite.dll",
                "d3d11.dll",
                "dxgi.dll",
                "d3dcompiler_47.dll",
                "mmdevapi.dll",
                "propsys.dll",
            ] {
                println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}");
            }
        }

        let icon_path = "../../assets/icons/qlen.ico";
        println!("cargo:rerun-if-changed={icon_path}");

        let mut res = winresource::WindowsResource::new();
        if std::path::Path::new(icon_path).exists() {
            res.set_icon(icon_path);
        }
        res.set("ProductName", "Qlen");
        res.set("FileDescription", "Qlen Zero-Copy Screen & Game Recorder");
        let manifest = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="@VERSION@.0" processorArchitecture="*" name="Qlen" type="win32"/>
  <description>Qlen Zero-Copy Screen &amp; Game Recorder</description>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <!-- The setup dialogs need version 6. -->
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <!-- Windows 10 and Windows 11 -->
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>"#;
        res.set_manifest(&manifest.replace("@VERSION@", env!("CARGO_PKG_VERSION")));
        let _ = res.compile();
    }
}
