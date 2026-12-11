//! The executable document a request sends, read once into fraiseql's own model.
//!
//! [`parse`](crate::graphql::document::parse) is the only code that reads a parser's tree.
//! Everything downstream (the operation selection of § 6.1, the depth, complexity and cost
//! estimates, the introspection policy, the subscription root, the matcher) reads a
//! [`Document`](crate::graphql::document::Document) of fraiseql's types, so the parser is one
//! module's concern.
//!
//! The parser is `apollo-parser`, chosen for keeping a document as written: an object
//! literal's keys stay in the order written (#1567), so an object answers as the same object
//! passed as a variable does, and a key written twice is seen, and refused (§ 5.6.3). It is also
//! error-resilient by design: a fuzz campaign seeded with every input that panicked the
//! parsers measured against it (graphql-parser 0.4 on a block string indented with U+00A0,
//! #976; cynic-parser 0.11 on the same, on an integer literal beyond `i64` and on a NUL in a
//! block string) ran 8.3 million inputs without a panic.

use std::collections::HashMap;

use apollo_parser::cst::{self, CstNode as _};

use crate::graphql::{
    types::{
        Arguments, Directive, FieldSelection, FragmentDefinition, Fragments, GraphQLArgument,
        GraphQLType,
    },
    value_json::{self, LiteralError},
};

/// The deepest nesting the parser follows before refusing a document, rather than recursing
/// further. Far above any real selection set: the depth limit of the request validator is
/// what refuses a deep query, with its own message.
const RECURSION_LIMIT: usize = 500;

/// An executable document: its operations and fragments, in document order.
#[derive(Debug, Clone)]
pub struct Document {
    /// Every operation the document defines.
    pub operations:    Vec<Operation>,
    /// Every fragment the document defines, each name once.
    pub fragments:     Fragments,
    /// The request validator's score, once a request computed one that no variable
    /// decided: a document the executor's cache shares is then scored once.
    pub(super) scored: std::sync::OnceLock<super::complexity::Scored>,
}

/// The kind of an operation (§ 2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationKind {
    /// `query`, or a bare selection set.
    Query,
    /// `mutation`.
    Mutation,
    /// `subscription`.
    Subscription,
}

impl OperationKind {
    /// The keyword that introduces the operation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Mutation => "mutation",
            Self::Subscription => "subscription",
        }
    }
}

/// One operation of a document.
#[derive(Debug, Clone)]
pub struct Operation {
    /// Its kind.
    pub kind:       OperationKind,
    /// Its name; `None` for an anonymous operation.
    pub name:       Option<String>,
    /// Its variable definitions, in order.
    pub variables:  Vec<crate::graphql::types::VariableDefinition>,
    /// The directives on the operation itself.
    pub directives: Vec<Directive>,
    /// Its selection set.
    pub selections: Vec<FieldSelection>,
}

/// Why a document was refused, with where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentError {
    message: String,
    invalid: bool,
}

impl DocumentError {
    const fn syntax(message: String) -> Self {
        Self {
            message,
            invalid: false,
        }
    }

    /// Whether the document parses and is refused for breaking a validation rule
    /// (GraphQL § 5), rather than for not parsing. The client sees a validation error
    /// for the first and a parse error for the second.
    #[must_use]
    pub const fn is_invalid(&self) -> bool {
        self.invalid
    }
}

impl std::fmt::Display for DocumentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// `source`'s syntax tree, refused at its first syntax error: the workspace's one GraphQL
/// parse, read by [`parse`] and by [`page_streamed_root`], which rewrites the text it spans.
fn syntax_tree(source: &str, at: &Locator<'_>) -> Result<apollo_parser::SyntaxTree, DocumentError> {
    #[allow(clippy::disallowed_types)] // Reason: the workspace's one GraphQL parse site
    let tree = apollo_parser::Parser::new(source).recursion_limit(RECURSION_LIMIT).parse();
    if let Some(error) = tree.errors().next() {
        return Err(at.error(error.index(), &readable(error.message())));
    }
    Ok(tree)
}

