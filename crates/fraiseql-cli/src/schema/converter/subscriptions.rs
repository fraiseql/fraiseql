use anyhow::Result;
use fraiseql_core::{
    schema::{SubscriptionDefinition, SubscriptionFilter, filter_path},
    utils::config_diagnostic::DiagnosticCode,
};

use super::{DeclaredTypeNames, SchemaConverter, found};
use crate::schema::intermediate::IntermediateSubscription;

impl SchemaConverter {
    pub(super) fn convert_subscription(
        intermediate: IntermediateSubscription,
        declared: &DeclaredTypeNames,
    ) -> Result<SubscriptionDefinition> {
        let name = intermediate.name;
        let mut found = Vec::new();
        let arguments = found::each(
            &mut found,
            "arguments",
            intermediate.arguments.into_iter().enumerate(),
            |a| Self::convert_argument(a, declared),
        )?;

        // Convert filter conditions to SubscriptionFilter. Each path is written as the JSON
        // pointer every runtime reader reads alike, whichever spelling the author used
        // (`$.id`, `id`, `/id`).
        let filter_found = found.len();
        let filter = intermediate
            .filter
            .map(|f| {
                let argument_paths = found::each(
                    &mut found,
                    "filter.conditions",
                    f.conditions.into_iter().enumerate(),
                    |c| {
                        let path = filter_path::to_pointer(&c.path).map_err(|e| {
                            found::refusal(
                                DiagnosticCode::InvalidValue,
                                "path",
                                format!(
                                    "subscription '{name}' filters argument '{}' by {e}",
                                    c.argument
                                ),
                            )
                        })?;
                        Ok((c.argument, path))
                    },
                )?
                .into_iter()
                .collect();
                Ok::<_, anyhow::Error>(SubscriptionFilter {
                    argument_paths,
                    static_filters: Vec::new(),
                })
            })
            .transpose()?;
        let filter_converted = found.len() == filter_found;

        // Convert deprecation
        let deprecation = intermediate
            .deprecated
            .map(|d| fraiseql_core::schema::DeprecationInfo { reason: d.reason });

        let subscription = SubscriptionDefinition {
            name,
            return_type: intermediate.return_type,
            arguments,
            description: intermediate.description,
            topic: intermediate.topic,
            filter,
            fields: intermediate.fields,
            filter_fields: Vec::new(),
            deprecation,
        };

        // Resolve every filter reference against the subscription's own declared
        // arguments, where the two facts sit side by side (#1262). Accepted, the
        // reference is not merely inert: the runtime skips a condition whose variable is
        // absent — that is how an unsupplied optional argument behaves — so the filter
        // fails **open** and the subscription delivers every event on its topic. Same
        // shape as `vector_distance`, where a dangling field reference is already a
        // compile error.
        if filter_converted {
            if let Some(violation) = subscription.filter_violation() {
                found.push(crate::diagnostic::Diagnostic::error(
                    DiagnosticCode::InvalidValue,
                    "filter",
                    violation,
                ));
            }
        }
        found::unless_found(found)?;

        Ok(subscription)
    }
}
