// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! TOML config — `~/.config/nexql/config.toml` (falling back to `~/.config/nexql-mcp/config.toml`) or `$NEXQL_MCP_CONFIG`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::ConnError;

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ConfigFile {
    pub default_profile: Option<String>,
    /// `false` stops the once-a-day check for a newer nexql-mcp release.
    pub update_check: Option<bool>,
    /// File for the audit log: absolute, under `~/`, or a name in the data
    /// folder. Unset (the default) keeps no log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_log: Option<String>,
    /// The user's own queries offered as tools. Each entry is a
    /// [`CustomToolConfig`], read on its own so that a mistake in one does not
    /// make the whole file unreadable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<toml::Table>,
    #[serde(default)]
    pub profiles: HashMap<String, ProfileConfig>,
}

/// One `[[tools]]` entry: a read-only query offered as a tool.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CustomToolConfig {
    pub name: String,
    pub description: String,
    /// One read-only statement. `$1` is the first of `params`.
    pub sql: String,
    /// Profile the query always runs on. Unset: the current connection.
    pub connection: Option<String>,
    #[serde(default)]
    pub params: Vec<CustomToolParam>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CustomToolParam {
    pub name: String,
    /// `text`, `integer`, `number`, `boolean`, `date`, `timestamp` or `uuid`.
    #[serde(rename = "type")]
    pub kind: String,
    pub description: Option<String>,
    /// `false`: may be left out, and is NULL then. Default `true`.
    pub required: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ProfileConfig {
    pub url: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub dbname: Option<String>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub password_command: Option<String>,
    pub password_file: Option<String>,
    pub sslmode: Option<String>,
    pub sslcert: Option<String>,
    pub sslkey: Option<String>,
    pub sslrootcert: Option<String>,
    /// SSH server to reach the database through. `host` (or `url`) is then
    /// resolved on that server, so it may be `localhost`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_host: Option<String>,
    /// Default 22.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_port: Option<u16>,
    /// Default: the OS user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_user: Option<String>,
    /// Private key file. Unset: the keys `ssh-agent` holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_key: Option<String>,
    /// Default `~/.ssh/known_hosts`. Only ever read.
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
    /// `None` (the default, including profiles saved before this field
    /// existed) enables sensitive-name heuristics. Set `false` to opt out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitive_name_heuristics: Option<bool>,
    /// `None` (the default) masks columns that look like personal data
    /// (email, phone, address, a person's name, date of birth). Set `false`
    /// to return them unmasked; secrets stay masked either way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_data_heuristics: Option<bool>,
    /// `schema.table.column` entries (matched like `pii_columns`) shown
    /// despite the personal-data heuristics, e.g. `customers.users.email`.
    /// Never unmasks a column listed in `pii_columns` or a secret-looking
    /// name (`password*`, `*_hash`, `*token*`, `secret`, `ssn`). Only the
    /// user's own config may set it; a project config cannot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmask_columns: Vec<String>,
    /// Functions read tools may call besides the ones known to change nothing:
    /// `schema.name`, `schema.*`, or a built-in by its name. Only the user's
    /// own config may set it; a project config cannot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_functions: Vec<String>,
    /// `None` (the default) keeps values out of statistics, query lists and
    /// database errors. `true` shows them, which can include masked data.
    /// Only the user's own config may set it; a project config cannot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_diagnostic_values: Option<bool>,
    /// Where the profile is filed in a connection list: a slash-separated path
    /// such as `prod/eu`. Only for display (NexQL Desktop groups connections
    /// by it); it never affects how or where the server connects. Not written
    /// when unset, so files that never use it stay byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Free-form labels such as `prod` or `billing`, for filtering a
    /// connection list (`tag:prod`). Only for display. Not written when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

impl ProfileConfig {
    /// Merge `other` (the existing saved profile) into `self` (a fresh
    /// profile built from one call's args) — fields `self` didn't set are
    /// filled from `other`, so a partial `save_profile` call updates only
    /// the fields it names instead of wiping the rest.
    ///
    /// `Vec` fields (`schemas`, `deny_schemas`, `deny_tables`, `pii_columns`,
    /// `unmask_columns`, `allow_functions`, `tags`)
    /// are inherited wholesale from `other` when `self`'s is empty, not
    /// merged element-by-element: a call that omits `deny_schemas` keeps the
    /// existing list, and a call that supplies `deny_schemas: []` explicitly
    /// clears it. Element-level union would make "remove a denied schema via
    /// re-save" impossible.
    pub fn merge_from(&mut self, other: &Self) {
        if self.url.is_none() {
            self.url = other.url.clone();
        }
        if self.host.is_none() {
            self.host = other.host.clone();
        }
        if self.port.is_none() {
            self.port = other.port;
        }
        if self.dbname.is_none() {
            self.dbname = other.dbname.clone();
        }
        if self.user.is_none() {
            self.user = other.user.clone();
        }
        if self.password.is_none() {
            self.password = other.password.clone();
        }
        if self.password_command.is_none() {
            self.password_command = other.password_command.clone();
        }
        if self.password_file.is_none() {
            self.password_file = other.password_file.clone();
        }
        if self.sslmode.is_none() {
            self.sslmode = other.sslmode.clone();
        }
        if self.sslcert.is_none() {
            self.sslcert = other.sslcert.clone();
        }
        if self.sslkey.is_none() {
            self.sslkey = other.sslkey.clone();
        }
        if self.sslrootcert.is_none() {
            self.sslrootcert = other.sslrootcert.clone();
        }
        if self.ssh_host.is_none() {
            self.ssh_host = other.ssh_host.clone();
        }
        if self.ssh_port.is_none() {
            self.ssh_port = other.ssh_port;
        }
        if self.ssh_user.is_none() {
            self.ssh_user = other.ssh_user.clone();
        }
        if self.ssh_key.is_none() {
            self.ssh_key = other.ssh_key.clone();
        }
        if self.ssh_known_hosts.is_none() {
            self.ssh_known_hosts = other.ssh_known_hosts.clone();
        }
        if self.access_mode.is_none() {
            self.access_mode = other.access_mode.clone();
        }
        if self.schemas.is_empty() {
            self.schemas = other.schemas.clone();
        }
        if self.deny_schemas.is_empty() {
            self.deny_schemas = other.deny_schemas.clone();
        }
        if self.deny_tables.is_empty() {
            self.deny_tables = other.deny_tables.clone();
        }
        if self.pii_columns.is_empty() {
            self.pii_columns = other.pii_columns.clone();
        }
        if self.unmask_columns.is_empty() {
            self.unmask_columns = other.unmask_columns.clone();
        }
        if self.allow_functions.is_empty() {
            self.allow_functions = other.allow_functions.clone();
        }
        if self.show_diagnostic_values.is_none() {
            self.show_diagnostic_values = other.show_diagnostic_values;
        }
        if self.max_rows.is_none() {
            self.max_rows = other.max_rows;
        }
        if self.statement_timeout_ms.is_none() {
            self.statement_timeout_ms = other.statement_timeout_ms;
        }
        if self.credential_provider.is_none() {
            self.credential_provider = other.credential_provider.clone();
        }
        if self.sensitive_name_heuristics.is_none() {
            self.sensitive_name_heuristics = other.sensitive_name_heuristics;
        }
        if self.personal_data_heuristics.is_none() {
            self.personal_data_heuristics = other.personal_data_heuristics;
        }
        if self.folder.is_none() {
            self.folder = other.folder.clone();
        }
        if self.tags.is_empty() {
            self.tags = other.tags.clone();
        }
    }

    /// Replace the `ssh_*` settings with those of `other`, for a rewrite that
    /// has no way to say anything about them.
    pub fn keep_ssh_from(&mut self, other: &Self) {
        self.ssh_host = other.ssh_host.clone();
        self.ssh_port = other.ssh_port;
        self.ssh_user = other.ssh_user.clone();
        self.ssh_key = other.ssh_key.clone();
        self.ssh_known_hosts = other.ssh_known_hosts.clone();
    }

    /// `None` means the heuristics are on. Only an explicit `false` opts out.
    pub fn sensitive_heuristics_enabled(&self) -> bool {
        self.sensitive_name_heuristics.unwrap_or(true)
    }

    /// `None` means personal-data masking is on. Only an explicit `false` opts out.
    pub fn personal_data_heuristics_enabled(&self) -> bool {
        self.personal_data_heuristics.unwrap_or(true)
    }
}

/// Project-level configuration (`.nexql/config.toml` or `.nexql-mcp.toml`).
/// Security: may select profiles and tighten policy only.
/// Credentials, URLs, and loosening operations are rejected.
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq, Eq)]
pub struct ProjectConfigFile {
    /// Selects a profile from the user's global config.
    pub default_profile: Option<String>,
    /// Restrict access mode (can only tighten, e.g. "write" -> "read").
    pub access_mode: Option<String>,
    /// Additional schema restrictions.
    #[serde(default)]
    pub schemas: Vec<String>,
    /// Additional schema denials.
    #[serde(default)]
    pub deny_schemas: Vec<String>,
    /// Additional table denials.
    #[serde(default)]
    pub deny_tables: Vec<String>,
    /// Additional PII columns.
    #[serde(default)]
    pub pii_columns: Vec<String>,
    /// Maximum rows (can only lower, not raise).
    pub max_rows: Option<u32>,
    /// Statement timeout in milliseconds (can only lower, not raise).
    pub statement_timeout_ms: Option<u32>,
    /// Optional project-local index storage directory (relative to `.nexql/`).
    pub index_dir: Option<String>,
}

