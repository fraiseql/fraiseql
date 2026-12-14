//! The capability registry: every optional capability this server can be built with,
//! and whether this build has it.
//!
//! One entry per capability. The boot refusal for a compiled-schema section this build
//! cannot serve, the build-feature hint on a config parse error and
//! `fraiseql capabilities` all read this table; none of them keeps a list of its own.
//! The manifest tests hold it to the structs it describes, so a section added behind a
//! `#[cfg(feature = …)]` without an entry here fails the build.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::RwLock,
};

use fraiseql_core::capability::{
    CapabilityMeta, CompiledSection, EntryPoints, Maturity, Release, SectionActivity,
};
use serde::Serialize;

use crate::{
    routes::graphql::AppState,
    server::{
        capabilities::{self as impls, RunCx, ServeCx},
        provision::{BootCx, ProvisionStep},
    },
};

mod schema;
mod threat;

pub(crate) use threat::{Refusal, ThreatModel};

/// A capability and whether this build compiled it in.
///
/// Serialized with its metadata flattened, `compiled_in`, and `schema`: the JSON Schema of
/// each compiled-schema section (`schema.compiled`) and server-config key
/// (`schema.runtime`) it lists, `null` for a key this build cannot describe.
#[derive(Debug, Clone, Copy)]
pub struct Registration {
    /// What the capability is and where it is configured.
    pub meta:              CapabilityMeta,
    /// Whether this build has the capability's feature.
    pub compiled_in:       bool,
    /// The code that runs it.
    pub(crate) capability: &'static dyn Capability,
    /// What it guards, and the inputs it must refuse.
    #[cfg_attr(not(test), allow(dead_code))] // Reason: read by the definition-of-shipped gate
    pub(crate) threat: ThreatModel,
}

impl Registration {
    /// The schema of every section and key the metadata lists, keyed as it lists them.
    fn schema(&self) -> serde_json::Value {
        let compiled: serde_json::Map<_, _> = self
            .meta
            .compiled_sections
            .iter()
            .map(|s| (s.key.to_owned(), schema::of_compiled(s.key).unwrap_or_default()))
            .collect();
        let runtime: serde_json::Map<_, _> = self
            .meta
            .runtime_keys
            .iter()
            .map(|key| ((*key).to_owned(), schema::of_runtime_key(key).unwrap_or_default()))
            .collect();
        serde_json::json!({ "compiled": compiled, "runtime": runtime })
    }
}

impl Serialize for Registration {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct View<'a> {
            #[serde(flatten)]
            meta:        &'a CapabilityMeta,
            compiled_in: bool,
            schema:      serde_json::Value,
        }
        View {
            meta:        &self.meta,
            compiled_in: self.compiled_in,
            schema:      self.schema(),
        }
        .serialize(serializer)
    }
}

/// What a capability's start left running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Started {
    /// Everything it was configured to run.
    Running,
    /// The server serves on without it: `/health` reports it not started.
    #[cfg_attr(
        not(any(feature = "observers", feature = "sources", feature = "arrow")),
        allow(dead_code) // Reason: only those three capabilities can serve on without starting
    )]
    Degraded,
}

/// The code behind one [`REGISTRY`] entry.
///
/// The serve entry points never name a capability: every compiled-in one adds its steps to
/// the provisioning table and merges its routes, and each one that is configured starts
/// where the entry point is one its metadata declares. A method whose capability is not compiled in
/// keeps its default body.
#[async_trait::async_trait]
pub(crate) trait Capability: Send + Sync + std::fmt::Debug {
    /// Whether this server's configuration asks for the capability.
    fn configured(&self, _cx: &ServeCx<'_>) -> bool {
        false
    }

    /// The tables it needs before anything is mounted or started, as steps of the one
    /// provisioning table, which runs each under the boot lock.
    fn provision(&self, _cx: &BootCx<'_>) -> Vec<ProvisionStep> {
        Vec::new()
    }

