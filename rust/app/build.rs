fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("the user interface compiles");
    winresource::WindowsResource::new()
        .set_icon("ui/assets/Tapline.ico")
        .set("FileDescription", "Tapline (Rust test version)")
        .set("ProductName", "Tapline")
        .compile()
        .expect("the icon and the version of the program");
}
