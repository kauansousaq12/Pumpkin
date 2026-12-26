//! Refuses plugins built against another version of the plugin API.

use std::path::Path;

use crate::plugin::PluginInitError;

/// What the SDK puts before its hash, among the permissions of the plugin's metadata.
const PREFIX: &str = "abi:";

/// Takes the SDK's mark out of `permissions`, where it must never stay, and checks it.
pub fn take_abi(file: &Path, permissions: &mut Vec<String>) -> Result<(), PluginInitError> {
    let mut found = Vec::new();
    permissions.retain(|permission| {
        let mark = permission.strip_prefix(PREFIX);
        found.extend(mark.map(str::to_owned));
        mark.is_none()
    });
    let expected = env!("PUMPKIN_PLUGIN_ABI");
    if found.len() == 1 && found[0] == expected {
        return Ok(());
    }
    let short = |abi: &str| abi.chars().take(8).collect::<String>();
    Err(PluginInitError::AbiMismatch {
        file: file.display().to_string(),
        server: short(expected),
        plugin: match found.as_slice() {
            [] => "none".to_string(),
            all => all
                .iter()
                .map(|abi| short(abi))
                .collect::<Vec<_>>()
                .join(" and "),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    include!("../../pumpkin-plugin-wit/abi.rs");

    #[test]
    fn line_endings_do_not_change_the_hash() -> Result<(), Box<dyn std::error::Error>> {
        let hash_of = |text: &str| -> Result<String, std::io::Error> {
            let folder = tempfile::tempdir()?;
            std::fs::write(folder.path().join("event.wit"), text)?;
            plugin_abi(folder.path())
        };
        assert_eq!(hash_of("a\nb\n")?, hash_of("a\r\nb\r\n")?);
        assert_ne!(hash_of("a\nb\n")?, hash_of("a\nc\n")?);
        Ok(())
    }

    #[test]
    fn only_the_one_right_mark_is_accepted_and_it_is_never_a_permission() {
        let own = format!("{PREFIX}{}", env!("PUMPKIN_PLUGIN_ABI"));
        let other = format!("{PREFIX}0000000000000000");
        for (marks, accepted) in [
            (vec![own.clone()], true),
            (vec![], false),
            (vec![other.clone()], false),
            (vec![own.clone(), own.clone()], false),
            (vec![own, other], false),
        ] {
            let mut permissions = marks.clone();
            permissions.push("network".to_string());
            let result = take_abi(Path::new("plugins/base.wasm"), &mut permissions);
            assert_eq!(result.is_ok(), accepted, "{marks:?}");
            assert_eq!(permissions, ["network"]);
            if let Err(error) = result {
                let message = error.to_string();
                assert!(message.contains("base.wasm") && message.contains("recompile"));
            }
        }
    }
}