    /// Start its background work on the server's task set, once the router is built.
    ///
    /// Called only when [`Self::configured`] and the entry point is one the metadata
    /// declares. A capability that only serves routes has nothing to start.
    ///
    /// # Errors
    ///
    /// Returns [`crate::ServerError`] when a configured capability cannot start and the
    /// server must not serve without it.
    async fn start(&self, _cx: &mut RunCx<'_>) -> crate::Result<Started> {
        Ok(Started::Running)
    }

    /// The routes it serves, built for this server, or `None` when it serves none here.
    ///
    /// Merged before the admission layer, so every capability route is under it. Each
    /// route carries its own authentication: `route_layer` does not cross a merge.
    fn routes(&self, _cx: &ServeCx<'_>) -> Option<axum::Router> {
        None
    }

    /// Whether it is working right now, for a capability that can tell; `None` otherwise.
    async fn health(&self, _app: &AppState) -> Option<bool> {
        None
    }
}

/// Build a [`Registration`] whose `compiled_in` is the `cfg!` of the same feature
/// literal as `meta.feature`, so the two cannot name different features.
///
/// `feature: built_in` registers a capability every build compiles in: it names no
/// feature, and `compiled_in` is `true`.
macro_rules! register {
    (
        capability: $capability:expr,name: $name:literal,feature: built_in,compiled_sections: $compiled:expr,runtime_keys:
        $runtime:expr,docs: $docs:expr,maturity: $maturity:expr,release: $release:expr,entry_points:
        $entry_points:expr,threat: $threat:expr $(,)?
    ) => {
        Registration {
            meta:        CapabilityMeta {
                name:              $name,
                feature:           None,
                compiled_sections: $compiled,
                runtime_keys:      $runtime,
                docs:              $docs,
                maturity:          $maturity,
                release:           $release,
                entry_points:      $entry_points,
            },
            compiled_in: true,
            capability:  &$capability,
            threat:      $threat,
        }
    };
    (
        capability: $capability:expr,name: $name:literal,feature: $feature:literal,compiled_sections: $compiled:expr,runtime_keys:
        $runtime:expr,docs: $docs:expr,maturity: $maturity:expr,release: $release:expr,entry_points:
        $entry_points:expr,threat: $threat:expr $(,)?
    ) => {
        Registration {
            meta:        CapabilityMeta {
                name:              $name,
                feature:           Some($feature),
                compiled_sections: $compiled,
                runtime_keys:      $runtime,
                docs:              $docs,
                maturity:          $maturity,
                release:           $release,
                entry_points:      $entry_points,
            },
            compiled_in: cfg!(feature = $feature),
            capability:  &$capability,
            threat:      $threat,
        }
    };
}

const fn section(key: &'static str, activity: SectionActivity) -> CompiledSection {
    CompiledSection { key, activity }
}

