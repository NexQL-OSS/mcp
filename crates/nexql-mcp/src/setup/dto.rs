// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Request/response types for the setup web API.

use serde::{Deserialize, Serialize};

use nexql_conn::ProfileConfig;

use super::wire::{LaunchConfig, WireApplyResult, WirePreview};

#[derive(Debug, Deserialize)]
pub struct ProfileCreateRequest {
    pub name: String,
    #[serde(flatten)]
    pub upsert: ProfileUpsertRequest,
}

#[derive(Debug, Serialize)]
pub struct MetaResponse {
    pub version: String,
    pub config_path: String,
    pub default_profile: Option<String>,
    pub workspace_root: Option<String>,
    pub keyring_available: bool,
    pub password_storage: String,
    pub secrets_dir: Option<String>,
    pub installed_binary_version: Option<String>,
    pub launch_modes: Vec<&'static str>,
    /// SQL for a least-privilege login, offered when a test connects as superuser.
    pub readonly_role_sql: &'static str,
}

#[derive(Debug, Serialize)]
pub struct ProfileListItem {
    pub name: String,
    pub is_default: bool,
    pub access_mode: String,
    pub host_or_url: String,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub dbname: Option<String>,
    pub user: Option<String>,
    pub sslmode: Option<String>,
    /// Where the password comes from: `keyring`, `encrypted_file`, `command`,
    /// `file`, `inline` or `none`.
    pub password_source: &'static str,
}

