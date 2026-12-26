// Included by the build scripts of the host and of the SDK, so that both name the plugin API
// the same way. A plugin built against other `.wit` files is refused when it is loaded: a
// function it never imports may still have changed the meaning of a value it receives.

/// FNV-1a of every `.wit` file in `wit_dir`, in name order. Carriage returns are skipped,
/// so a checkout with Windows line endings gives the same answer.
fn plugin_abi(wit_dir: &std::path::Path) -> std::io::Result<String> {
    let mut files = std::fs::read_dir(wit_dir)?
        .map(|entry| Ok(entry?.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    files.retain(|file| file.extension().is_some_and(|ext| ext == "wit"));
    files.sort();
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for file in files {
        let name = file.file_name().unwrap_or_default().as_encoded_bytes().to_vec();
        for byte in name.into_iter().chain([0]).chain(std::fs::read(&file)?) {
            if byte != b'\r' {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        }
    }
    Ok(format!("{hash:016x}"))
}