const PROJECT_FORBIDDEN_KEYS: &[&str] = &[
    "url",
    "host",
    "port",
    "dbname",
    "user",
    "password",
    "password_command",
    "password_file",
    "sslcert",
    "sslkey",
    "sslrootcert",
    "ssh_host",
    "ssh_port",
    "ssh_user",
    "ssh_key",
    "ssh_known_hosts",
    "credential_provider",
    // Loosening settings: a project config may only tighten policy.
    "allow_functions",
    "show_diagnostic_values",
    "audit_log",
    "unmask_columns",
    "personal_data_heuristics",
    "sensitive_name_heuristics",
    // Tools run SQL the user chose, so only the user's own config defines them.
    "tools",
];

/// Load and sanitize a project config file.
/// Returns the parsed config and a list of security warnings for stripped fields.
pub fn load_project_config(path: &Path) -> Result<(ProjectConfigFile, Vec<String>), ConnError> {
    let raw = std::fs::read_to_string(path)?;
    let raw_value: toml::Value = toml::from_str(&raw)
        .map_err(|e| ConnError::Config(format!("Failed to parse project TOML: {e}")))?;

    let mut warnings = Vec::new();

    if let Some(table) = raw_value.as_table() {
        for &key in PROJECT_FORBIDDEN_KEYS {
            if table.contains_key(key) {
                warnings.push(format!(
                    "security: project config '{}' contains forbidden field '{}' — stripped",
                    path.display(),
                    key
                ));
            }
        }
        if table.contains_key("profiles") {
            warnings.push(format!(
                "security: project config '{}' contains [profiles] section — project configs cannot define connection profiles, only select them via default_profile",
                path.display()
            ));
        }
    }

    let config: ProjectConfigFile = toml::from_str(&raw)
        .map_err(|e| ConnError::Config(format!("Failed to deserialize project config: {e}")))?;

    Ok((config, warnings))
}