/// Read `source` as an executable document.
///
/// # Errors
///
/// [`DocumentError`] naming the line and column of the first syntax error, of a type-system
/// definition (a request may hold only operations and fragments), of a literal that cannot be
/// read (an integer beyond `i64`, a number beyond `f64`, an input object naming a key twice, a
/// value nesting deeper than [`value_json::MAX_DEPTH`]), or of a node the parser left
/// incomplete.
pub fn parse(source: &str) -> Result<Document, DocumentError> {
    let at = Locator::new(source);
    let tree = syntax_tree(source, &at)?;
    let mut document = Document {
        operations: Vec::new(),
        fragments:  Fragments::default(),
        scored:     std::sync::OnceLock::new(),
    };
    let reader = Reader { at: &at };
    let mut fragment_offsets: HashMap<String, usize> = HashMap::new();
    for definition in tree.document().definitions() {
        match definition {
            cst::Definition::OperationDefinition(op) => {
                document.operations.push(reader.operation(&op)?);
            },
            cst::Definition::FragmentDefinition(fragment) => {
                // § 5.5.1.1: a name defined twice is refused, never resolved to either.
                let here = offset(fragment.syntax());
                let read = reader.fragment(&fragment)?;
                let name = read.name.clone();
                document.fragments.try_push(read).map_err(|e| {
                    let first = fragment_offsets.get(&e.name).copied().unwrap_or(here);
                    at.invalid(&[first, here], &format!("{e} (GraphQL § 5.5.1.1)"))
                })?;
                fragment_offsets.insert(name, here);
            },
            other => {
                let text = other.syntax().text().to_string();
                let head = text.split(['{', '(', '\n']).next().unwrap_or("").trim().to_string();
                return Err(at.invalid(
                    &[offset(other.syntax())],
                    &format!(
                        "`{head}` is a type-system definition; a request document holds \
                     operations and fragments only (GraphQL § 5.1.1)"
                    ),
                ));
            },
        }
    }
    Ok(document)
}

