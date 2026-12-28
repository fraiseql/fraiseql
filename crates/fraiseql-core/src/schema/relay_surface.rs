//! The Relay connection surface: the types a Relay query's connection is answered with, and
//! their fields.
//!
//! A Relay query over `T` answers `<T>Connection { edges, pageInfo, totalCount }`, each edge a
//! `<T>Edge { cursor, node }`, and `PageInfo { hasNextPage, hasPreviousPage, startCursor,
//! endCursor }`. The compile step declares these types from this table
//! ([`inject_relay_types`](crate::compiler::relay::inject_relay_types)), introspection names
//! them from it, the selection tree types their positions from it, and the runner answers
//! them under its names: one definition, so what a schema publishes is what is served.

use super::FieldType;

/// The type every connection's `pageInfo` holds.
pub const PAGE_INFO_TYPE: &str = "PageInfo";

/// The connection type of a Relay query over `node_type`.
#[must_use]
pub fn connection_type(node_type: &str) -> String {
    format!("{node_type}Connection")
}

/// The edge type of a Relay query over `node_type`.
#[must_use]
pub fn edge_type(node_type: &str) -> String {
    format!("{node_type}Edge")
}

/// What a field of the surface holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holds {
    /// The connection's edges: a list of `<T>Edge`.
    Edges,
    /// The connection's `PageInfo`.
    PageInfo,
    /// The edge's node: a `T`.
    Node,
    /// An `Int`.
    Int,
    /// A `String`.
    String,
    /// A `Boolean`.
    Boolean,
}

impl Holds {
    /// The field's type in a connection over `node_type`.
    #[must_use]
    pub fn field_type(self, node_type: &str) -> FieldType {
        match self {
            Self::Edges => FieldType::list(FieldType::Object(edge_type(node_type))),
            Self::PageInfo => FieldType::Object(PAGE_INFO_TYPE.to_string()),
            Self::Node => FieldType::Object(node_type.to_string()),
            Self::Int => FieldType::Int,
            Self::String => FieldType::String,
            Self::Boolean => FieldType::Boolean,
        }
    }

    /// The type a selection below the field stands on, in a connection over `node_type`:
    /// `None` for a leaf.
    #[must_use]
    pub fn composite(self, node_type: &str) -> Option<String> {
        match self {
            Self::Edges => Some(edge_type(node_type)),
            Self::PageInfo => Some(PAGE_INFO_TYPE.to_string()),
            Self::Node => Some(node_type.to_string()),
            Self::Int | Self::String | Self::Boolean => None,
        }
    }
}

/// A field of the surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceField {
    /// Its name.
    pub name:        &'static str,
    /// What it holds.
    pub holds:       Holds,
    /// Whether it may be `null`.
    pub nullable:    bool,
    /// Its published description.
    pub description: &'static str,
}

/// `edges`: the connection's edges.
pub const EDGES: &str = "edges";
/// `pageInfo`: the connection's page.
pub const PAGE_INFO: &str = "pageInfo";
/// `totalCount`: every row the connection reads, the cursor aside.
pub const TOTAL_COUNT: &str = "totalCount";
/// `cursor`: the position an edge resumes from.
pub const CURSOR: &str = "cursor";
/// `node`: the row at an edge.
pub const NODE: &str = "node";
/// `hasNextPage`.
pub const HAS_NEXT_PAGE: &str = "hasNextPage";
/// `hasPreviousPage`.
pub const HAS_PREVIOUS_PAGE: &str = "hasPreviousPage";
/// `startCursor`.
pub const START_CURSOR: &str = "startCursor";
/// `endCursor`.
pub const END_CURSOR: &str = "endCursor";

/// `<T>Connection`'s fields.
pub const CONNECTION_FIELDS: [SurfaceField; 3] = [
    SurfaceField {
        name:        EDGES,
        holds:       Holds::Edges,
        nullable:    false,
        description: "List of edges.",
    },
    SurfaceField {
        name:        PAGE_INFO,
        holds:       Holds::PageInfo,
        nullable:    false,
        description: "Pagination metadata.",
    },
    SurfaceField {
        name:        TOTAL_COUNT,
        holds:       Holds::Int,
        nullable:    true,
        description: "Total number of items matching the filter.",
    },
];

/// `<T>Edge`'s fields.
pub const EDGE_FIELDS: [SurfaceField; 2] = [
    SurfaceField {
        name:        CURSOR,
        holds:       Holds::String,
        nullable:    false,
        description: "Opaque pagination cursor (base64-encoded BIGINT pk).",
    },
    // Nullable: per the Relay spec an edge's node may be null when the underlying object is
    // deleted or access is denied.
    SurfaceField {
        name:        NODE,
        holds:       Holds::Node,
        nullable:    true,
        description: "The item at this edge.",
    },
];

/// `PageInfo`'s fields.
pub const PAGE_INFO_FIELDS: [SurfaceField; 4] = [
    SurfaceField {
        name:        HAS_NEXT_PAGE,
        holds:       Holds::Boolean,
        nullable:    false,
        description: "Whether there are more items after the current page.",
    },
    SurfaceField {
        name:        HAS_PREVIOUS_PAGE,
        holds:       Holds::Boolean,
        nullable:    false,
        description: "Whether there are more items before the current page.",
    },
    SurfaceField {
        name:        START_CURSOR,
        holds:       Holds::String,
        nullable:    true,
        description: "Cursor for the first item in the current page.",
    },
    SurfaceField {
        name:        END_CURSOR,
        holds:       Holds::String,
        nullable:    true,
        description: "Cursor for the last item in the current page.",
    },
];
