//! Durable supervisor foundation.
//!
//! The implementation is kept in cohesive, bounded source units and included into one
//! module namespace so the existing `db.rs` API and private invariants remain unchanged.
//! Keeping the units in one namespace is intentional: repository loaders and lifecycle
//! mutations share the same validation helpers and transaction-local types.

include!("types.rs");
include!("types_parsing.rs");
include!("schema.rs");
include!("schema_ceo.rs");
include!("repository.rs");
include!("lifecycle.rs");
include!("inbox.rs");
include!("effects_tools.rs");
include!("effects_usage.rs");
include!("recovery.rs");

#[cfg(test)]
include!("tests.rs");