/// Every capability, in the order `fraiseql capabilities` lists them: each optional one, and
/// each one every build has (`feature: built_in`).
pub static REGISTRY: &[Registration] = &[
    register! {
        capability: impls::Functions,
        name: "functions",
        feature: "functions-runtime",
        compiled_sections: &[section("functions", SectionActivity::NonEmptyDefinitions)],
        runtime_keys: &["function_dispatch"],
        docs: Some("docs/architecture/functions.md"),
        maturity: Maturity::Stable,
        release: Release::Platform,
        entry_points: EntryPoints::ALL,
        threat: ThreatModel {
            assets:  &["the database, through the queries a module runs", "the host's filesystem and network, outside a module's grant"],
            crosses: &["a caller's input into a module", "a module's code into the server process"],
            refuses: &[Refusal {
                input:   "a module reading an environment variable no allowlist grants",
                fixture: "functions_refuses_an_ungranted_variable",
            }],
        },
    },
    register! {
        capability: impls::Sources,
        name: "sources",
        feature: "sources",
        compiled_sections: &[section("sources", SectionActivity::AnyEntryEnabled)],
        runtime_keys: &["sources"],
        docs: Some("docs/architecture/sources.md"),
        maturity: Maturity::Stable,
        release: Release::Platform,
        entry_points: EntryPoints::ALL,
        threat: ThreatModel {
            assets:  &["the tables a pull writes", "the source cursor"],
            crosses: &["an upstream service's response into the database"],
            refuses: &[Refusal {
                input:   "a source reading a variable granted to functions only",
                fixture: "sources_refuses_a_variable_granted_to_functions_only",
            }],
        },
    },
    register! {
        capability: impls::Mcp,
        name: "mcp",
        feature: "mcp",
        compiled_sections: &[section("mcp_config", SectionActivity::EnabledFlag)],
        runtime_keys: &[],
        docs: Some("docs/mcp.md"),
        maturity: Maturity::Stable,
        release: Release::Platform,
        entry_points: EntryPoints::ALL,
        threat: ThreatModel {
            assets:  &["every query and mutation the schema exposes"],
            crosses: &["an agent client's tool call into the executor"],
            refuses: &[Refusal {
                input:   "a tool call of an operation `[mcp] exclude` names",
                fixture: "mcp_refuses_an_excluded_tool",
            }],
        },
    },
    register! {
        capability: impls::Rest,
        name: "rest",
        feature: "rest",
        compiled_sections: &[section("rest_config", SectionActivity::EnabledFlag)],
        runtime_keys: &["export"],
        docs: Some("docs/architecture/rest.md"),
        maturity: Maturity::Stable,
        release: Release::Full,
        entry_points: EntryPoints::HTTP,
        threat: ThreatModel {
            assets:  &["the tables behind each resource"],
            crosses: &["an HTTP client's request into the executor"],
            refuses: &[Refusal {
                input:   "a write with no bearer, on a resource that requires one",
                fixture: "rest_refuses_an_anonymous_write",
            }],
        },
    },
    register! {
        capability: impls::Grpc,
        name: "grpc",
        feature: "grpc",
        compiled_sections: &[section("grpc_config", SectionActivity::EnabledFlag)],
        runtime_keys: &[],
        docs: Some("docs/architecture/grpc.md"),
        maturity: Maturity::Preview,
        release: Release::Source,
        entry_points: EntryPoints::NONE,
        threat: ThreatModel {
            assets:  &["the queries and mutations each service exposes"],
            crosses: &["a gRPC client's request into the executor"],
            refuses: &[],
        },
    },
    register! {
        capability: impls::Federation,
        name: "federation",
        feature: "federation",
        compiled_sections: &[section("federation", SectionActivity::EnabledFlag)],
        runtime_keys: &[],
        docs: Some("docs/architecture/federation.md"),
        maturity: Maturity::Stable,
        release: Release::Platform,
        entry_points: EntryPoints::HTTP,
        threat: ThreatModel {
            assets:  &["the entities `_entities` resolves", "the service SDL"],
            crosses: &["a gateway's request into the executor"],
            refuses: &[],
        },
    },
    register! {
        capability: impls::Observers,
        name: "observers",
        feature: "observers",
        compiled_sections: &[
            section("observers_config", SectionActivity::EnabledFlag),
            section("observers", SectionActivity::NonEmptyArray),
        ],
        runtime_keys: &["observers"],
        docs: Some("docs/operations/observers.md"),
        maturity: Maturity::Stable,
        release: Release::Platform,
        entry_points: EntryPoints::ALL,
        threat: ThreatModel {
            assets:  &["the change log", "the endpoints an action sends to"],
            crosses: &["a database change into an outbound request"],
            refuses: &[
                Refusal {
                    input:   "an action URL on a loopback address",
                    fixture: "observers_refuses_an_action_on_a_loopback_address",
                },
                Refusal {
                    input:   "the outbound opt-in under a production marker",
                    fixture: "observers_refuses_the_opt_in_under_a_production_marker",
                },
            ],
        },
    },
    register! {
        capability: impls::ArrowFlight,
        name: "arrow_flight",
        feature: "arrow",
        compiled_sections: &[],
        runtime_keys: &["flight_bind_addr", "flight_upload_tables", "flight_views"],
        docs: Some("docs/architecture/arrow-flight.md"),
        maturity: Maturity::Stable,
        release: Release::Full,
        entry_points: EntryPoints {
            listener: false,
            ..EntryPoints::HTTP
        },
        threat: ThreatModel {
            assets:  &["the rows a ticket streams"],
            crosses: &["a Flight client's handshake and ticket into the executor"],
            refuses: &[Refusal {
                input:   "a handshake with a bearer signed for another audience",
                fixture: "arrow_flight_refuses_another_audience",
            }],
        },
    },
    register! {
        capability: impls::InboundWebhooks,
        name: "inbound_webhooks",
        feature: "inbound",
        compiled_sections: &[],
        runtime_keys: &["webhooks", "inbound_dispatch"],
        docs: Some("docs/architecture/webhooks.md"),
        maturity: Maturity::Stable,
        release: Release::Platform,
        entry_points: EntryPoints::HTTP,
        threat: ThreatModel {
            assets:  &["the tables a delivery's handler writes"],
            crosses: &["an outside sender's delivery into the database"],
            refuses: &[Refusal {
                input:   "a delivery signed with another secret",
                fixture: "inbound_webhooks_refuses_a_wrong_signature",
            }],
        },
    },
    register! {
        capability: impls::InboundEmail,
        name: "inbound_email",
        feature: "inbound-email",
        compiled_sections: &[],
        runtime_keys: &["mailbox", "send"],
        docs: Some("docs/architecture/inbound-email.md"),
        maturity: Maturity::Stable,
        release: Release::Platform,
        entry_points: EntryPoints::ALL,
        threat: ThreatModel {
            assets:  &["the tables a routed message writes", "the mailbox credentials"],
            crosses: &["a mail sender's message, read over IMAP, into the database"],
            refuses: &[Refusal {
                input:   "a mailbox server whose certificate no trusted root signs",
                fixture: "inbound_email_refuses_an_untrusted_server_certificate",
            }],
        },
    },
    register! {
        capability: impls::Identity,
        name: "identity",
        feature: "auth",
        compiled_sections: &[],
        runtime_keys: &["identity"],
        docs: Some("docs/auth/identity-store.md"),
        maturity: Maturity::Stable,
        release: Release::Default,
        entry_points: EntryPoints::HTTP,
        threat: ThreatModel {
            assets:  &["the actor rows enrichment reads and provisions"],
            crosses: &["a bearer's claims into SQL parameters"],
            refuses: &[Refusal {
                input:   "a bearer signed for another audience",
                fixture: "identity_refuses_another_audience",
            }],
        },
    },
    register! {
        capability: impls::SessionState,
        name: "session_state",
        feature: "auth",
        compiled_sections: &[],
        runtime_keys: &["session_state"],
        docs: Some("docs/features/session-state.md"),
        maturity: Maturity::Stable,
        release: Release::Default,
        // Not `mcp_stdio`: a session is keyed by `mcp-session-id`, which stdio has no header
        // to carry, so no value is ever held there.
        entry_points: EntryPoints::HTTP,
        threat: ThreatModel {
            assets:  &["each MCP session's stored state"],
            crosses: &["an agent client's session into the state table"],
            refuses: &[Refusal {
                input:   "a session opened with a bearer signed for another audience",
                fixture: "session_state_refuses_another_audience",
            }],
        },
    },
    register! {
        capability: impls::Saml,
        name: "saml",
        feature: "auth-saml",
        compiled_sections: &[],
        runtime_keys: &["saml"],
        docs: Some("docs/auth/saml-sso.md"),
        maturity: Maturity::Preview,
        release: Release::Source,
        entry_points: EntryPoints::HTTP,
        threat: ThreatModel {
            assets:  &["the sessions an assertion signs in to", "the identity-provider registry"],
            crosses: &["an identity provider's assertion into a session"],
            refuses: &[
                Refusal {
                    input:   "an identity provider registered without the admin token",
                    fixture: "saml_refuses_an_idp_from_a_wrong_admin_token",
                },
                Refusal {
                    input:   "an admin token configured without a control role of its own",
                    fixture: "saml_refuses_an_admin_token_without_a_control_role",
                },
            ],
        },
    },
    register! {
        capability: impls::CdcOutbound,
        name: "cdc_outbound",
        feature: "cdc-outbound",
        compiled_sections: &[],
        runtime_keys: &["cdc_outbound"],
        docs: Some("docs/features/cdc-outbound.md"),
        maturity: Maturity::Stable,
        release: Release::Platform,
        entry_points: EntryPoints::ALL,
        threat: ThreatModel {
            assets:  &["the change events", "the sink's network endpoint"],
            crosses: &["database changes out to a broker"],
            refuses: &[Refusal {
                input:   "a plaintext sink endpoint on a link-local address",
                fixture: "cdc_outbound_refuses_a_link_local_endpoint",
            }],
        },
    },
    register! {
        capability: impls::SubscriptionKafka,
        name: "subscription_kafka",
        feature: "subscription-kafka",
        compiled_sections: &[],
        runtime_keys: &["subscription_kafka"],
        docs: Some("docs/features/cdc-outbound.md"),
        maturity: Maturity::Preview,
        release: Release::Source,
        entry_points: EntryPoints::HTTP,
        threat: ThreatModel {
            assets:  &["the subscription payloads"],
            crosses: &["a subscriber's request into a Kafka topic"],
            refuses: &[Refusal {
                input:   "a link-local broker in a plaintext broker list",
                fixture: "subscription_kafka_refuses_a_link_local_broker",
            }],
        },
    },
    register! {
        capability: impls::Storage,
        name: "storage",
        feature: built_in,
        compiled_sections: &[],
        runtime_keys: &[],
        docs: Some("docs/architecture/storage.md"),
        maturity: Maturity::Stable,
        release: Release::Default,
        entry_points: EntryPoints::HTTP,
        threat: ThreatModel {
            assets:  &["the objects in every bucket, and the rows that record them", "the server's filesystem outside a local bucket's root"],
            crosses: &["a client's object key and body into a storage backend"],
            refuses: &[Refusal {
                input:   "an object key that climbs out of its bucket",
                fixture: "storage_refuses_a_traversing_key",
            }],
        },
    },
    register! {
        capability: impls::StorageS3,
        name: "storage_s3",
        feature: "aws-s3",
        compiled_sections: &[],
        runtime_keys: &[],
        docs: Some("docs/architecture/storage.md"),
        maturity: Maturity::Preview,
        release: Release::Source,
        entry_points: EntryPoints::HTTP,
        threat: ThreatModel {
            assets:  &["the objects in an S3 bucket, and the credentials the server signs with"],
            crosses: &["the server's signed requests into an S3-compatible service"],
            refuses: &[Refusal {
                input:   "a bucket named by a Multi-Region Access Point ARN",
                fixture: "storage_s3_refuses_a_multi_region_access_point",
            }],
        },
    },
    register! {
        capability: impls::StorageGcs,
        name: "storage_gcs",
        feature: "gcs",
        compiled_sections: &[],
        runtime_keys: &[],
        docs: Some("docs/architecture/storage.md"),
        maturity: Maturity::Preview,
        release: Release::Source,
        entry_points: EntryPoints::HTTP,
        threat: ThreatModel {
            assets:  &["the objects in a Google Cloud Storage bucket, and the service-account key the server signs with"],
            crosses: &["the server's signed requests into Google Cloud Storage"],
            refuses: &[],
        },
    },
    register! {
        capability: impls::StorageAzure,
        name: "storage_azure",
        feature: "azure-blob",
        compiled_sections: &[],
        runtime_keys: &[],
        docs: Some("docs/architecture/storage.md"),
        maturity: Maturity::Preview,
        release: Release::Source,
        entry_points: EntryPoints::HTTP,
        threat: ThreatModel {
            assets:  &["the objects in an Azure Blob Storage container, and the account key the server signs with"],
            crosses: &["the server's signed requests into Azure Blob Storage"],
            refuses: &[],
        },
    },
    register! {
        capability: impls::StorageTransforms,
        name: "storage_transforms",
        feature: "storage-transforms",
        compiled_sections: &[],
        runtime_keys: &[],
        docs: Some("docs/architecture/storage.md"),
        maturity: Maturity::Preview,
        release: Release::Source,
        entry_points: EntryPoints::HTTP,
        threat: ThreatModel {
            assets:  &["the server's memory and CPU, spent decoding and encoding an image", "a stored image's pixels, served to a caller who may read the object"],
            crosses: &["a stored object's bytes and a caller's render parameters into the image decoder"],
            refuses: &[],
        },
    },
];

