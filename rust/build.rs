fn main() {
    slint_build::compile_with_config(
        "src/ui.slint",
        slint_build::CompilerConfiguration::new().with_edition((1, 19)),
    )
    .unwrap();
}