/// `source` with its streamed root field paged by two variables the operation declares:
/// `$limit: Int` and `$offset: Int`, written as that field's `limit` and `offset`.
///
/// A root field's arguments are the ones its document writes (§ 6.4.1), so a delivery that
/// pages a root field batch by batch states its paging in the document, once, and binds
/// each batch's bounds as those two variables. An inline `limit` or `offset` the field
/// already writes is replaced: the caller has read it as the delivery's own bounds. A
/// variable only the replaced arguments referenced is no longer declared, as a variable the
/// operation does not use may not be (§ 5.8.4).
///
/// The field is the root selection of the operation `operation_name` names (the only one
/// when `None`) whose response key is `response_key` and which carries `@stream`.
///
/// # Errors
///
/// [`DocumentError`] when `source` does not parse, when no operation or no such root field
/// is found, or when the operation already declares a `$limit` or `$offset`.
pub fn page_streamed_root(
    source: &str,
    operation_name: Option<&str>,
    response_key: &str,
) -> Result<String, DocumentError> {
    let at = Locator::new(source);
    let tree = syntax_tree(source, &at)?;
    let named = |op: &cst::OperationDefinition| op.name().map(|n| n.text().to_string());
    let mut operations = tree.document().definitions().filter_map(|d| match d {
        cst::Definition::OperationDefinition(op) => Some(op),
        _ => None,
    });
    let op = match operation_name {
        Some(name) => operations.find(|op| named(op).as_deref() == Some(name)),
        None => operations.next().filter(|_| operations.next().is_none()),
    }
    .ok_or_else(|| DocumentError::syntax("no single operation to page".to_string()))?;

    let declared = op
        .variable_definitions()
        .into_iter()
        .flat_map(|defs| defs.variable_definitions())
        .filter_map(|def| def.variable().and_then(|v| v.name()).map(|n| n.text().to_string()));
    for name in declared {
        if name == "limit" || name == "offset" {
            return Err(at.error(offset(op.syntax()), &format!("`${name}` is already declared")));
        }
    }

    let field = op
        .selection_set()
        .into_iter()
        .flat_map(|set| set.selections())
        .filter_map(|selection| match selection {
            cst::Selection::Field(field) => Some(field),
            _ => None,
        })
        .find(|field| {
            let key = field
                .alias()
                .and_then(|a| a.name())
                .or_else(|| field.name())
                .map(|n| n.text().to_string());
            let streams = field
                .directives()
                .into_iter()
                .flat_map(|d| d.directives())
                .any(|d| d.name().is_some_and(|n| n.text() == "stream"));
            key.as_deref() == Some(response_key) && streams
        })
        .ok_or_else(|| DocumentError::syntax(format!("no streamed root field `{response_key}`")))?;

    // Edits as (byte range, replacement), applied from the end of the document backwards so
    // each range still addresses the source as written.
    let mut edits: Vec<(std::ops::Range<usize>, &str)> = Vec::new();
    let end = |node: &apollo_parser::SyntaxNode| usize::from(node.text_range().end());
    let field_name = field
        .name()
        .ok_or_else(|| at.error(offset(field.syntax()), "incomplete field"))?;
    let variables_in = |node: &apollo_parser::SyntaxNode| -> Vec<(String, usize)> {
        node.descendants()
            .filter_map(cst::Variable::cast)
            .filter_map(|v| v.name().map(|n| (n.text().to_string(), offset(v.syntax()))))
            .collect()
    };
    let range_of = |node: &apollo_parser::SyntaxNode| {
        let range = node.text_range();
        usize::from(range.start())..usize::from(range.end())
    };
    let mut removed: Vec<std::ops::Range<usize>> = Vec::new();
    if let Some(arguments) = field.arguments() {
        for argument in arguments.arguments() {
            if argument.name().is_some_and(|n| matches!(n.text().as_str(), "limit" | "offset")) {
                removed.push(range_of(argument.syntax()));
                edits.push((range_of(argument.syntax()), ""));
            }
        }
        let close = arguments
            .r_paren_token()
            .ok_or_else(|| at.error(offset(arguments.syntax()), "incomplete arguments"))?;
        let at_close = usize::from(close.text_range().start());
        edits.push((at_close..at_close, " limit: $limit, offset: $offset"));
    } else {
        let after = end(field_name.syntax());
        edits.push((after..after, "(limit: $limit, offset: $offset)"));
    }
    // The variables the operation still references once the replaced arguments are gone: in
    // its selection set and directives, and in the document's fragments, which it may spread.
    let replaced: Vec<String> = removed
        .iter()
        .flat_map(|range| {
            variables_in(op.syntax()).into_iter().filter(move |(_, at)| range.contains(at))
        })
        .map(|(name, _)| name)
        .collect();
    let mut referenced: Vec<String> = Vec::new();
    for node in op
        .selection_set()
        .map(|set| set.syntax().clone())
        .into_iter()
        .chain(op.directives().map(|d| d.syntax().clone()))
        .chain(tree.document().definitions().filter_map(|d| match d {
            cst::Definition::FragmentDefinition(f) => Some(f.syntax().clone()),
            _ => None,
        }))
    {
        referenced.extend(
            variables_in(&node)
                .into_iter()
                .filter(|(_, at)| !removed.iter().any(|range| range.contains(at)))
                .map(|(name, _)| name),
        );
    }
    for definition in op.variable_definitions().into_iter().flat_map(|d| d.variable_definitions()) {
        let name = definition.variable().and_then(|v| v.name()).map(|n| n.text().to_string());
        if name.is_some_and(|name| replaced.contains(&name) && !referenced.contains(&name)) {
            edits.push((range_of(definition.syntax()), ""));
        }
    }
    if let Some(definitions) = op.variable_definitions() {
        let close = definitions
            .r_paren_token()
            .ok_or_else(|| at.error(offset(definitions.syntax()), "incomplete variables"))?;
        let at_close = usize::from(close.text_range().start());
        edits.push((at_close..at_close, " $limit: Int, $offset: Int"));
    } else if let Some(name) = op.name() {
        let after = end(name.syntax());
        edits.push((after..after, "($limit: Int, $offset: Int)"));
    } else if let Some(kind) = op.operation_type() {
        let after = end(kind.syntax());
        edits.push((after..after, "($limit: Int, $offset: Int)"));
    } else {
        let start = offset(op.syntax());
        edits.push((start..start, "query($limit: Int, $offset: Int) "));
    }

    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut paged = source.to_string();
    for (range, text) in edits {
        paged.replace_range(range, text);
    }
    Ok(paged)
}