/// Every `ServerConfig` key that exists only under a Cargo feature, as
/// `(key, feature, compiled_in)`.
///
/// With `deny_unknown_fields` (#839), a binary built without a feature refuses a config
/// that declares the feature's section. serde's "unknown field" message cannot say *why*
/// the field is unknown, so `ServerConfig::from_file` appends the build-feature hint for
/// any of these keys found in the raw TOML. A capability every build compiles in gates no
/// key.
#[must_use]
pub fn feature_gated_keys() -> Vec<(&'static str, &'static str, bool)> {
    REGISTRY
        .iter()
        .filter_map(|r| r.meta.feature.map(|feature| (r, feature)))
        .flat_map(|(r, feature)| {
            r.meta.runtime_keys.iter().map(move |key| (*key, feature, r.compiled_in))
        })
        .collect()
}

#[cfg(test)]
mod manifest_tests;
#[cfg(test)]
mod schema_tests;
#[cfg(test)]
mod threat_tests;

/// What the serve entry point started and mounted, by capability name.
///
/// Recorded by the start loop and the route mount, and read by `/health`.
#[derive(Debug, Default)]
pub struct CapabilityStarts(RwLock<Recorded>);

#[derive(Debug, Default)]
struct Recorded {
    started: BTreeMap<&'static str, bool>,
    serving: BTreeSet<&'static str>,
}

