"""FraiseQL v2 - Python Schema Authoring.

This module provides decorators for defining GraphQL schemas that are compiled
by the FraiseQL Rust engine. NO runtime FFI - decorators output JSON only.

Architecture:
    Python @decorators → schema.json → fraiseql-cli → schema.compiled.json → Rust runtime

Example:
    ```python
    import fraiseql
    from fraiseql.scalars import ID, DateTime
    from enum import Enum

    @fraiseql.enum
    class OrderStatus(Enum):
        PENDING = "pending"
        SHIPPED = "shipped"

    @fraiseql.type
    class User:
        id: ID  # UUID v4 - FraiseQL convention
        name: str
        email: str
        created_at: DateTime

    @fraiseql.input
    class CreateUserInput:
        name: str
        email: str

    @fraiseql.query(sql_source="v_user")
    def users(limit: int = 10) -> list[User]:
        ...

    # Export minimal types.json (use fraiseql.toml for queries, security, etc.)
    fraiseql.export_types("types.json")
    ```
"""

from fraiseql import rule
from fraiseql.async_client import AsyncFraiseQLClient
from fraiseql.changelog_consumer import ChangelogConsumer, ChangelogEvent
from fraiseql.client import (
    FraiseQLAuthError,
    FraiseQLClient,
    FraiseQLDatabaseError,
    FraiseQLError,
    FraiseQLRateLimitError,
    FraiseQLUnsupportedError,
)
from fraiseql.decorators import (
    FieldConfig,
    Relationship,
    VectorConfig,
    fact_table,
    field,
    function,
    mutation,
    query,
    scalar,
    source,
    subscription,
)
from fraiseql.decorators import enum as enum_decorator
from fraiseql.decorators import error as error_decorator
from fraiseql.decorators import input as input_decorator
from fraiseql.decorators import interface as interface_decorator
from fraiseql.decorators import type as type_decorator
from fraiseql.decorators import union as union_decorator
from fraiseql.errors import (
    AuthenticationError,
    GraphQLError,
    HTTPStatusError,
    NetworkError,
    RateLimitError,
    TimeoutError,
)
from fraiseql.observers import (
    DEFAULT_SLACK_WEBHOOK_ENV,
    ObserverAction,
    ObserverRetry,
    email,
    observer,
    slack,
    webhook,
)
from fraiseql.period import Period
from fraiseql.registry import SchemaRegistry, generate_schema_json
from fraiseql.retry import RetryConfig
from fraiseql.scalars import (
    ID,
    UUID,
    BigInt,
    BitVector,
    CustomScalar,
    Date,
    DateTime,
    Decimal,
    HalfVector,
    Json,
    LocalDateTime,
    SparseVector,
    Time,
    Vector,
)
from fraiseql.schema import Federation, export_schema, export_types, get_schema_dict
from fraiseql.scope import ScopeValidationError, describe_scope_format, validate_scope
from fraiseql.types import Localized, from_where
from fraiseql.validators import (
    ScalarValidationError,
    get_all_custom_scalars,
    validate_custom_scalar,
)

# Aliases for cleaner API (must be defined before __all__ references them)
type = type_decorator
enum = enum_decorator
error = error_decorator
input = input_decorator
interface = interface_decorator
union = union_decorator

__version__ = "2.19.1"

__all__ = [
    "DEFAULT_SLACK_WEBHOOK_ENV",
    "ID",
    "UUID",
    "AsyncFraiseQLClient",
    "AuthenticationError",
    "BigInt",
    "BitVector",
    "ChangelogConsumer",
    "ChangelogEvent",
    "CustomScalar",
    "Date",
    "DateTime",
    "Decimal",
    "Federation",
    "FieldConfig",
    "FraiseQLAuthError",
    "FraiseQLClient",
    "FraiseQLDatabaseError",
    "FraiseQLError",
    "FraiseQLRateLimitError",
    "FraiseQLUnsupportedError",
    "GraphQLError",
    "HTTPStatusError",
    "HalfVector",
    "Json",
    "LocalDateTime",
    "Localized",
    "NetworkError",
    "ObserverAction",
    "ObserverRetry",
    "Period",
    "RateLimitError",
    "Relationship",
    "RetryConfig",
    "ScalarValidationError",
    "SchemaRegistry",
    "ScopeValidationError",
    "SparseVector",
    "Time",
    "TimeoutError",
    "Vector",
    "VectorConfig",
    "describe_scope_format",
    "email",
    "enum",
    "error",
    "export_schema",
    "export_types",
    "fact_table",
    "field",
    "from_where",
    "function",
    "generate_schema_json",
    "get_all_custom_scalars",
    "get_schema_dict",
    "input",
    "interface",
    "mutation",
    "observer",
    "query",
    "rule",
    "scalar",
    "slack",
    "source",
    "subscription",
    "type",
    "union",
    "validate_custom_scalar",
    "validate_scope",
    "webhook",
]
