/**
 * FraiseQL v2 - TypeScript Schema Authoring.
 *
 * This module provides decorators for defining GraphQL schemas that are compiled
 * by the FraiseQL Rust engine. NO runtime FFI - decorators output JSON only.
 *
 * Architecture:
 *   TypeScript @decorators → schema.json → fraiseql-cli → schema.compiled.json → Rust runtime
 *
 * @example
 * ```typescript
 * import * as fraiseql from "fraiseql";
 *
 * @fraiseql.Type()
 * class User {
 *   id: number;
 *   name: string;
 *   email: string;
 * }
 *
 * @fraiseql.Query({ sqlSource: "v_user" })
 * function users(limit: number = 10): User[] {
 *   // Function body not executed - only for type/metadata
 * }
 *
 * // Export minimal types.json (use fraiseql.toml for queries, security, etc.)
 * if (require.main === module) {
 *   fraiseql.exportTypes("types.json");
 * }
 * ```
 *
 * @packageDocumentation
 */

export const version = "2.19.1";

// Export type system
export {
  typeToGraphQL,
  extractFieldInfo,
  extractFunctionSignature,
  isLocalizedType,
} from "./types";
export type {
  FieldInfo,
  ArgumentInfo,
  ReturnTypeInfo,
  FunctionSignature,
  Localized,
} from "./types";

// Export registry
export { SchemaRegistry } from "./registry";
export { rule, Rule } from "./rules";
export type { Bounds, CompiledRule } from "./rules";
export type {
  Field,
  FieldMetadata,
  VectorConfig,
  VectorIndexType,
  DistanceMetric,
  Cardinality,
  Relationship,
  SubscriptionPolicy,
  Period,
  TypeDefinition,
  QueryDefinition,
  MutationDefinition,
  SubscriptionDefinition,
  SubscriptionOptions,
  SubscriptionFilter,
  SubscriptionFilterCondition,
  ArgumentDefinition,
  EnumValue,
  EnumDefinition,
  InterfaceDefinition,
  InputTypeDefinition,
  UnionDefinition,
  SourceDefinition,
  SourceRunAs,
  Schema,
  Additivity,
  SuccessField,
  SemiAdditiveReduction,
  Measure,
} from "./registry";

// Export decorators
export {
  field,
  Type,
  Query,
  Mutation,
  Subscription,
  Scalar,
  enum_,
  interface_,
  union,
  input,
  registerTypeFields,
  registerQuery,
  registerMutation,
  registerSubscription,
} from "./decorators";

// Export CRUD generation
export { generateCrudOperations } from "./crud";
export type {
  TypeConfig,
  OperationConfig,
  MutationConfig,
  SubscriptionConfig,
  EnumConfig,
  InterfaceConfig,
  UnionConfig,
  InputConfig,
} from "./decorators";

// Export schema functions
export { exportSchema, exportTypes, getSchemaDict, exportSchemaToString } from "./schema";

// Export scalar types for schema authoring
export {
  // Custom scalars
  CustomScalar,
  // Core scalars
  SCALAR_NAMES,
  isScalarType,
} from "./scalars";
export type {
  // Core scalars
  ID,
  UUID,
  Json,
  Decimal,
  Vector,
  BitVector,
  HalfVector,
  SparseVector,
  // Date/Time scalars
  DateTime,
  LocalDateTime,
  Date,
  Time,
  DateRange,
  Duration,
  // Contact/Communication scalars
  Email,
  PhoneNumber,
  URL,
  DomainName,
  Hostname,
  // Location/Address scalars
  PostalCode,
  Latitude,
  Longitude,
  Coordinates,
  Timezone,
  LocaleCode,
  LanguageCode,
  CountryCode,
  // Financial scalars
  IBAN,
  CUSIP,
  ISIN,
  SEDOL,
  LEI,
  MIC,
  CurrencyCode,
  Money,
  ExchangeCode,
  ExchangeRate,
  StockSymbol,
  Percentage,
  // Identifier scalars
  Slug,
  SemanticVersion,
  HashSHA256,
  APIKey,
  LicensePlate,
  VIN,
  TrackingNumber,
  ContainerNumber,
  // Networking scalars
  IPAddress,
  IPv4,
  IPv6,
  MACAddress,
  CIDR,
  Port,
  // Transportation scalars
  AirportCode,
  PortCode,
  FlightNumber,
  // Content scalars
  Markdown,
  HTML,
  MimeType,
  Color,
  Image,
  File,
  // Database scalars
  LTree,
} from "./scalars";

// Export custom scalar validators
export { validateCustomScalar, getAllCustomScalars, ScalarValidationError } from "./validators";

// Export observer authoring API
export { Observer, webhook, slack, email } from "./observers";
export type { RetryConfig } from "./observers";
export { FraiseFunction } from "./functions";
export { Source } from "./sources";

// Export Apollo Federation authoring API
export {
  Key,
  Extends,
  External,
  Shareable,
  Inaccessible,
  Requires,
  Provides,
  Override,
  generateSchemaJson,
  validateFederation,
} from "./federation";
export type { FederatedClass, FederationOptions } from "./federation";

// Export HTTP client
export { FraiseQLClient } from "./client";
export type { FraiseQLClientConfig, HttpRetryConfig, RequestOptions } from "./client";
export {
  FraiseQLError,
  GraphQLError,
  HttpStatusError,
  NetworkError,
  TimeoutError,
  AuthenticationError,
  RateLimitError,
} from "./errors";
export type { GraphQLErrorEntry } from "./errors";
export { executeWithRetry } from "./http-retry";