/// A parser message in the characters an author writes: the parser names a missing token by
/// its kind (`expected R_CURLY, got EOF`).
fn readable(message: &str) -> String {
    const TOKENS: [(&str, &str); 14] = [
        ("BANG", "!"),
        ("L_PAREN", "("),
        ("R_PAREN", ")"),
        ("L_CURLY", "{"),
        ("R_CURLY", "}"),
        ("L_BRACK", "["),
        ("R_BRACK", "]"),
        ("AT", "@"),
        ("DOLLAR", "$"),
        ("AMP", "&"),
        ("PIPE", "|"),
        ("SPREAD", "..."),
        ("EQ", "="),
        ("COLON", ":"),
    ];
    let Some((expected, got)) =
        message.strip_prefix("expected ").and_then(|rest| rest.split_once(", got "))
    else {
        return message.to_string();
    };
    let expected = TOKENS.iter().find(|(kind, _)| *kind == expected).map_or_else(
        || expected.to_lowercase().replace('_', " "),
        |(_, token)| format!("`{token}`"),
    );
    let got = if got == "EOF" {
        "the end of the document".to_string()
    } else {
        format!("`{got}`")
    };
    format!("expected {expected}, found {got}")
}

/// Byte offset → `line:column`, both 1-based, the column counted in characters.
struct Locator<'s> {
    source: &'s str,
}

impl<'s> Locator<'s> {
    const fn new(source: &'s str) -> Self {
        Self { source }
    }

    fn position(&self, offset: usize) -> (usize, usize) {
        let before = self.source.get(..offset).unwrap_or(self.source);
        let line = before.matches('\n').count() + 1;
        let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
        (line, column)
    }

    fn error(&self, offset: usize, message: &str) -> DocumentError {
        let (line, column) = self.position(offset);
        DocumentError::syntax(format!("{message} at {line}:{column}"))
    }

    /// A refusal of a document that parses, naming every place `message` concerns: both
    /// occurrences of a name written twice, in the order they were written.
    fn invalid(&self, offsets: &[usize], message: &str) -> DocumentError {
        let places = offsets
            .iter()
            .map(|&offset| {
                let (line, column) = self.position(offset);
                format!("{line}:{column}")
            })
            .collect::<Vec<_>>()
            .join(" and ");
        DocumentError {
            message: format!("{message} at {places}"),
            invalid: true,
        }
    }
}

fn offset(node: &apollo_parser::SyntaxNode) -> usize {
    usize::from(node.text_range().start())
}

/// Reads the nodes of a tree the parser reported no error for. Every child the grammar
/// requires is then present; one that is not is refused rather than unwrapped.
struct Reader<'a, 's> {
    at: &'a Locator<'s>,
}

impl Reader<'_, '_> {
    fn incomplete(&self, node: &apollo_parser::SyntaxNode, what: &str) -> DocumentError {
        self.at.error(offset(node), &format!("incomplete {what}"))
    }

    fn name(
        &self,
        name: Option<cst::Name>,
        parent: &apollo_parser::SyntaxNode,
        what: &str,
    ) -> Result<String, DocumentError> {
        name.map(|n| n.text().to_string()).ok_or_else(|| self.incomplete(parent, what))
    }

    fn operation(&self, op: &cst::OperationDefinition) -> Result<Operation, DocumentError> {
        // A bare selection set has no operation type, and is a query.
        let kind = match op.operation_type() {
            Some(t) if t.mutation_token().is_some() => OperationKind::Mutation,
            Some(t) if t.subscription_token().is_some() => OperationKind::Subscription,
            _ => OperationKind::Query,
        };
        let variables = op
            .variable_definitions()
            .into_iter()
            .flat_map(|defs| defs.variable_definitions())
            .map(|def| self.variable(&def))
            .collect::<Result<_, _>>()?;
        Ok(Operation {
            kind,
            name: op.name().map(|n| n.text().to_string()),
            variables,
            directives: self.directives(op.directives())?,
            selections: self.selection_set(op.selection_set())?,
        })
    }