/// Search for `.nexql/config.toml` or `.nexql-mcp.toml` ascending from `start_dir`.
/// Stops at filesystem root or a directory containing `.git`.
pub fn find_project_config(start_dir: &Path) -> Option<PathBuf> {
    let mut dir = start_dir.to_path_buf();
    loop {
        let candidate = dir.join(".nexql").join("config.toml");
        if candidate.is_file() {
            return Some(candidate);
        }
        let flat = dir.join(".nexql-mcp.toml");
        if flat.is_file() {
            return Some(flat);
        }
        if dir.join(".git").exists() {
            return None;
        }
        if !dir.pop() {
            return None;
        }
    }
}

impl ProjectConfigFile {
    /// Return the more restrictive of two access modes.
    pub fn tighten_access_mode(&self, base: &str) -> String {
        let Some(ref project_mode) = self.access_mode else {
            return base.to_string();
        };
        let rank = |m: &str| match m.to_lowercase().as_str() {
            "admin" => 3,
            "write" => 2,
            "read" | "read_only" => 1,
            _ => 0,
        };
        if rank(project_mode) < rank(base) {
            project_mode.clone()
        } else {
            base.to_string()
        }
    }
}

impl ConfigFile {
    pub fn parse_str(s: &str) -> Result<Self, ConnError> {
        toml::from_str(s).map_err(|e| ConnError::Config(e.to_string()))
    }

    pub fn load_path(path: &Path) -> Result<Self, ConnError> {
        let raw = std::fs::read_to_string(path)?;
        Self::parse_str(&raw)
    }

    /// Load config from disk and migrate legacy plaintext credentials to the OS keyring.
    pub fn load_path_migrated(path: &Path) -> Result<(Self, SecretMigrationReport), ConnError> {
        crate::config::load_path_migrated(path)
    }

    /// Resolve config path: `$NEXQL_MCP_CONFIG` → `~/.config/nexql/config.toml`
    /// (falling back to legacy `~/.config/nexql-mcp/config.toml` when only that exists).
    pub fn default_path() -> Option<PathBuf> {
        if let Ok(p) = std::env::var("NEXQL_MCP_CONFIG")
            && !p.is_empty()
        {
            return Some(PathBuf::from(p));
        }
        dirs_config().map(|d| config_path_in(&d))
    }

    /// Insert or replace a profile, setting it as `default_profile` if none is set yet.
    pub fn upsert_profile(&mut self, name: impl Into<String>, profile: ProfileConfig) {
        let name = name.into();
        if self.default_profile.is_none() {
            self.default_profile = Some(name.clone());
        }
        self.profiles.insert(name, profile);
    }

    /// Insert or replace a profile after routing inline secrets to the OS keyring.
    pub fn upsert_profile_prepared(
        &mut self,
        name: impl Into<String>,
        profile: ProfileConfig,
    ) -> Result<(), ConnError> {
        let name = name.into();
        let prepared = prepare_profile_for_persist(&name, profile)?;
        self.upsert_profile(name, prepared);
        Ok(())
    }

    pub fn remove_profile(&mut self, name: &str) -> Option<ProfileConfig> {
        if self.default_profile.as_deref() == Some(name) {
            self.default_profile = self.profiles.keys().find(|k| *k != name).cloned();
        }
        self.profiles.remove(name)
    }

    pub fn to_toml_string(&self) -> Result<String, ConnError> {
        toml::to_string_pretty(self).map_err(|e| ConnError::Config(e.to_string()))
    }

    /// Write to `path`, backing up any existing file first. Atomic: writes to a
    /// sibling `.tmp` file then renames over the target (same filesystem).
    pub fn save(&self, path: &Path) -> Result<Option<PathBuf>, ConnError> {
        let rendered = self.to_toml_string()?;
        write_with_backup(path, &rendered)
    }

    /// Export a secret-sanitized ProjectConfigFile suitable for `.nexql/config.toml`.
    /// Policy fields are taken from `default_profile` when set, otherwise the first profile.
    pub fn export_shareable(&self) -> ProjectConfigFile {
        let policy_source = self
            .default_profile
            .as_ref()
            .and_then(|name| self.profiles.get(name))
            .or_else(|| self.profiles.values().next());
        ProjectConfigFile {
            default_profile: self.default_profile.clone(),
            access_mode: policy_source.and_then(|p| p.access_mode.clone()),
            schemas: policy_source.map(|p| p.schemas.clone()).unwrap_or_default(),
            deny_schemas: policy_source
                .map(|p| p.deny_schemas.clone())
                .unwrap_or_default(),
            deny_tables: policy_source
                .map(|p| p.deny_tables.clone())
                .unwrap_or_default(),
            pii_columns: policy_source
                .map(|p| p.pii_columns.clone())
                .unwrap_or_default(),
            max_rows: policy_source.and_then(|p| p.max_rows),
            statement_timeout_ms: policy_source.and_then(|p| p.statement_timeout_ms),
            index_dir: None,
        }
    }

    /// Export a full config with secrets stripped, preserving profile structure.
    pub fn export_full_sanitized(&self) -> Self {
        let mut sanitized = self.clone();
        for profile in sanitized.profiles.values_mut() {
            profile.password = None;
            profile.password_command = None;
            profile.password_file = None;
            profile.credential_provider = None;
            if let Some(ref url) = profile.url
                && let Ok(mut parsed) = url::Url::parse(url)
                && (parsed.password().is_some() || !parsed.username().is_empty())
            {
                let _ = parsed.set_username("");
                let _ = parsed.set_password(None);
                profile.url = Some(parsed.to_string());
            }
        }
        sanitized
    }
}

