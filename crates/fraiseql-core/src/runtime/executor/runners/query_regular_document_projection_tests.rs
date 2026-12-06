use super::*;
use crate::{
    graphql::{FieldSelection, selection_set::ProjectionKey},
    schema::{CompiledSchema, FieldDefinition, FieldType, LocaleConfig, TypeDefinition},
};

fn leaf(name: &str) -> FieldSelection {
    FieldSelection {
        name:          name.to_string(),
        alias:         None,
        arguments:     crate::graphql::Arguments::default(),
        nested_fields: Vec::new(),
        directives:    Vec::new(),
    }
}

/// The projection reads what a request can vary only through its key: built under one
/// key, it is the same SQL whatever locale the request around it runs in, so a kept
/// projection keyed by that key cannot be another request's.
#[tokio::test]
async fn a_document_projection_reads_the_request_only_through_its_key() {
    let mut schema = CompiledSchema::default();
    schema.types.push({
        let mut t = TypeDefinition::new("User", "v_user");
        let mut name = FieldDefinition::nullable("name", FieldType::String);
        name.localized = true;
        t.fields = vec![FieldDefinition::new("id", FieldType::Int), name];
        t
    });
    schema.locale = Some(
        LocaleConfig::new(
            "en-US",
            ["en-US", "fr-FR", "de-DE"].map(String::from).to_vec(),
            std::collections::BTreeMap::new(),
            Vec::new(),
        )
        .unwrap(),
    );
    let no_pages = crate::runtime::NestedPages::new(Some(1000), None, None);
    let projection = DocumentProjection {
        schema:          &schema,
        return_type:     "User",
        database:        crate::db::DatabaseType::PostgreSQL,
        projected_count: 2,
        decimals:        &crate::runtime::DecimalIndex::default(),
        pages:           &no_pages,
    };
    let key = ProjectionKey::new(Some(vec!["fr-FR".to_string(), "en-US".to_string()]), []);
    let fields = [leaf("id"), leaf("name")];
    let outside = projection.build(&fields, Vec::new(), &key).unwrap();
    for locale in ["de-DE", "en-US"] {
        let inside = crate::runtime::with_request_locale(locale, async {
            projection.build(&fields, Vec::new(), &key).unwrap()
        })
        .await;
        assert_eq!(
            inside.hint.projection_template, outside.hint.projection_template,
            "a projection built in {locale} read the request's locale around its key"
        );
    }
    assert!(
        outside.hint.projection_template.contains("'fr-FR'"),
        "{}",
        outside.hint.projection_template
    );
}