impl ProfileListItem {
    pub fn new(name: String, is_default: bool, p: &ProfileConfig) -> Self {
        let password_source = if p.password_command.is_some() {
            "command"
        } else {
            match p.credential_provider.as_deref() {
                Some("keyring") | Some("os_keyring") => "keyring",
                Some("encrypted_file") => "encrypted_file",
                _ if p.password_file.is_some() => "file",
                _ if p.password.is_some() => "inline",
                _ if p.url.as_deref().is_some_and(url_has_password) => "inline",
                _ => "none",
            }
        };
        Self {
            name,
            is_default,
            access_mode: p.access_mode.clone().unwrap_or_else(|| "read".into()),
            host_or_url: p
                .url
                .as_deref()
                .map(url_without_password)
                .or_else(|| p.host.clone())
                .unwrap_or_else(|| "(not set)".into()),
            host: p.host.clone(),
            port: p.port,
            dbname: p.dbname.clone(),
            user: p.user.clone(),
            sslmode: p.sslmode.clone(),
            password_source,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ProfileResponse {
    pub name: String,
    pub profile: SanitizedProfile,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SanitizedProfile {
    pub url: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub dbname: Option<String>,
    pub user: Option<String>,
    pub password_command: Option<String>,
    pub password_file: Option<String>,
    pub sslmode: Option<String>,
    pub sslcert: Option<String>,
    pub sslkey: Option<String>,
    pub sslrootcert: Option<String>,
    /// The setup page does not edit these five; they are round-tripped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_known_hosts: Option<String>,
    pub access_mode: Option<String>,
    #[serde(default)]
    pub schemas: Vec<String>,
    #[serde(default)]
    pub deny_schemas: Vec<String>,
    #[serde(default)]
    pub deny_tables: Vec<String>,
    #[serde(default)]
    pub pii_columns: Vec<String>,
    pub max_rows: Option<u32>,
    pub statement_timeout_ms: Option<u32>,
    pub credential_provider: Option<String>,
    /// `None` keeps the profile default (heuristics enabled). `Some(false)`
    /// opts out and must survive a wizard save.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitive_name_heuristics: Option<bool>,
    /// Same as above for the personal-data heuristics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_data_heuristics: Option<bool>,
    /// Columns exempt from the personal-data heuristics. Round-tripped so a
    /// wizard save does not drop entries set in `config.toml`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmask_columns: Vec<String>,
    /// Kept for the same reason. The setup page does not edit these two.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_functions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_diagnostic_values: Option<bool>,
    /// Display-only folder path (`prod/eu`), kept so a wizard save does not
    /// drop it. The setup page does not edit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Display-only labels, kept for the same reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub password_stored: bool,
    pub has_inline_password: bool,
}

impl From<&ProfileConfig> for SanitizedProfile {
    fn from(p: &ProfileConfig) -> Self {
        Self {
            url: p.url.clone(),
            host: p.host.clone(),
            port: p.port,
            dbname: p.dbname.clone(),
            user: p.user.clone(),
            password_command: p.password_command.clone(),
            password_file: p.password_file.clone(),
            sslmode: p.sslmode.clone(),
            sslcert: p.sslcert.clone(),
            sslkey: p.sslkey.clone(),
            sslrootcert: p.sslrootcert.clone(),
            ssh_host: p.ssh_host.clone(),
            ssh_port: p.ssh_port,
            ssh_user: p.ssh_user.clone(),
            ssh_key: p.ssh_key.clone(),
            ssh_known_hosts: p.ssh_known_hosts.clone(),
            access_mode: p.access_mode.clone(),
            schemas: p.schemas.clone(),
            deny_schemas: p.deny_schemas.clone(),
            deny_tables: p.deny_tables.clone(),
            pii_columns: p.pii_columns.clone(),
            max_rows: p.max_rows,
            statement_timeout_ms: p.statement_timeout_ms,
            credential_provider: p.credential_provider.clone(),
            sensitive_name_heuristics: p.sensitive_name_heuristics,
            personal_data_heuristics: p.personal_data_heuristics,
            unmask_columns: p.unmask_columns.clone(),
            allow_functions: p.allow_functions.clone(),
            show_diagnostic_values: p.show_diagnostic_values,
            folder: p.folder.clone(),
            tags: p.tags.clone(),
            password_stored: matches!(
                p.credential_provider.as_deref(),
                Some("keyring") | Some("os_keyring") | Some("encrypted_file")
            ),
            has_inline_password: p.password.is_some(),
        }
    }
}

impl From<SanitizedProfile> for ProfileConfig {
    fn from(s: SanitizedProfile) -> Self {
        ProfileConfig {
            url: s.url,
            host: s.host,
            port: s.port,
            dbname: s.dbname,
            user: s.user,
            password: None,
            password_command: s.password_command,
            password_file: s.password_file,
            sslmode: s.sslmode,
            sslcert: s.sslcert,
            sslkey: s.sslkey,
            sslrootcert: s.sslrootcert,
            ssh_host: s.ssh_host,
            ssh_port: s.ssh_port,
            ssh_user: s.ssh_user,
            ssh_key: s.ssh_key,
            ssh_known_hosts: s.ssh_known_hosts,
            access_mode: s.access_mode,
            schemas: s.schemas,
            deny_schemas: s.deny_schemas,
            deny_tables: s.deny_tables,
            pii_columns: s.pii_columns,
            max_rows: s.max_rows,
            statement_timeout_ms: s.statement_timeout_ms,
            credential_provider: s.credential_provider,
            sensitive_name_heuristics: s.sensitive_name_heuristics,
            personal_data_heuristics: s.personal_data_heuristics,
            unmask_columns: s.unmask_columns,
            allow_functions: s.allow_functions,
            show_diagnostic_values: s.show_diagnostic_values,
            folder: s.folder,
            tags: s.tags,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ProfileUpsertRequest {
    pub profile: SanitizedProfile,
    pub password: Option<String>,
    pub set_default: Option<bool>,
    pub confirm_elevated_access: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct SetPasswordRequest {
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct TestStartResponse {
    pub job_id: String,
    pub status: &'static str,
}

#[derive(Debug, Serialize)]
pub struct TestStatusResponse {
    pub job_id: String,
    pub status: &'static str,
    pub server_version: Option<String>,
    pub is_superuser: Option<bool>,
    pub latency_ms: Option<f64>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ClientsPreviewRequest {
    pub client_keys: Vec<String>,
    pub copy_only_keys: Vec<String>,
    pub profile_names: Vec<String>,
    pub launch: LaunchConfig,
}

#[derive(Debug, Deserialize)]
pub struct ClientsApplyRequest {
    pub preview: WirePreview,
    pub apply_keys: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ClientsApplyResponse {
    pub results: Vec<WireApplyResult>,
}

#[derive(Debug, Serialize)]
pub struct ImportResponse {
    pub imported: usize,
    pub backup: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ExportResponse {
    pub format: String,
    pub toml: String,
}

#[derive(Debug, Serialize)]
pub struct ErrorBody {
    pub error: String,
}

#[derive(Debug, Deserialize)]
pub struct ImportRequest {
    pub toml: String,
}

/// True when a connection URL carries a password.
fn url_has_password(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| u.password().is_some_and(|p| !p.is_empty()))
}

/// `url` with any password removed, for display. An unparseable URL is
/// replaced rather than shown, since it may still hold a secret.
fn url_without_password(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) => {
            if u.password().is_some() {
                let _ = u.set_password(None);
            }
            u.to_string()
        }
        Err(_) => "(connection URL)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_name_heuristics_round_trips_through_the_wizard_dto() {
        let profile = ProfileConfig {
            sensitive_name_heuristics: Some(false),
            ..ProfileConfig::default()
        };
        let sanitized = SanitizedProfile::from(&profile);
        assert_eq!(sanitized.sensitive_name_heuristics, Some(false));
        let restored = ProfileConfig::from(sanitized);
        assert_eq!(restored.sensitive_name_heuristics, Some(false));

        let enabled = SanitizedProfile::from(&ProfileConfig::default());
        assert_eq!(enabled.sensitive_name_heuristics, None);
        let json = serde_json::to_string(&enabled).unwrap();
        let parsed: SanitizedProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.sensitive_name_heuristics, None);
        assert_eq!(ProfileConfig::from(parsed).sensitive_name_heuristics, None);

        let opted_out = SanitizedProfile {
            sensitive_name_heuristics: Some(false),
            ..SanitizedProfile::default()
        };
        let json = serde_json::to_string(&opted_out).unwrap();
        assert!(json.contains("sensitive_name_heuristics"));
        let parsed: SanitizedProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(
            ProfileConfig::from(parsed).sensitive_name_heuristics,
            Some(false)
        );
    }

    #[test]
    fn sanitized_profile_round_trips_ssh_settings() {
        let profile = ProfileConfig {
            ssh_host: Some("bastion".into()),
            ssh_port: Some(2200),
            ssh_user: Some("ops".into()),
            ssh_key: Some("~/k".into()),
            ssh_known_hosts: Some("~/kh".into()),
            ..Default::default()
        };
        let json = serde_json::to_string(&SanitizedProfile::from(&profile)).unwrap();
        let parsed: SanitizedProfile = serde_json::from_str(&json).unwrap();
        let restored = ProfileConfig::from(parsed);
        assert_eq!(restored.ssh_host, profile.ssh_host);
        assert_eq!(restored.ssh_port, profile.ssh_port);
        assert_eq!(restored.ssh_user, profile.ssh_user);
        assert_eq!(restored.ssh_key, profile.ssh_key);
        assert_eq!(restored.ssh_known_hosts, profile.ssh_known_hosts);
    }

    #[test]
    fn sanitized_profile_round_trips_folder_and_tags() {
        let profile = ProfileConfig {
            folder: Some("prod/eu".into()),
            tags: vec!["prod".into()],
            ..Default::default()
        };
        let json = serde_json::to_string(&SanitizedProfile::from(&profile)).unwrap();
        let parsed: SanitizedProfile = serde_json::from_str(&json).unwrap();
        let restored = ProfileConfig::from(parsed);
        assert_eq!(restored.folder.as_deref(), Some("prod/eu"));
        assert_eq!(restored.tags, vec!["prod"]);
        let bare =
            serde_json::to_string(&SanitizedProfile::from(&ProfileConfig::default())).unwrap();
        assert!(!bare.contains("folder") && !bare.contains("tags"));
    }

    #[test]
    fn profile_summary_hides_url_password_and_reports_its_source() {
        let p = ProfileConfig {
            url: Some("postgres://app:Tr0ub4dor-dto-pw@db.example.com:5432/shop".into()),
            ..Default::default()
        };
        let item = ProfileListItem::new("shop".into(), true, &p);
        assert!(
            !item.host_or_url.contains("Tr0ub4dor-dto-pw"),
            "{}",
            item.host_or_url
        );
        assert!(
            item.host_or_url.contains("app@db.example.com"),
            "{}",
            item.host_or_url
        );
        assert_eq!(item.password_source, "inline");
        let json = serde_json::to_string(&item).unwrap();
        assert!(!json.contains("Tr0ub4dor-dto-pw"), "{json}");

        let p = ProfileConfig {
            url: Some("postgres://app@db.example.com/shop".into()),
            credential_provider: Some("keyring".into()),
            ..Default::default()
        };
        let item = ProfileListItem::new("shop".into(), true, &p);
        assert_eq!(item.password_source, "keyring");

        let p = ProfileConfig {
            url: Some("postgres://app@db.example.com/shop".into()),
            ..Default::default()
        };
        assert_eq!(
            ProfileListItem::new("shop".into(), true, &p).password_source,
            "none"
        );
        assert_eq!(url_without_password("not a url :pw@"), "(connection URL)");
    }

    /// The request examples in `docs/setup-api.md` must deserialize into the
    /// real request types, so the doc cannot drift from the API.
    #[test]
    fn setup_api_doc_examples_parse() {
        // Windows checkouts may have CRLF line endings.
        let doc = include_str!("../../../../docs/setup-api.md").replace("\r\n", "\n");
        let example = |marker: &str| -> String {
            let start = doc
                .find(marker)
                .unwrap_or_else(|| panic!("missing {marker}"));
            let rest = &doc[start..];
            let open = rest.find("```json\n").expect("json block") + "```json\n".len();
            let close = rest[open..].find("```").expect("block end");
            rest[open..open + close].to_string()
        };
        let preview: ClientsPreviewRequest =
            serde_json::from_str(&example("<!-- example: preview-request -->")).unwrap();
        assert_eq!(preview.client_keys, vec!["claude-desktop", "cursor"]);
        assert_eq!(preview.profile_names, vec!["shop"]);
        let apply: ClientsApplyRequest =
            serde_json::from_str(&example("<!-- example: apply-request -->")).unwrap();
        assert_eq!(apply.apply_keys, vec!["claude-desktop"]);
        assert_eq!(apply.preview.diffs.len(), 1);
        for key in &preview.client_keys {
            assert!(
                crate::client_targets::mergeable_targets()
                    .iter()
                    .any(|t| t.key == key.as_str()),
                "unknown client key in doc example: {key}"
            );
        }
    }
}
