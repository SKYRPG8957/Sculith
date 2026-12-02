/// Creates a [`Vec<String>`] of examples from
/// the given string literals.
#[macro_export]
macro_rules! examples {
    ( $( $example:literal ),* ) => {
        vec! [
            $( $example.to_string(), )*
        ]
    };
}

pub use sculith_command::argument_types::*;

pub mod entity;
pub mod entity_anchor;
pub mod entity_selector;
pub mod function;
pub mod game_profile;
pub mod objective;
pub mod operation;
pub mod resource_key;
pub mod score_holder;
pub(crate) mod tag_name;
pub mod team;
pub mod template;
