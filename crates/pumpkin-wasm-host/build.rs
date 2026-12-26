include!("../pumpkin-plugin-wit/abi.rs");

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let wit = std::path::Path::new("../pumpkin-plugin-wit/v0.2");
    println!("cargo:rerun-if-changed={}", wit.display());
    println!("cargo:rerun-if-changed=../pumpkin-plugin-wit/abi.rs");
    println!("cargo:rustc-env=PUMPKIN_PLUGIN_ABI={}", plugin_abi(wit)?);
    pumpkin_api_compiler::prepare_bindings()
}
