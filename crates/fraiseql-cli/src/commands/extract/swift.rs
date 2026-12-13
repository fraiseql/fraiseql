use indexmap::IndexMap;
use regex::Regex;

use super::{
    ExtractedSchema, Language, Result, SchemaExtractor, map_primitive_type, map_type,
    parse_annotation_params, to_snake_case,
};
use crate::schema::intermediate::{
    IntermediateArgument, IntermediateField, IntermediateQuery, IntermediateType,
};

pub(super) struct SwiftExtractor;

impl SchemaExtractor for SwiftExtractor {
    fn extract(&self, source: &str) -> Result<ExtractedSchema> {
        let mut types = Vec::new();
        let mut queries = Vec::new();

        // @Type(sqlSource: "v_author") struct Author {
        let type_re = Regex::new(r"@Type\(([^)]*)\)\s*struct\s+(\w+)\s*\{")?;
        // @Query(...) func name(
        let query_re = Regex::new(r"@Query\(([^)]*)\)\s*func\s+(\w+)\s*\(")?;
        let field_re = Regex::new(r"^\s*let\s+(\w+)\s*:\s*(\w+\??)")?;

        let lines: Vec<&str> = source.lines().collect();

        for cap in type_re.captures_iter(source) {
            let params = parse_annotation_params(&cap[1]);
            let name = cap[2].to_string();

            #[allow(clippy::string_slice)]
            // Reason: the offset is a bound of a regex match on `source`
            let struct_line = source
                [..cap.get(0).expect("regex group 0 is always Some on a successful match").end()]
                .lines()
                .count()
                - 1;
            let mut fields = Vec::new();
            for line in lines.iter().skip(struct_line + 1) {
                let trimmed = line.trim();
                if trimmed == "}" {
                    break;
                }
                if let Some(fcap) = field_re.captures(line) {
                    let raw_name = &fcap[1];
                    let type_str = &fcap[2];
                    let field_name = to_snake_case(raw_name);
                    let (graphql_type, nullable) = map_type(Language::Swift, type_str);

                    fields.push(IntermediateField {
                        vector_config: None,
                        vector_distance: None,
                        name: field_name,
                        field_type: graphql_type,
                        nullable,
                        description: None,
                        directives: None,
                        // #1329: refusal-only on a field; `extract` never authors one.
                        function: None,
                        deprecated: None,
                        requires_scope: None,
                        on_deny: None,
                        authorize: None,
                        hierarchy: None,
                        unique: None,
                        localized: false,
                        scoped_like_parent: false,
                    });
                }
            }

            let description = params.get("description").cloned();
            types.push(IntermediateType {
                subscription_policy: None,
                periods: Vec::new(),
                sql_source: None,
                name,
                fields,
                description,
                implements: Vec::new(),
                requires_role: None,
                is_error: false,
                is_input: false,
                relay: false,
                embedded: false,
                subscribable_tables: None,
                subscribable_pre_image: false,
                // `extract` scrapes source text; no language has a relationship annotation for it
                // to find, and it already omits `inject_params` and `subscribable_tables` on the
                // same grounds. Authoring one goes through the SDK or `fraiseql.toml` (#1266).
                relationships: Vec::new(),
                inject_params: indexmap::IndexMap::new(),
            });
        }

        for cap in query_re.captures_iter(source) {
            let params = parse_annotation_params(&cap[1]);
            let name = cap[2].to_string();
            let return_type = params.get("returnType").cloned().unwrap_or_default();
            let returns_list = params.get("returnArray").is_some_and(|v| v == "true");
            let sql_source = params.get("sqlSource").cloned();

            let arguments = extract_swift_query_args(
                source,
                cap.get(0).expect("regex group 0 is always Some on a successful match").end(),
            );

            let expose = super::audience(&params, &name)?;

            queries.push(IntermediateQuery {
                count: false,
                name,
                return_type,
                returns_list,
                nullable: false,
                arguments,
                description: None,
                sql_source,
                sql_source_kind: fraiseql_core::schema::SourceKind::Relation,
                // `extract` scrapes source text and produces no `functions` section, so it
                // cannot produce the declaration a `function = "<name>"` binding must pair
                // with (#1329). Authoring a function-backed field goes through the SDK.
                function: None,
                auto_params: None,
                deprecated: None,
                jsonb_column: None,
                relay: false,
                inject: IndexMap::default(),
                exclude_inject_defaults: Vec::new(),
                read_routing: fraiseql_core::db::types::ReadRouting::default(),
                cache_ttl_seconds: None,
                additional_views: vec![],
                requires_role: None,
                expose,
                requires_actor: Vec::new(),
                relay_cursor_type: None,
                // `extract` scans SDK source text; it does not parse REST annotations.
                rest: None,
                rest_stream: false,
                // `extract` scrapes source text; the pagination-order override (#1303) is an
                // authoring decision, made through the SDK or `fraiseql.toml`. Absent, the
                // compiler derives the entity identity, which is the right answer here.
                pagination_order: None,
            });
        }

        Ok(ExtractedSchema { types, queries })
    }
}

pub(super) fn extract_swift_query_args(
    source: &str,
    fn_paren_start: usize,
) -> Vec<IntermediateArgument> {
    let mut args = Vec::new();
    #[allow(clippy::string_slice)] // Reason: the caller passes the end of a regex match on `source`
    let rest = &source[fn_paren_start..];
    let Some((sig, _)) = rest.split_once(')') else {
        return args;
    };

    // Swift: id: String
    let arg_re = Regex::new(r"(\w+)\s*:\s*(\w+)").expect("valid regex");
    for cap in arg_re.captures_iter(sig) {
        let name = cap[1].to_string();
        let type_str = &cap[2];
        let graphql_type = map_primitive_type(type_str);
        args.push(IntermediateArgument {
            name,
            arg_type: graphql_type,
            nullable: false,
            default: None,
            description: None,
            deprecated: None,
            localized: false,
            from_where: None,
        });
    }
    args
}