    fn fragment(&self, f: &cst::FragmentDefinition) -> Result<FragmentDefinition, DocumentError> {
        let name = self.name(f.fragment_name().and_then(|n| n.name()), f.syntax(), "fragment")?;
        let type_condition = self.name(
            f.type_condition().and_then(|t| t.named_type()).and_then(|t| t.name()),
            f.syntax(),
            "fragment type condition",
        )?;
        // Nothing reads a fragment definition's directives; they are held to § 5.4.2 all the
        // same, as every directive in the document is.
        self.directives(f.directives())?;
        let selections = self.selection_set(f.selection_set())?;
        let fragment_spreads = spreads(&selections);
        Ok(FragmentDefinition {
            name,
            type_condition,
            selections,
            fragment_spreads,
        })
    }

    fn variable(
        &self,
        def: &cst::VariableDefinition,
    ) -> Result<crate::graphql::types::VariableDefinition, DocumentError> {
        let name =
            self.name(def.variable().and_then(|v| v.name()), def.syntax(), "variable definition")?;
        let ty = def.ty().ok_or_else(|| self.incomplete(def.syntax(), "variable type"))?;
        // As a fragment definition's: unread, and held to § 5.4.2.
        self.directives(def.directives())?;
        let default_value = match def.default_value() {
            None => None,
            Some(default) => {
                let value = default
                    .value()
                    .ok_or_else(|| self.incomplete(default.syntax(), "default value"))?;
                Some(self.literal(&value)?)
            },
        };
        Ok(crate::graphql::types::VariableDefinition {
            name,
            var_type: self.graphql_type(&ty)?,
            default_value,
        })
    }

    fn graphql_type(&self, ty: &cst::Type) -> Result<GraphQLType, DocumentError> {
        match ty {
            cst::Type::NamedType(named) => Ok(GraphQLType {
                name:          self.name(named.name(), named.syntax(), "type")?,
                nullable:      true,
                list:          false,
                list_nullable: false,
            }),
            cst::Type::ListType(list) => {
                let inner = list.ty().ok_or_else(|| self.incomplete(list.syntax(), "list type"))?;
                let item = self.graphql_type(&inner)?;
                // The item's own `!` stays in the name: `[ID!]` and `[ID]` are different types,
                // and every reader of the name (value coercion, § 5.8.5) has to tell them apart.
                let bang = if item.nullable { "" } else { "!" };
                Ok(GraphQLType {
                    name:          format!("[{}{bang}]", item.name),
                    nullable:      true,
                    list:          true,
                    list_nullable: item.nullable,
                })
            },
            cst::Type::NonNullType(non_null) => {
                let mut parsed = match (non_null.named_type(), non_null.list_type()) {
                    (Some(named), _) => self.graphql_type(&cst::Type::NamedType(named))?,
                    (None, Some(list)) => self.graphql_type(&cst::Type::ListType(list))?,
                    (None, None) => return Err(self.incomplete(non_null.syntax(), "type")),
                };
                parsed.nullable = false;
                Ok(parsed)
            },
        }
    }

    fn selection_set(
        &self,
        set: Option<cst::SelectionSet>,
    ) -> Result<Vec<FieldSelection>, DocumentError> {
        let mut fields = Vec::new();
        for selection in set.into_iter().flat_map(|set| set.selections()) {
            // An inline fragment with no type condition selects on the enclosing type, always
            // (§ 2.8.2): its fields are the set's own, under its directives. Spliced here, every
            // reader of the document meets them as fields, as it would written out.
            if let cst::Selection::InlineFragment(inline) = &selection {
                if inline.type_condition().is_none() {
                    let directives = self.directives(inline.directives())?;
                    let start = fields.len();
                    fields.extend(self.selection_set(inline.selection_set())?);
                    for field in &mut fields[start..] {
                        field.inherit_directives(&directives);
                    }
                    continue;
                }
            }
            fields.push(self.selection(&selection)?);
        }
        Ok(fields)
    }

