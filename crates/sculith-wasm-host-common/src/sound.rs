//! Conversion shared by the stable and experimental sound imports.

use sculith_data::sound::Sound;

/// WIT uses the registry order. Its kebab-case spellings lose the distinction
/// between a namespace path's dots and underscores, so never parse Debug text.
///
/// # Errors
/// Returns an error for an index outside this server's registry.
pub fn from_index(index: usize) -> wasmtime::Result<Sound> {
    Sound::slice()
        .get(index)
        .copied()
        .ok_or_else(|| wasmtime::Error::msg(format!("Unknown sound index: {index}")))
}

/// Only an absent WIT selector can request stopping every sound.
///
/// # Errors
/// A bad selector must not be widened to a category or global stop.
pub fn stop_name(index: Option<usize>) -> wasmtime::Result<Option<String>> {
    Ok(index
        .map(from_index)
        .transpose()?
        .map(|sound| format!("minecraft:{}", sound.to_name())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_wit_sound_tables_follow_the_registry() {
        for wit in [
            include_str!("../../sculith-plugin-wit/v0.1/sounds.wit"),
            include_str!("../../sculith-plugin-wit/v0.2/sounds.wit"),
        ] {
            let entries = wit
                .lines()
                .map(str::trim)
                .skip_while(|line| *line != "enum sound {")
                .skip(1)
                .take_while(|line| *line != "}")
                .map(|line| line.trim_end_matches(','));
            assert!(
                entries.eq(Sound::NAMES
                    .iter()
                    .map(|name| name.replace(['.', '_'], "-")))
            );
        }
    }

    #[test]
    fn invalid_sound_is_never_a_global_stop() -> wasmtime::Result<()> {
        assert_eq!(stop_name(None)?, None);
        assert!(stop_name(Some(Sound::slice().len())).is_err());
        assert!(stop_name(Some(usize::MAX)).is_err());
        Ok(())
    }
}
