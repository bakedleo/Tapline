fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("the user interface compiles");
    winresource::WindowsResource::new()
        .set_icon("ui/assets/Tapline.ico")
        .set("FileDescription", "Tapline (Rust test version)")
        .set("ProductName", "Tapline")
        .set("CompanyName", "Zehner Software")
        // Windows Installer doesn't put an older file in the place of a newer one: with a version below
        // those of 0.1.x its installers can bring them back
        .set("FileVersion", "0.1.0.0")
        .set_version_info(winresource::VersionInfo::FILEVERSION, 1 << 32)
        .compile()
        .expect("the icon and the version of the program");
}