    fn selection(&self, selection: &cst::Selection) -> Result<FieldSelection, DocumentError> {
        Ok(match selection {
            cst::Selection::Field(field) => {
                let name = self.name(field.name(), field.syntax(), "field")?;
                FieldSelection {
                    alias: field.alias().and_then(|a| a.name()).map(|n| n.text().to_string()),
                    arguments: self.arguments(field.arguments(), &name)?,
                    nested_fields: self.selection_set(field.selection_set())?,
                    directives: self.directives(field.directives())?,
                    name,
                }
            },
            // A spread is a field named `...<fragment>`, resolved by the fragment resolver.
            cst::Selection::FragmentSpread(spread) => FieldSelection {
                name:          format!(
                    "...{}",
                    self.name(
                        spread.fragment_name().and_then(|n| n.name()),
                        spread.syntax(),
                        "fragment spread"
                    )?
                ),
                alias:         None,
                arguments:     Arguments::default(),
                nested_fields: Vec::new(),
                directives:    self.directives(spread.directives())?,
            },
            // A typed inline fragment is a field named `...on <type>`; an untyped one never
            // reaches here, spliced into its set by `selection_set`.
            cst::Selection::InlineFragment(inline) => FieldSelection {
                name:          format!(
                    "...on {}",
                    inline
                        .type_condition()
                        .and_then(|t| t.named_type())
                        .and_then(|t| t.name())
                        .map_or_default(|n| n.text().to_string())
                ),
                alias:         None,
                arguments:     Arguments::default(),
                nested_fields: self.selection_set(inline.selection_set())?,
                directives:    self.directives(inline.directives())?,
            },
        })
    }

    /// The arguments written on `owner`, a field's name or a directive's `@name`. A name
    /// written twice is refused (§ 5.4.2), rather than leaving each reader to choose one.
    fn arguments(
        &self,
        arguments: Option<cst::Arguments>,
        owner: &str,
    ) -> Result<Arguments, DocumentError> {
        let mut read: Vec<GraphQLArgument> = Vec::new();
        let mut offsets = Vec::new();
        let mut names = Vec::new();
        for argument in arguments.into_iter().flat_map(|args| args.arguments()) {
            let name = self.name(argument.name(), argument.syntax(), "argument")?;
            offsets.push(offset(argument.syntax()));
            names.push(name.clone());
            let value = argument
                .value()
                .ok_or_else(|| self.incomplete(argument.syntax(), "argument value"))?;
            read.push(GraphQLArgument {
                name,
                value_type: value_type(&value).to_string(),
                value_json: self.literal(&value)?,
            });
        }
        Arguments::try_from(read).map_err(|repeat| {
            let first = names.iter().position(|n| *n == repeat.name).unwrap_or(repeat.index);
            self.at.invalid(
                &[offsets[first], offsets[repeat.index]],
                &format!(
                    "`{owner}` names the argument `{}` twice; the arguments of a field or a \
                     directive have unique names (GraphQL § 5.4.2)",
                    repeat.name
                ),
            )
        })
    }

    fn directives(
        &self,
        directives: Option<cst::Directives>,
    ) -> Result<Vec<Directive>, DocumentError> {
        directives
            .into_iter()
            .flat_map(|ds| ds.directives())
            .map(|directive| {
                let name = self.name(directive.name(), directive.syntax(), "directive")?;
                let arguments = self.arguments(directive.arguments(), &format!("@{name}"))?;
                Ok(Directive { name, arguments })
            })
            .collect()
    }

    fn literal(&self, value: &cst::Value) -> Result<String, DocumentError> {
        value_json::encode_literal(value).map_err(|LiteralError { at, first, message }| match first
        {
            Some(first) => self.at.invalid(&[first, at], &message),
            None => self.at.error(at, &message),
        })
    }
}

/// The kind of value an argument was written as.
const fn value_type(value: &cst::Value) -> &'static str {
    match value {
        cst::Value::StringValue(_) => "string",
        cst::Value::IntValue(_) => "int",
        cst::Value::FloatValue(_) => "float",
        cst::Value::BooleanValue(_) => "boolean",
        cst::Value::NullValue(_) => "null",
        cst::Value::EnumValue(_) => "enum",
        cst::Value::ListValue(_) => "list",
        cst::Value::ObjectValue(_) => "object",
        cst::Value::Variable(_) => "variable",
    }
}

/// The fragment names spread anywhere in `selections`, in order.
fn spreads(selections: &[FieldSelection]) -> Vec<String> {
    let mut names = Vec::new();
    for selection in selections {
        if let Some(name) = selection.name.strip_prefix("...") {
            if !name.starts_with("on ") {
                names.push(name.to_string());
            }
        }
        names.extend(spreads(&selection.nested_fields));
    }
    names
}

#[cfg(test)]
#[path = "untyped_inline_fragment_tests.rs"]
mod untyped_inline_fragment_tests;