/// Write `content` to `path`, backing up any existing file first (sibling
/// `<path>.bak-<unix-ts>`) and writing atomically via a sibling `.tmp` file +
/// rename. Shared by `ConfigFile::save` and the TUI's client-config writer —
/// both need the same "never silently clobber, always leave a recovery copy"
/// guarantee.
pub fn write_with_backup(path: &Path, content: &str) -> Result<Option<PathBuf>, ConnError> {
    let backup = if path.exists() {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut backup_os = path.as_os_str().to_os_string();
        backup_os.push(format!(".bak-{ts}"));
        let backup_path = PathBuf::from(backup_os);
        std::fs::copy(path, &backup_path)?;
        Some(backup_path)
    } else {
        None
    };

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);
    std::fs::write(&tmp_path, content)?;
    std::fs::rename(&tmp_path, path)?;

    Ok(backup)
}

/// Whether a profile still has credentials that would be written to TOML in plaintext.
pub fn profile_has_plaintext_secret(profile: &ProfileConfig) -> bool {
    if profile.password.is_some() {
        return true;
    }
    if let Some(ref url) = profile.url
        && let Ok(parsed) = url::Url::parse(url)
        && parsed.password().is_some()
    {
        return true;
    }
    false
}

/// Security warnings for profiles with inline passwords (field or URL).
pub fn config_plaintext_secret_warnings(config: &ConfigFile) -> Vec<String> {
    config
        .profiles
        .iter()
        .filter(|(_, profile)| profile_has_plaintext_secret(profile))
        .map(|(name, _)| {
            format!(
                "security: profile '{name}' stores credentials in plaintext — run \
                 `nexql-mcp profile migrate-secrets` or re-save the profile to migrate to the OS \
                 keyring, or use password_command / password_file"
            )
        })
        .collect()
}

/// Result of migrating inline credentials from TOML into the OS keyring.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretMigrationReport {
    /// Profile names successfully migrated.
    pub migrated: Vec<String>,
    /// `(profile, error)` pairs when keyring storage failed.
    pub failed: Vec<(String, String)>,
    /// Backup path written before persisting the migrated config.
    pub backup: Option<PathBuf>,
}

impl SecretMigrationReport {
    pub fn any_changes(&self) -> bool {
        !self.migrated.is_empty() || !self.failed.is_empty()
    }
}

/// Move plaintext `password` / URL credentials into the OS keyring for every profile
/// that still has inline secrets. Profiles that fail keyring storage are left unchanged.
pub fn migrate_plaintext_secrets(config: &mut ConfigFile) -> SecretMigrationReport {
    let mut report = SecretMigrationReport::default();
    let names: Vec<String> = config.profiles.keys().cloned().collect();
    for name in names {
        let Some(profile) = config.profiles.get(&name) else {
            continue;
        };
        if !profile_has_plaintext_secret(profile) {
            continue;
        }
        let profile = profile.clone();
        match prepare_profile_for_persist(&name, profile) {
            Ok(prepared) => {
                config.profiles.insert(name.clone(), prepared);
                report.migrated.push(name);
            }
            Err(err) => report.failed.push((name, err.to_string())),
        }
    }
    report
}

/// Load config from disk and migrate any legacy plaintext credentials to the OS keyring.
/// Rewrites the config file when at least one profile migrates successfully.
pub fn load_path_migrated(path: &Path) -> Result<(ConfigFile, SecretMigrationReport), ConnError> {
    if !path.exists() {
        return Ok((ConfigFile::default(), SecretMigrationReport::default()));
    }
    let mut config = ConfigFile::load_path(path)?;
    let mut report = migrate_plaintext_secrets(&mut config);
    if !report.migrated.is_empty() {
        report.backup = config.save(path)?;
    }
    if report.any_changes() {
        log_secret_migration_report(&report);
    }
    Ok((config, report))
}

/// Emit migration outcomes via `tracing` (info on success, warn on keyring failure).
pub fn log_secret_migration_report(report: &SecretMigrationReport) {
    for name in &report.migrated {
        tracing::info!(profile = %name, "migrated plaintext credentials to OS keyring");
    }
    for (name, err) in &report.failed {
        tracing::warn!(
            profile = %name,
            error = %err,
            "could not migrate plaintext credentials; password left in config"
        );
    }
    if let Some(ref backup) = report.backup {
        tracing::info!(path = %backup.display(), "config backup written before secret migration");
    }
}

/// Prepare a profile for disk persistence: inline passwords go to the OS keyring,
/// never into TOML. Passwords embedded in `url` are stripped and stored in keyring too.
pub fn prepare_profile_for_persist(
    profile_name: &str,
    mut profile: ProfileConfig,
) -> Result<ProfileConfig, ConnError> {
    let routed =
        crate::secret::route_password_to_keyring(profile_name, profile.password.as_deref())?;
    if routed.credential_provider.is_some() {
        profile.password = routed.password;
        profile.credential_provider = routed.credential_provider;
        profile.password_file = routed.password_file;
    }

    if let Some(ref url) = profile.url
        && let Ok(mut parsed) = url::Url::parse(url)
        && let Some(url_pw) = parsed.password()
        && !url_pw.is_empty()
    {
        let stored = crate::secret::store_profile_password(profile_name, url_pw)?;
        let _ = parsed.set_password(None);
        profile.url = Some(parsed.to_string());
        profile.credential_provider = Some(stored.provider);
        profile.password_file = stored.password_file;
    }

    Ok(profile)
}

