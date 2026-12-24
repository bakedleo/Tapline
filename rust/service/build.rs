fn main() {
    winresource::WindowsResource::new()
        .set_icon("../app/ui/assets/Tapline.ico")
        // (Task Manager shows it as the name)
        .set("FileDescription", "Tapline AirPlay Receiver")
        .set("ProductName", "Tapline")
        .set("CompanyName", "Zehner Software")
        // below those of 0.1.x, see app/build.rs
        .set("FileVersion", "0.1.0.0")
        .set_version_info(winresource::VersionInfo::FILEVERSION, 1 << 32)
        .compile()
        .expect("the icon and the version of the program");
}
