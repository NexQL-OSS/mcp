// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Safety policy — access modes, schema/table filters, row caps, SQL validation.

pub mod access;
pub mod assess;
pub mod caps;
pub mod error;
pub mod filter;
pub mod functions;
pub mod lineage;
pub mod literals;
mod parse;
pub mod sql;
mod walk;

pub use access::{
    AccessMode, NEXQL_READONLY_ROLE, readonly_role_sql, readonly_role_statements,
    superuser_warning, superuser_write_notice,
};
pub use assess::{SqlAssessment, SqlRisk, assess_sql, mode_covers};
pub use caps::{
    AGENT_STATEMENT_TIMEOUT_MS, DEFAULT_MAX_RAISED_TIMEOUT_MS, DEFAULT_MAX_RESULT_CHARS,
    DEFAULT_MAX_ROWS, DEFAULT_STATEMENT_TIMEOUT_MS, PolicyCaps, clamp_max_rows,
    clamp_statement_timeout_ms, max_raised_timeout_ms, resolve_raised_timeout_ms,
};
pub use error::PolicyError;
pub use filter::{
    DIAGNOSTIC_COLUMNS, ObjectRef, PII_REDACTED, PolicyFilter, column_matches_pii_policy,
    column_should_redact, column_should_redact_with_unmask, configured_pii_names,
    is_personal_data_column_name, is_pii_column, is_sensitive_column_name, is_unmasked_column,
};
pub use functions::{is_allowed_by_user, is_known_read_function};
pub use lineage::{
    CatalogColumn, LineageCatalog, OutputLineage, UnmaskedLineage, UnresolvedRelation, ViewBody,
    analyze_output_lineage, analyze_output_lineage_resolved, analyze_output_lineage_with_catalog,
    analyze_output_lineage_with_unmask, analyze_output_lineage_with_views,
};
pub use literals::hide_literals;
pub use parse::parse_statement;
pub use sql::{
    SqlDecision, enforce_read_table_policy, enforce_table_policy_in, ensure_readonly_sql,
    ensure_write_sql, is_subquery, parameter_numbers, select_table_refs, validate_readonly_sql,
    validate_write_sql,
};
