fn main() {
    // Widget style is fixed at compile time: native-looking per target OS.
    // FFUI_SLINT_STYLE overrides it (e.g. to try `material` on Linux).
    let default = match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => "cupertino",
        _ => "fluent",
    };
    let style = std::env::var("FFUI_SLINT_STYLE").unwrap_or_else(|_| default.to_string());
    println!("cargo:rerun-if-env-changed=FFUI_SLINT_STYLE");
    println!("cargo:rustc-env=FFUI_SLINT_STYLE={style}");
    slint_build::compile_with_config(
        "ui/main.slint",
        slint_build::CompilerConfiguration::new().with_style(style),
    )
    .expect("compile ui/main.slint");
}
