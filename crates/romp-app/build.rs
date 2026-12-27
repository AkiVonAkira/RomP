fn main() {
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_bundled_translations("translations")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/main.slint", config).expect("compile slint ui");
    println!("cargo:rerun-if-changed=translations");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    // `cfg(windows)` here would be about the computer that builds, and Linux builds the releases.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/icon.ico")
            .set("ProductName", "RomP")
            .set("FileDescription", "RomP")
            .compile()
            .expect("compile windows resources");
    }
}
