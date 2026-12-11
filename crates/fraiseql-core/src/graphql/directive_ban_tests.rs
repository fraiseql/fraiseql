//! The clippy ban on a second place that decides `@skip`/`@include` still names the
//! evaluator.
//!
//! `.clippy.toml` bans the directive evaluator's entry points outside
//! `selection_set`, the one `CollectFields` every runner reads. A ban whose path stops
//! resolving is only a configuration warning, which `-D warnings` does not deny: move the
//! evaluator and every runner could decide the directives again. This test reads each
//! entry point's path from the compiler and checks the configuration bans that path.

#[test]
#[allow(clippy::disallowed_methods)] // Reason: names the banned items to read their paths; calls nothing
fn the_clippy_configuration_bans_each_entry_point_at_its_path() {
    use super::DirectiveEvaluator;

    let config = include_str!("../../../../.clippy.toml");
    for path in [
        std::any::type_name_of_val(&DirectiveEvaluator::evaluate_directives),
        std::any::type_name_of_val(&DirectiveEvaluator::evaluate_skip),
        std::any::type_name_of_val(&DirectiveEvaluator::evaluate_include),
        std::any::type_name_of_val(&DirectiveEvaluator::filter_selections),
    ] {
        assert!(
            config.contains(&format!("{{ path = \"{path}\", reason = ")),
            "`.clippy.toml` does not ban `{path}`"
        );
    }
}