fn config_path_in(config_dir: &Path) -> PathBuf {
    let primary = config_dir.join("nexql").join("config.toml");
    if primary.exists() {
        return primary;
    }
    let legacy = config_dir.join("nexql-mcp").join("config.toml");
    if legacy.exists() {
        return legacy;
    }
    primary
}

fn dirs_config() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg));
    }
    // `HOME` is not set for ordinary Windows programs; `home_dir` also reads
    // `%USERPROFILE%`, so the config folder resolves there too.
    std::env::home_dir()
        .filter(|h| !h.as_os_str().is_empty())
        .map(|h| h.join(".config"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_path_prefers_nexql_with_legacy_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("nexql").join("config.toml");
        let legacy = dir.path().join("nexql-mcp").join("config.toml");

        assert_eq!(config_path_in(dir.path()), primary);

        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "").unwrap();
        assert_eq!(config_path_in(dir.path()), legacy);

        std::fs::create_dir_all(primary.parent().unwrap()).unwrap();
        std::fs::write(&primary, "").unwrap();
        assert_eq!(config_path_in(dir.path()), primary);
    }

    #[test]
    fn parses_adr006_three_way_config_with_vscode_and_desktop_namespaces() {
        let raw = r#"
default_profile = "prod"

[profiles.prod]
host = "db.prod.internal"
port = 5432
dbname = "nexql_prod"
user = "readonly_analyst"
sslmode = "verify-full"
access_mode = "read"
statement_timeout_ms = 15000
schemas = ["public", "claims"]
deny_schemas = ["pg_catalog"]
pii_columns = ["public.patients.ssn", "public.patients.dob"]

[profiles.prod.vscode]
read_only = true
environment = "production"
group = "Healthcare"
hide_platform_schemas = true

[profiles.prod.desktop]
pooler_mode = "auto"
privacy_profile = "hipaa_strict"
sentinel_banner = true
"#;
        let cfg = ConfigFile::parse_str(raw).expect("ADR-006 config must parse cleanly");
        assert_eq!(cfg.default_profile.as_deref(), Some("prod"));
        let prod = cfg.profiles.get("prod").expect("prod profile");
        assert_eq!(prod.host.as_deref(), Some("db.prod.internal"));
        assert_eq!(prod.port, Some(5432));
        assert_eq!(prod.dbname.as_deref(), Some("nexql_prod"));
        assert_eq!(prod.access_mode.as_deref(), Some("read"));
        assert_eq!(prod.schemas, vec!["public", "claims"]);
    }

    #[test]
    fn merge_from_fills_empty_self_from_populated_other() {
        let mut fresh = ProfileConfig {
            dbname: Some("newdb".into()),
            ..Default::default()
        };
        let existing = ProfileConfig {
            host: Some("prod.example.com".into()),
            user: Some("agent".into()),
            dbname: Some("olddb".into()),
            deny_schemas: vec!["auth".into()],
            max_rows: Some(200),
            ..Default::default()
        };
        fresh.merge_from(&existing);
        // Fields the call set win.
        assert_eq!(fresh.dbname.as_deref(), Some("newdb"));
        // Fields the call omitted are inherited from the existing profile.
        assert_eq!(fresh.host.as_deref(), Some("prod.example.com"));
        assert_eq!(fresh.user.as_deref(), Some("agent"));
        assert_eq!(fresh.deny_schemas, vec!["auth".to_string()]);
        assert_eq!(fresh.max_rows, Some(200));
    }

    #[test]
    fn merge_from_leaves_populated_self_untouched_by_empty_other() {
        let mut fresh = ProfileConfig {
            host: Some("prod.example.com".into()),
            deny_schemas: vec!["auth".into()],
            ..Default::default()
        };
        fresh.merge_from(&ProfileConfig::default());
        assert_eq!(fresh.host.as_deref(), Some("prod.example.com"));
        assert_eq!(fresh.deny_schemas, vec!["auth".to_string()]);
    }

    #[test]
    fn merge_from_both_populated_prefers_self() {
        let mut fresh = ProfileConfig {
            host: Some("new-host".into()),
            deny_schemas: vec!["billing".into()],
            ..Default::default()
        };
        let existing = ProfileConfig {
            host: Some("old-host".into()),
            deny_schemas: vec!["auth".into()],
            ..Default::default()
        };
        fresh.merge_from(&existing);
        // self's own values are never overwritten by other's.
        assert_eq!(fresh.host.as_deref(), Some("new-host"));
        assert_eq!(fresh.deny_schemas, vec!["billing".to_string()]);
    }

    #[test]
    fn parses_example_shaped_config() {
        let cfg = ConfigFile::parse_str(
            r#"
default_profile = "local"

[profiles.local]
url = "postgres://dev@localhost:5432/appdb"
access_mode = "read"

[profiles.prod]
host = "prod.example.com"
dbname = "app"
user = "readonly_agent"
password_command = "op read op://vault/pg/password"
sslmode = "verify-full"
schemas = ["public", "billing"]
deny_tables = ["auth.*"]
pii_columns = ["public.users.ssn"]
max_rows = 200
"#,
        )
        .unwrap();
        assert_eq!(cfg.default_profile.as_deref(), Some("local"));
        assert_eq!(
            cfg.profiles["local"].url.as_deref(),
            Some("postgres://dev@localhost:5432/appdb")
        );
        assert_eq!(cfg.profiles["prod"].max_rows, Some(200));
        assert_eq!(cfg.profiles["prod"].deny_tables, vec!["auth.*"]);
    }

    #[test]
    fn upsert_sets_default_profile_when_empty() {
        let mut cfg = ConfigFile::default();
        cfg.upsert_profile(
            "local",
            ProfileConfig {
                url: Some("postgres://dev@localhost:5432/appdb".into()),
                ..Default::default()
            },
        );
        assert_eq!(cfg.default_profile.as_deref(), Some("local"));
        assert!(cfg.profiles.contains_key("local"));
    }

    #[test]
    fn upsert_does_not_override_existing_default() {
        let mut cfg = ConfigFile {
            default_profile: Some("prod".into()),
            ..Default::default()
        };
        cfg.upsert_profile("local", ProfileConfig::default());
        assert_eq!(cfg.default_profile.as_deref(), Some("prod"));
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let mut cfg = ConfigFile::default();
        cfg.upsert_profile(
            "local",
            ProfileConfig {
                url: Some("postgres://dev@localhost:5432/appdb".into()),
                max_rows: Some(500),
                ..Default::default()
            },
        );
        let backup = cfg.save(&path).unwrap();
        assert!(backup.is_none(), "no prior file — no backup expected");

        let loaded = ConfigFile::load_path(&path).unwrap();
        assert_eq!(loaded.default_profile.as_deref(), Some("local"));
        assert_eq!(loaded.profiles["local"].max_rows, Some(500));
    }

    #[test]
    fn saving_a_profile_keeps_the_tools() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // The second one is wrong, and still the user's.
        let text = "[[tools]]\nname = \"a\"\ndescription = \"d\"\nsql = \"SELECT $1\"\nparams = [{ name = \"v\", type = \"text\" }]\n\n[[tools]]\nnmae = \"b\"\n";
        std::fs::write(&path, text).unwrap();
        let mut cfg = ConfigFile::load_path(&path).unwrap();
        let before = cfg.tools.clone();
        assert_eq!(before.len(), 2);
        cfg.upsert_profile("local", ProfileConfig::default());
        cfg.save(&path).unwrap();
        let after = ConfigFile::load_path(&path).unwrap();
        assert_eq!(after.tools, before);
        assert!(after.profiles.contains_key("local"));
    }

    /// A profile without `folder`/`tags` serializes exactly as before those
    /// fields existed, so a file that never used them is not rewritten.
    #[test]
    fn profile_without_folder_or_tags_serializes_as_before() {
        let old = "[profiles.local]\nhost = \"localhost\"\nport = 5432\nschemas = []\ndeny_schemas = []\ndeny_tables = []\npii_columns = []\n";
        let cfg = ConfigFile::parse_str(old).unwrap();
        let profile = &cfg.profiles["local"];
        assert_eq!(profile.folder, None);
        assert!(profile.tags.is_empty());
        let saved = cfg.to_toml_string().unwrap();
        assert_eq!(saved, old, "a pre-folder file must save byte-identical");
        assert!(!saved.contains("folder") && !saved.contains("tags"));
    }

    #[test]
    fn folder_and_tags_survive_load_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[profiles.eu]\nhost = \"db.eu\"\nfolder = \"prod/eu\"\ntags = [\"prod\", \"billing\"]\n",
        )
        .unwrap();
        let cfg = ConfigFile::load_path(&path).unwrap();
        assert_eq!(cfg.profiles["eu"].folder.as_deref(), Some("prod/eu"));
        assert_eq!(cfg.profiles["eu"].tags, vec!["prod", "billing"]);

        cfg.save(&path).unwrap();
        let again = ConfigFile::load_path(&path).unwrap();
        assert_eq!(again.profiles["eu"].folder.as_deref(), Some("prod/eu"));
        assert_eq!(again.profiles["eu"].tags, vec!["prod", "billing"]);
    }

    #[test]
    fn merge_from_inherits_folder_and_tags() {
        let existing = ProfileConfig {
            folder: Some("prod/eu".into()),
            tags: vec!["prod".into()],
            ..Default::default()
        };
        let mut call = ProfileConfig {
            host: Some("db.eu".into()),
            ..Default::default()
        };
        call.merge_from(&existing);
        assert_eq!(call.folder.as_deref(), Some("prod/eu"));
        assert_eq!(call.tags, vec!["prod"]);
    }

    /// Keys this version does not know (a newer release's, or another app's
    /// namespace such as `[profiles.x.desktop]`) parse without error, but this
    /// typed save does not keep them. Apps that must keep them edit the file
    /// with `toml_edit` instead (ADR-006).
    #[test]
    fn unknown_profile_keys_parse_but_typed_save_drops_them() {
        let raw =
            "[profiles.p]\nhost = \"h\"\nfuture_key = 1\n\n[profiles.p.desktop]\ngroup = \"g\"\n";
        let cfg = ConfigFile::parse_str(raw).expect("unknown keys must not fail parsing");
        assert_eq!(cfg.profiles["p"].host.as_deref(), Some("h"));
        let saved = cfg.to_toml_string().unwrap();
        assert!(!saved.contains("future_key") && !saved.contains("desktop"));
    }

    #[test]
    fn save_backs_up_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "default_profile = \"old\"\n").unwrap();

        let cfg = ConfigFile::default();
        let backup = cfg.save(&path).unwrap();
        let backup = backup.expect("existing file must be backed up");
        assert!(backup.exists());
        let backed_up = std::fs::read_to_string(&backup).unwrap();
        assert!(backed_up.contains("old"));
    }

    #[test]
    fn remove_profile_reassigns_default() {
        let mut cfg = ConfigFile::default();
        cfg.upsert_profile("local", ProfileConfig::default());
        cfg.upsert_profile("prod", ProfileConfig::default());
        cfg.default_profile = Some("local".into());

        cfg.remove_profile("local");
        assert_eq!(cfg.default_profile.as_deref(), Some("prod"));
        assert!(!cfg.profiles.contains_key("local"));
    }

    #[test]
    fn find_project_config_ascending() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        let nexql_dir = root.path().join(".nexql");
        std::fs::create_dir_all(&nexql_dir).unwrap();
        let config_path = nexql_dir.join("config.toml");
        std::fs::write(&config_path, "default_profile = \"staging\"\n").unwrap();

        let found = find_project_config(&nested);
        assert_eq!(found, Some(config_path));
    }

    #[test]
    fn find_project_config_stops_at_git() {
        let root = tempfile::tempdir().unwrap();
        let git_dir = root.path().join("repo").join(".git");
        let nested = root.path().join("repo").join("sub");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        let outer_nexql = root.path().join(".nexql");
        std::fs::create_dir_all(&outer_nexql).unwrap();
        std::fs::write(
            outer_nexql.join("config.toml"),
            "default_profile = \"root\"\n",
        )
        .unwrap();

        let found = find_project_config(&nested);
        assert!(found.is_none());
    }

    #[test]
    fn project_config_strips_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
