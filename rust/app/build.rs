fn main() {
    // Windows N doesn't have this one: it's only loaded for a video, so that everything else works there
    println!("cargo:rustc-link-arg-bins=/DELAYLOAD:mfplat.dll");
    println!("cargo:rustc-link-arg-bins=delayimp.lib");
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("the user interface compiles");
    let is_release = std::env::var_os("CARGO_FEATURE_UPDATES").is_some();
    let description = if is_release { "Tapline" } else { "Tapline (test version)" };
    winresource::WindowsResource::new()
        .set_icon("ui/assets/Tapline.ico")
        .set("FileDescription", description)
        .set("ProductName", "Tapline")
        .set("CompanyName", "Zehner Software")
        .set("LegalCopyright", "Zehner Software, GPL-3.0")
        .set("InternalName", "Tapline")
        .set("OriginalFilename", "Tapline.exe")
        // Windows Installer doesn't put an older file in the place of a newer one: with a version below
        // those of 0.1.x its installers can bring them back
        .set("FileVersion", "0.1.0.0")
        .set_version_info(winresource::VersionInfo::FILEVERSION, 1 << 32)
        .compile()
        .expect("the icon and the version of the program");
}