impl CapabilityStarts {
    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Recorded> {
        self.0.write().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record whether `name`, a configured capability, started. `false` is one that did
    /// not, or that this entry point does not start.
    pub(crate) fn record(&self, name: &'static str, started: bool) {
        self.write().started.insert(name, started);
    }

    /// What was recorded for `name`: whether it started, if it is configured.
    #[cfg(all(test, any(feature = "observers", feature = "arrow")))]
    pub(crate) fn started(&self, name: &str) -> Option<bool> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .started
            .get(name)
            .copied()
    }

    /// Record that `name` mounted routes.
    pub(crate) fn record_serving(&self, name: &'static str) {
        self.write().serving.insert(name);
    }

    /// Every registered capability, as `/health` reports it.
    pub async fn health(&self, app: &AppState) -> BTreeMap<&'static str, CapabilityHealth> {
        let (started, serving) = {
            let recorded = self.0.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            (recorded.started.clone(), recorded.serving.clone())
        };
        let mut report = BTreeMap::new();
        for entry in REGISTRY {
            let healthy = if entry.compiled_in {
                entry.capability.health(app).await
            } else {
                None
            };
            report.insert(
                entry.meta.name,
                CapabilityHealth {
                    compiled_in: entry.compiled_in,
                    started: started.get(entry.meta.name).copied(),
                    serving: serving.contains(entry.meta.name),
                    healthy,
                },
            );
        }
        report
    }
}

/// One capability, as `/health` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CapabilityHealth {
    /// Whether this build has the capability's feature.
    pub compiled_in: bool,
    /// For a capability this server is configured to run: whether this entry point
    /// started it. Absent when it is not configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started:     Option<bool>,
    /// Whether it mounted routes on this server.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub serving:     bool,
    /// Whether it is working right now, for a capability that can tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub healthy:     Option<bool>,
}
