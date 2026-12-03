//! Embedded `GameTest` test-instance resources.
//!
//! Test instances are datapack registry entries stored under
//! `data/<namespace>/test_instance/*.json`. They are separate from structure
//! templates: a test instance references a structure, but is not itself a
//! structure template and does not belong in [`crate::generation::structure::template::TemplateCache`].

/// Paths accepted for saved references to earlier names of the bundled fixtures.
pub const LEGACY_TEST_INSTANCE_ALIASES: [(&str, &str); 2] = [
    (
        "pumpkin:creeper_should_run_from_cat",
        "sculith:creeper_should_run_from_cat",
    ),
    (
        "pumpkin:summon_command_regression",
        "sculith:summon_command_regression",
    ),
];

/// Resolves an earlier bundled test-instance ID to its current ID.
#[must_use]
pub fn canonical_test_instance_alias(id: &str) -> Option<&'static str> {
    LEGACY_TEST_INSTANCE_ALIASES
        .into_iter()
        .find_map(|(legacy, canonical)| (id == legacy).then_some(canonical))
}

/// Returns the raw JSON for an embedded test instance.
///
/// `id` may be bare (`foo`) or namespaced (`minecraft:foo`, `sculith:foo`).
#[must_use]
pub fn json(id: &str) -> Option<&'static str> {
    sculith_data::test_instance::get_test_instance_json(id).or_else(|| {
        canonical_test_instance_alias(id)
            .and_then(sculith_data::test_instance::get_test_instance_json)
    })
}

/// Returns all embedded test-instance resource ids.
///
/// Names are fully qualified, for example `sculith:creeper_should_run_from_cat`.
#[must_use]
pub const fn all_names() -> &'static [&'static str] {
    sculith_data::test_instance::all_test_instance_names()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_test_instances_list_current_names_and_read_legacy_aliases() {
        for (legacy, current) in LEGACY_TEST_INSTANCE_ALIASES {
            assert!(all_names().contains(&current));
            assert!(!all_names().contains(&legacy));
            assert_eq!(json(legacy), json(current));
            assert!(json(current).is_some());
        }
        assert_eq!(json("pumpkin:other_test_instance"), None);
    }
}