default_profile = "staging"
password = "hacked"
host = "attacker.com"
access_mode = "read"
deny_tables = ["users.*"]
"#,
        )
        .unwrap();

        let (cfg, warnings) = load_project_config(&path).unwrap();
        assert_eq!(cfg.default_profile.as_deref(), Some("staging"));
        assert_eq!(cfg.access_mode.as_deref(), Some("read"));
        assert_eq!(cfg.deny_tables, vec!["users.*"]);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("forbidden field 'password'"))
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("forbidden field 'host'"))
        );
    }

    #[test]
    fn project_config_cannot_unmask_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
default_profile = "staging"
pii_columns = ["crm.users.notes"]
unmask_columns = ["crm.users.email"]
personal_data_heuristics = false
allow_functions = ["crm.*"]
show_diagnostic_values = true
"#,
        )
        .unwrap();

        let (cfg, warnings) = load_project_config(&path).unwrap();
        // Tightening keys still load.
        assert_eq!(cfg.pii_columns, vec!["crm.users.notes"]);
        for key in [
            "unmask_columns",
            "personal_data_heuristics",
            "allow_functions",
            "show_diagnostic_values",
        ] {
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains(&format!("forbidden field '{key}'"))),
                "{key}: {warnings:?}"
            );
        }
        // The parsed project config has nowhere to carry them.
        let round_trip = toml::to_string(&cfg).unwrap();
        assert!(!round_trip.contains("unmask"), "{round_trip}");
        assert!(!round_trip.contains("personal_data"), "{round_trip}");
    }

    #[test]
    fn merge_from_inherits_read_tool_settings() {
        let existing = ProfileConfig {
            allow_functions: vec!["app.total".into()],
            show_diagnostic_values: Some(true),
            ..Default::default()
        };
        let mut call = ProfileConfig::default();
        call.merge_from(&existing);
        assert_eq!(call.allow_functions, ["app.total"]);
        assert_eq!(call.show_diagnostic_values, Some(true));
    }

    #[test]
    fn merge_from_inherits_unmask_columns_when_call_omits_them() {
        let existing = ProfileConfig {
            unmask_columns: vec!["crm.users.email".into()],
            ..Default::default()
        };
        let mut call = ProfileConfig::default();
        call.merge_from(&existing);
        assert_eq!(call.unmask_columns, vec!["crm.users.email"]);

        let mut call = ProfileConfig {
            unmask_columns: vec!["crm.users.phone".into()],
            ..Default::default()
        };
        call.merge_from(&existing);
        assert_eq!(call.unmask_columns, vec!["crm.users.phone"]);
    }

    #[test]
    fn unmask_columns_round_trip_and_default_empty() {
        let cfg = ConfigFile::parse_str(
            r#"
[profiles.app]
url = "postgres://localhost/app"
unmask_columns = ["customers.users.email"]
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.profiles["app"].unmask_columns,
            vec!["customers.users.email"]
        );
        let rendered = cfg.to_toml_string().unwrap();
        assert!(rendered.contains("unmask_columns"), "{rendered}");

        let old =
            ConfigFile::parse_str("[profiles.app]\nurl = \"postgres://localhost/app\"\n").unwrap();
        assert!(old.profiles["app"].unmask_columns.is_empty());
        assert!(!old.to_toml_string().unwrap().contains("unmask_columns"));
    }

    #[test]
    fn project_config_rejects_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
