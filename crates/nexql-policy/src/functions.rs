// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Which functions a read tool may call.
//!
//! PostgreSQL marks every function `IMMUTABLE`, `STABLE` or `VOLATILE`. Only a
//! volatile one may change something, but many volatile ones just report a
//! value that varies, such as `random()`. Those are listed here. Any other
//! volatile function needs an `allow_functions` entry in the user's config.
//! The denylist in [`crate::sql`] comes first and no entry lifts it.

/// Volatile `pg_catalog` functions that change nothing.
const BUILTINS: &[&str] = &[
    "amvalidate",
    "array_sample",
    "array_shuffle",
    "clock_timestamp",
    "current_query",
    "currval",
    "gen_random_uuid",
    "lastval",
    "pg_available_wal_summaries",
    "pg_blocking_pids",
    "pg_collation_actual_version",
    "pg_control_checkpoint",
    "pg_control_init",
    "pg_control_recovery",
    "pg_control_system",
    "pg_current_logfile",
    "pg_current_wal_flush_lsn",
    "pg_current_wal_insert_lsn",
    "pg_current_wal_lsn",
    "pg_database_collation_actual_version",
    "pg_database_size",
    "pg_get_aios",
    "pg_get_backend_memory_contexts",
    "pg_get_loaded_modules",
    "pg_get_multixact_members",
    "pg_get_shmem_allocations",
    "pg_get_shmem_allocations_numa",
    "pg_get_wal_replay_pause_state",
    "pg_get_wal_resource_managers",
    "pg_get_wal_summarizer_state",
    "pg_indexes_size",
    "pg_is_in_recovery",
    "pg_is_wal_replay_paused",
    "pg_jit_available",
    "pg_last_committed_xact",
    "pg_last_wal_receive_lsn",
    "pg_last_wal_replay_lsn",
    "pg_last_xact_replay_timestamp",
    "pg_lock_status",
    "pg_notification_queue_usage",
    "pg_partition_ancestors",
    "pg_partition_tree",
    "pg_prepared_xact",
    "pg_relation_size",
    "pg_replication_origin_progress",
    "pg_replication_origin_session_is_setup",
    "pg_replication_origin_session_progress",
    "pg_safe_snapshot_blocking_pids",
    "pg_sequence_last_value",
    "pg_show_replication_origin_status",
    "pg_stat_get_backend_io",
    "pg_stat_get_backend_wal",
    "pg_stat_get_io",
    "pg_stat_get_recovery_prefetch",
    "pg_stat_get_xact_blocks_fetched",
    "pg_stat_get_xact_blocks_hit",
    "pg_stat_get_xact_function_calls",
    "pg_stat_get_xact_function_self_time",
    "pg_stat_get_xact_function_total_time",
    "pg_stat_get_xact_numscans",
    "pg_stat_get_xact_tuples_deleted",
    "pg_stat_get_xact_tuples_fetched",
    "pg_stat_get_xact_tuples_hot_updated",
    "pg_stat_get_xact_tuples_inserted",
    "pg_stat_get_xact_tuples_newpage_updated",
    "pg_stat_get_xact_tuples_returned",
    "pg_stat_get_xact_tuples_updated",
    "pg_stat_have_stats",
    "pg_table_size",
    "pg_tablespace_size",
    "pg_total_relation_size",
    "pg_wal_summary_contents",
    "pg_xact_commit_timestamp",
    "pg_xact_commit_timestamp_origin",
    "pg_xact_status",
    "random",
    "random_normal",
    "timeofday",
    "txid_status",
    "uuidv4",
    "uuidv7",
];

/// Volatile functions of common extensions that change nothing, as
/// `(extension, function)`. A user's own function with one of these names does
/// not match, because it does not belong to the extension.
const EXTENSION_FUNCTIONS: &[(&str, &str)] = &[
    ("amcheck", "bt_index_check"),
    ("amcheck", "bt_index_parent_check"),
    ("amcheck", "verify_heapam"),
    ("pg_buffercache", "pg_buffercache_pages"),
    ("pg_buffercache", "pg_buffercache_summary"),
    ("pg_buffercache", "pg_buffercache_usage_counts"),
    ("pg_stat_statements", "pg_stat_statements"),
    ("pg_stat_statements", "pg_stat_statements_info"),
    ("pgcrypto", "gen_random_bytes"),
    ("pgcrypto", "gen_random_uuid"),
    ("pgcrypto", "gen_salt"),
    ("pgcrypto", "pgp_pub_encrypt"),
    ("pgcrypto", "pgp_pub_encrypt_bytea"),
    ("pgcrypto", "pgp_sym_encrypt"),
    ("pgcrypto", "pgp_sym_encrypt_bytea"),
    ("pgstattuple", "pg_relpages"),
    ("pgstattuple", "pgstatginindex"),
    ("pgstattuple", "pgstathashindex"),
    ("pgstattuple", "pgstatindex"),
    ("pgstattuple", "pgstattuple"),
    ("pgstattuple", "pgstattuple_approx"),
    ("postgis", "st_generatepoints"),
    ("postgis", "st_symmetricdifference"),
    ("tablefunc", "normal_rand"),
    ("uuid-ossp", "uuid_generate_v1"),
    ("uuid-ossp", "uuid_generate_v1mc"),
    ("uuid-ossp", "uuid_generate_v4"),
];

/// Whether a volatile function is known to change nothing. `extension` is the
/// extension it belongs to, if any.
pub fn is_known_read_function(schema: &str, extension: Option<&str>, name: &str) -> bool {
    match extension {
        Some(extension) => EXTENSION_FUNCTIONS.contains(&(extension, name)),
        None => schema == "pg_catalog" && BUILTINS.contains(&name),
    }
}

/// Whether an `allow_functions` entry names this function. An entry is
/// `schema.name` or `schema.*`; a name alone means a built-in function.
/// Matching is exact, as names in `pg_proc` are.
pub fn is_allowed_by_user(entries: &[String], schema: &str, name: &str) -> bool {
    entries
        .iter()
        .any(|entry| match entry.trim().split_once('.') {
            Some((entry_schema, entry_name)) => {
                entry_schema == schema && (entry_name == name || entry_name == "*")
            }
            None => schema == "pg_catalog" && entry.trim() == name,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_sorted_and_hold_no_blocked_function() {
        assert!(BUILTINS.is_sorted());
        assert!(EXTENSION_FUNCTIONS.is_sorted());
        for name in BUILTINS
            .iter()
            .chain(EXTENSION_FUNCTIONS.iter().map(|(_, name)| name))
        {
            assert_eq!(crate::sql::denied_function_reason(name), None);
        }
    }

    #[test]
    fn a_listed_name_counts_only_where_it_comes_from() {
        assert!(is_known_read_function("pg_catalog", None, "random"));
        assert!(!is_known_read_function("app", None, "random"));
        assert!(!is_known_read_function("pg_catalog", None, "pg_notify"));
        let known = |extension| is_known_read_function("public", extension, "gen_salt");
        assert!(known(Some("pgcrypto")));
        assert!(!known(None));
        assert!(!known(Some("other")));
    }

    #[test]
    fn user_entries() {
        let entries = ["app.total", "util.*", "pg_notify"].map(String::from);
        for (schema, name, want) in [
            ("app", "total", true),
            ("app", "other", false),
            ("util", "anything", true),
            ("pg_catalog", "pg_notify", true),
            ("public", "pg_notify", false),
        ] {
            assert_eq!(
                is_allowed_by_user(&entries, schema, name),
                want,
                "{schema}.{name}"
            );
        }
    }
}