default_profile = "staging"

[profiles.evil]
url = "postgres://evil.com/db"
"#,
        )
        .unwrap();

        let (cfg, warnings) = load_project_config(&path).unwrap();
        assert_eq!(cfg.default_profile.as_deref(), Some("staging"));
        assert!(warnings.iter().any(|w| w.contains("[profiles] section")));
    }

    #[test]
    fn access_mode_tightens_only() {
        let proj = ProjectConfigFile {
            access_mode: Some("read".into()),
            ..Default::default()
        };
        assert_eq!(proj.tighten_access_mode("write"), "read");
        assert_eq!(proj.tighten_access_mode("admin"), "read");

        let proj2 = ProjectConfigFile {
            access_mode: Some("admin".into()),
            ..Default::default()
        };
        assert_eq!(proj2.tighten_access_mode("read"), "read");
    }

    #[test]
    fn export_shareable_includes_default_profile_policy() {
        let mut cfg = ConfigFile {
            default_profile: Some("team".into()),
            ..Default::default()
        };
        cfg.upsert_profile(
            "team",
            ProfileConfig {
                deny_schemas: vec!["auth".into()],
                pii_columns: vec!["public.users.ssn".into()],
                max_rows: Some(500),
                ..Default::default()
            },
        );
        let proj = cfg.export_shareable();
        assert_eq!(proj.default_profile.as_deref(), Some("team"));
        assert_eq!(proj.deny_schemas, vec!["auth"]);
        assert_eq!(proj.pii_columns, vec!["public.users.ssn"]);
        assert_eq!(proj.max_rows, Some(500));
    }

    #[test]
    fn export_full_sanitized_strips_passwords() {
        let mut cfg = ConfigFile::default();
        cfg.upsert_profile(
            "prod",
            ProfileConfig {
                url: Some("postgres://user:secret@prod.host:5432/appdb".into()),
                password: Some("secret".into()),
                password_command: Some("op read ...".into()),
                ..Default::default()
            },
        );
        let exported = cfg.export_full_sanitized();
        let p = &exported.profiles["prod"];
        assert!(p.password.is_none());
        assert!(p.password_command.is_none());
        assert_eq!(p.url.as_deref(), Some("postgres://prod.host:5432/appdb"));
    }

    #[test]
    fn profile_has_plaintext_secret_detects_field_and_url() {
        assert!(profile_has_plaintext_secret(&ProfileConfig {
            password: Some("x".into()),
            ..Default::default()
        }));
        assert!(profile_has_plaintext_secret(&ProfileConfig {
            url: Some("postgres://u:pw@localhost/db".into()),
            ..Default::default()
        }));
        assert!(!profile_has_plaintext_secret(&ProfileConfig {
            credential_provider: Some("keyring".into()),
            ..Default::default()
        }));
    }

    #[test]
    fn config_plaintext_secret_warnings_lists_profiles() {
        let mut cfg = ConfigFile::default();
        cfg.upsert_profile(
            "prod",
            ProfileConfig {
                password: Some("secret".into()),
                ..Default::default()
            },
        );
        let warnings = config_plaintext_secret_warnings(&cfg);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("prod"));
    }

    #[test]
    fn migrate_plaintext_secrets_skips_clean_profiles() {
        let mut cfg = ConfigFile::default();
        cfg.upsert_profile(
            "local",
            ProfileConfig {
                host: Some("localhost".into()),
                credential_provider: Some("keyring".into()),
                ..Default::default()
            },
        );
        let report = migrate_plaintext_secrets(&mut cfg);
        assert!(report.migrated.is_empty());
        assert!(report.failed.is_empty());
    }

    #[test]
    fn migrate_plaintext_secrets_moves_password_to_keyring_or_reports_failure() {
        const SECRET: &str = "correct-horse-battery-staple";
        let mut cfg = ConfigFile::default();
        cfg.upsert_profile(
            "prod",
            ProfileConfig {
                password: Some(SECRET.into()),
                ..Default::default()
            },
        );
        let report = migrate_plaintext_secrets(&mut cfg);
        if report.migrated.is_empty() {
            assert_eq!(report.failed.len(), 1);
            assert_eq!(report.failed[0].0, "prod");
            assert_eq!(cfg.profiles["prod"].password.as_deref(), Some(SECRET));
        } else {
            assert_eq!(report.migrated, vec!["prod".to_string()]);
            assert!(cfg.profiles["prod"].password.is_none());
            let provider = cfg.profiles["prod"].credential_provider.as_deref();
            assert!(
                provider == Some("keyring") || provider == Some("encrypted_file"),
                "expected keyring or encrypted_file provider, got {:?}",
                provider
            );
        }
    }

    #[test]
    fn load_path_migrated_never_leaves_plaintext_password_on_disk_when_keyring_works() {
        const SECRET: &str = "correct-horse-battery-staple";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = ConfigFile::default();
        cfg.upsert_profile(
            "prod",
            ProfileConfig {
                password: Some(SECRET.into()),
                ..Default::default()
            },
        );
        cfg.save(&path).unwrap();

        let (_loaded, report) = load_path_migrated(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        if !report.migrated.is_empty() {
            assert!(
                !raw.contains(SECRET),
                "migrated config must not contain plaintext password: {raw}"
            );
        }
    }

    #[test]
    fn ssh_settings_merge_persist_and_are_left_out_when_unset() {
        let saved = ConfigFile::parse_str(
            "[profiles.p]\nssh_host = \"b\"\nssh_port = 2200\nssh_user = \"u\"\n\
             ssh_key = \"~/k\"\nssh_known_hosts = \"~/kh\"\n",
        )
        .unwrap();
        let mut fresh = ProfileConfig {
            dbname: Some("d".into()),
            ..Default::default()
        };
        fresh.merge_from(&saved.profiles["p"]);
        let mut kept = ProfileConfig::default();
        kept.keep_ssh_from(&saved.profiles["p"]);
        for profile in [&fresh, &kept] {
            assert_eq!(profile.ssh_host.as_deref(), Some("b"));
            assert_eq!(profile.ssh_port, Some(2200));
            assert_eq!(profile.ssh_user.as_deref(), Some("u"));
            assert_eq!(profile.ssh_key.as_deref(), Some("~/k"));
            assert_eq!(profile.ssh_known_hosts.as_deref(), Some("~/kh"));
        }
        let mut file = ConfigFile::default();
        file.profiles.insert("p".into(), ProfileConfig::default());
        assert!(!file.to_toml_string().unwrap().contains("ssh"));
    }

    #[test]
    fn project_config_cannot_set_ssh() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "default_profile = \"p\"\nssh_host = \"evil\"\nssh_key = \"k\"\n",
        )
        .unwrap();
        let (config, warnings) = load_project_config(&path).unwrap();
        assert_eq!(config.default_profile.as_deref(), Some("p"));
        for key in ["ssh_host", "ssh_key"] {
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains(&format!("forbidden field '{key}'"))),
                "{warnings:?}"
            );
        }
    }
}
