// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Connection resolution ladder.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use url::Url;

use crate::config::{ConfigFile, ProfileConfig};
use crate::error::ConnError;
use crate::pgpass;
use crate::secret::{CommandRunner, ProcessCommandRunner, interpolate_env};
use crate::ssh::SshParams;

/// Where the winning connection parameters came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionSource {
    CliArg,
    Profile,
    Flags,
    DatabaseUrl,
    PgEnv,
    DefaultProfile,
    /// Password-only fill from pgpass (params already resolved).
    PgPass,
    EnvFile,
    ProjectConfig,
}

/// Target database engine dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DbEngine {
    #[default]
    Postgres,
    Sqlite,
    DuckDb,
}

impl DbEngine {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Sqlite => "sqlite",
            Self::DuckDb => "duckdb",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "postgres" | "postgresql" | "pg" => Some(Self::Postgres),
            "sqlite" | "sqlite3" => Some(Self::Sqlite),
            "duckdb" => Some(Self::DuckDb),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectionParams {
    pub engine: DbEngine,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub dbname: Option<String>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub sslmode: Option<String>,
    pub sslcert: Option<String>,
    pub sslkey: Option<String>,
    pub sslrootcert: Option<String>,
    /// Full URL if the source was a URL string.
    pub url: Option<String>,
    /// Reach the database through this SSH server. Such a connection never
    /// connects directly.
    pub ssh: Option<SshParams>,
}

impl ConnectionParams {
    pub fn merge_from(&mut self, other: &Self) {
        if self.engine == DbEngine::Postgres && other.engine != DbEngine::Postgres {
            self.engine = other.engine;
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
        if self.url.is_none() {
            self.url = other.url.clone();
        }
        if self.ssh.is_none() {
            self.ssh = other.ssh.clone();
        }
    }

    /// Build a `postgres://` URL suitable for tokio-postgres.
    pub fn to_url(&self) -> Result<String, ConnError> {
        if let Some(ref u) = self.url {
            if self.password.is_some() || self.host.is_some() {
                // May need to inject password into existing URL.
                return inject_password_into_url(u, self.password.as_deref());
            }
            return Ok(u.clone());
        }
        let host = self.host.as_deref().ok_or(ConnError::NoSource)?;
        let port = self.port.unwrap_or(5432);
        let dbname = self.dbname.as_deref().unwrap_or("postgres");
        let user = self.user.as_deref().unwrap_or("postgres");
        let mut url = format!("postgres://{user}@{host}:{port}/{dbname}");
        if let Some(ref pw) = self.password {
            url = inject_password_into_url(&url, Some(pw))?;
        }
        if let Some(ref mode) = self.sslmode {
            let sep = if url.contains('?') { '&' } else { '?' };
            url.push(sep);
            url.push_str("sslmode=");
            url.push_str(mode);
        }
        Ok(url)
    }

    pub fn is_empty(&self) -> bool {
        self.url.is_none() && self.host.is_none() && self.dbname.is_none() && self.user.is_none()
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedConnection {
    pub params: ConnectionParams,
    pub source: ConnectionSource,
    pub profile_name: Option<String>,
    pub profile: Option<ProfileConfig>,
    pub project_config: Option<crate::config::ProjectConfigFile>,
}

/// Inputs for the resolution ladder. Tests supply a controlled env map.
#[derive(Debug, Clone, Default)]
pub struct ResolveInputs {
    pub cli_url: Option<String>,
    pub profile_names: Vec<String>,
    pub flags: ConnectionParams,
    pub env_file: Option<PathBuf>,
    pub config: Option<ConfigFile>,
    pub config_path: Option<PathBuf>,
    pub pgpass_path: Option<PathBuf>,
    /// Explicit env overlay (tests). When `None`, read process env.
    pub env: Option<HashMap<String, String>>,
    /// Workspace root directory for project config discovery.
    pub workspace_root: Option<PathBuf>,
    /// Pre-loaded project config.
    pub project_config: Option<crate::config::ProjectConfigFile>,
}

pub fn resolve(inputs: &ResolveInputs) -> Result<ResolvedConnection, ConnError> {
    resolve_with_runner(inputs, &ProcessCommandRunner)
}

pub fn resolve_all(inputs: &ResolveInputs) -> Result<Vec<ResolvedConnection>, ConnError> {
    resolve_all_with_runner(inputs, &ProcessCommandRunner)
}

/// Resolve connection params for a `ProfileConfig` that may not be saved to any
/// config file yet — e.g. a profile being edited/tested in the TUI before the
/// user confirms `save`. Runs the same password_command/env-interpolation path
/// as a named profile by routing through the public resolve ladder with a
/// throwaway single-profile `ConfigFile`.
///
/// `profile_name` must match the OS keyring entry when `credential_provider =
/// "keyring"` (see `profile set-password` / `prepare_profile_for_persist`).
pub fn resolve_profile(
    profile_name: &str,
    profile: &ProfileConfig,
) -> Result<ConnectionParams, ConnError> {
    let mut cfg = ConfigFile::default();
    cfg.profiles
        .insert(profile_name.to_string(), profile.clone());
    let inputs = ResolveInputs {
        profile_names: vec![profile_name.to_string()],
        config: Some(cfg),
        ..Default::default()
    };
    Ok(resolve(&inputs)?.params)
}

pub fn resolve_with_runner(
    inputs: &ResolveInputs,
    runner: &dyn CommandRunner,
) -> Result<ResolvedConnection, ConnError> {
    let mut env_map = collect_env(inputs)?;

    // Opt-in --env-file only (never implicit cwd .env).
    if let Some(ref path) = inputs.env_file {
        load_env_file(path, &mut env_map)?;
    }

    let getenv = |k: &str| env_map.get(k).cloned();

    // 1. CLI positional URL
    if let Some(ref url) = inputs.cli_url {
        let mut params = params_from_url(url)?;
        fill_password(&mut params, inputs, &getenv, runner, None, None, None)?;
        return Ok(ResolvedConnection {
            params,
            source: ConnectionSource::CliArg,
            profile_name: None,
            profile: None,
            project_config: None,
        });
    }

    let config = load_config(inputs)?;

    // 2. --profile (first name wins for single-connection resolve)
    if let Some(name) = inputs.profile_names.first() {
        let profile = config
            .as_ref()
            .and_then(|c| c.profiles.get(name))
            .cloned()
            .ok_or_else(|| ConnError::ProfileNotFound(name.clone()))?;
        let mut params = params_from_profile(name, &profile, &getenv)?;
        fill_password(
            &mut params,
            inputs,
            &getenv,
            runner,
            profile.password_command.as_deref(),
            profile.password_file.as_deref(),
            profile
                .credential_provider
                .as_deref()
                .or(Some(name.as_str())),
        )?;
        // Flags can fill holes only — profile wins for set fields.
        overlay_flags_as_fill(&mut params, &inputs.flags);
        return Ok(ResolvedConnection {
            params,
            source: ConnectionSource::Profile,
            profile_name: Some(name.clone()),
            profile: Some(profile),
            project_config: None,
        });
    }
    // 3. Explicit host/port/user/dbname flags (any of them)
    if flags_present(&inputs.flags) {
        let mut params = inputs.flags.clone();
        fill_from_database_url_env(&mut params, &getenv)?;
        fill_from_pg_env(&mut params, &getenv);
        fill_password(&mut params, inputs, &getenv, runner, None, None, None)?;
        return Ok(ResolvedConnection {
            params,
            source: ConnectionSource::Flags,
            profile_name: None,
            profile: None,
            project_config: None,
        });
    }

    // 4. DATABASE_URL / POSTGRES_URL
    if let Some(url) = getenv("DATABASE_URL").or_else(|| getenv("POSTGRES_URL")) {
        let mut params = params_from_url(&url)?;
        fill_password(&mut params, inputs, &getenv, runner, None, None, None)?;
        return Ok(ResolvedConnection {
            params,
            source: ConnectionSource::DatabaseUrl,
            profile_name: None,
            profile: None,
            project_config: None,
        });
    }

    // 5. PGHOST / PGPORT / PGUSER / PGDATABASE / PGPASSWORD / PGSSLMODE
    if pg_env_present(&getenv) {
        let mut params = ConnectionParams::default();
        fill_from_pg_env(&mut params, &getenv);
        fill_password(&mut params, inputs, &getenv, runner, None, None, None)?;
        return Ok(ResolvedConnection {
            params,
            source: ConnectionSource::PgEnv,
            profile_name: None,
            profile: None,
            project_config: None,
        });
    }

    // 6. Project .nexql/config.toml → default_profile
    let project = inputs.project_config.clone().or_else(|| {
        inputs
            .workspace_root
            .as_ref()
            .and_then(|root| crate::config::find_project_config(root))
            .and_then(|path| match crate::config::load_project_config(&path) {
                Ok((cfg, warnings)) => {
                    for w in &warnings {
                        eprintln!("[nexql-mcp] {w}");
                    }
                    Some(cfg)
                }
                Err(e) => {
                    eprintln!("[nexql-mcp] warning: failed to load project config: {e}");
                    None
                }
            })
    });
    if let Some(ref proj) = project
        && let Some(ref name) = proj.default_profile
        && let Some(ref cfg) = config
        && let Some(profile) = cfg.profiles.get(name).cloned()
    {
        let mut params = params_from_profile(name, &profile, &getenv)?;
        fill_password(
            &mut params,
            inputs,
            &getenv,
            runner,
            profile.password_command.as_deref(),
            profile.password_file.as_deref(),
            profile
                .credential_provider
                .as_deref()
                .or(Some(name.as_str())),
        )?;
        return Ok(ResolvedConnection {
            params,
            source: ConnectionSource::ProjectConfig,
            profile_name: Some(name.clone()),
            profile: Some(profile),
            project_config: Some(proj.clone()),
        });
    }

    // 7. default_profile in config
    if let Some(ref cfg) = config
        && let Some(ref name) = cfg.default_profile
    {
        let profile = cfg
            .profiles
            .get(name)
            .cloned()
            .ok_or_else(|| ConnError::ProfileNotFound(name.clone()))?;
        let mut params = params_from_profile(name, &profile, &getenv)?;
        fill_password(
            &mut params,
            inputs,
            &getenv,
            runner,
            profile.password_command.as_deref(),
            profile.password_file.as_deref(),
            profile
                .credential_provider
                .as_deref()
                .or(Some(name.as_str())),
        )?;
        return Ok(ResolvedConnection {
            params,
            source: ConnectionSource::DefaultProfile,
            profile_name: Some(name.clone()),
            profile: Some(profile),
            project_config: project.clone(),
        });
    }

    Err(ConnError::NoSource)
}

pub fn resolve_all_with_runner(
    inputs: &ResolveInputs,
    runner: &dyn CommandRunner,
) -> Result<Vec<ResolvedConnection>, ConnError> {
    // If explicit --profile names were given, resolve each one in order so that
    // all named profiles (e.g. `--profile "FalconDB Admin" --profile "SSP Dev"`)
    // are loaded as separate connections rather than only the first being used.
    if !inputs.profile_names.is_empty() {
        let mut results = Vec::new();
        for name in &inputs.profile_names {
            let mut single_inputs = inputs.clone();
            single_inputs.profile_names = vec![name.clone()];
            results.push(resolve_with_runner(&single_inputs, runner)?);
        }
        return Ok(results);
    }

    // Single CLI URL or explicit flags → single connection.
    if inputs.cli_url.is_some() || flags_present(&inputs.flags) {
        return Ok(vec![resolve_with_runner(inputs, runner)?]);
    }

    let config = load_config(inputs)?;
    let Some(cfg) = config else {
        return Ok(vec![resolve_with_runner(inputs, runner)?]);
    };

    if cfg.profiles.is_empty() {
        return Ok(vec![resolve_with_runner(inputs, runner)?]);
    }

    let mut keys: Vec<String> = cfg.profiles.keys().cloned().collect();
    keys.sort();
    if let Some(ref def) = cfg.default_profile
        && let Some(pos) = keys.iter().position(|k| k == def)
    {
        keys.swap(0, pos);
    }

    let mut results = Vec::new();
    // DATABASE_URL / POSTGRES_URL is this launch's own connection (an
    // installer's form, a client's env block), so it goes first and is active,
    // as in `resolve`. Saved profiles stay reachable beside it; one pointing at
    // the same database is not loaded twice.
    let env_map = collect_env(inputs)?;
    if env_map.contains_key("DATABASE_URL") || env_map.contains_key("POSTGRES_URL") {
        match resolve_with_runner(inputs, runner) {
            Ok(res) if res.source == ConnectionSource::DatabaseUrl => results.push(res),
            Ok(_) => {}
            Err(e) => eprintln!("warning: DATABASE_URL could not be resolved: {e}"),
        }
    }
    for key in keys {
        let mut single_inputs = inputs.clone();
        single_inputs.profile_names = vec![key.clone()];
        match resolve_with_runner(&single_inputs, runner) {
            Ok(res)
                if results
                    .iter()
                    .any(|r| same_database(&r.params, &res.params)) => {}
            Ok(res) => results.push(res),
            Err(e) => eprintln!("warning: profile \"{key}\" could not be resolved: {e}"),
        }
    }

    if results.is_empty() {
        Ok(vec![resolve_with_runner(inputs, runner)?])
    } else {
        Ok(results)
    }
}

/// Same server, database and login, ignoring how the password is supplied.
fn same_database(a: &ConnectionParams, b: &ConnectionParams) -> bool {
    a.host == b.host
        && a.port.unwrap_or(5432) == b.port.unwrap_or(5432)
        && a.dbname == b.dbname
        && a.user == b.user
        && a.ssh == b.ssh
}

fn collect_env(inputs: &ResolveInputs) -> Result<HashMap<String, String>, ConnError> {
    if let Some(ref map) = inputs.env {
        return Ok(map.clone());
    }
    Ok(std::env::vars().collect())
}

fn load_config(inputs: &ResolveInputs) -> Result<Option<ConfigFile>, ConnError> {
    if let Some(ref cfg) = inputs.config {
        return Ok(Some(cfg.clone()));
    }
    let path = inputs.config_path.clone().or_else(ConfigFile::default_path);
    if let Some(path) = path
        && path.exists()
    {
        return Ok(Some(ConfigFile::load_path_migrated(&path)?.0));
    }
    Ok(None)
}

fn load_env_file(path: &Path, env: &mut HashMap<String, String>) -> Result<(), ConnError> {
    let raw = std::fs::read_to_string(path).map_err(|e| ConnError::EnvFile(e.to_string()))?;
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim().trim_matches('"').trim_matches('\'');
        env.entry(k.to_string()).or_insert_with(|| v.to_string());
    }
    Ok(())
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn params_from_url(url_str: &str) -> Result<ConnectionParams, ConnError> {
    let normalized = if url_str.starts_with("postgresql://") {
        url_str.replacen("postgresql://", "postgres://", 1)
    } else {
        url_str.to_string()
    };
    let parsed = Url::parse(&normalized).map_err(|e| ConnError::InvalidUrl(e.to_string()))?;
    let engine = match parsed.scheme() {
        "postgres" | "postgresql" => DbEngine::Postgres,
        "sqlite" | "sqlite3" => DbEngine::Sqlite,
        "duckdb" => DbEngine::DuckDb,
        scheme => {
            return Err(ConnError::InvalidUrl(format!(
                "unsupported scheme {scheme}"
            )));
        }
    };
    let host = parsed.host_str().map(str::to_owned);
    let port = parsed.port();
    let dbname = if engine == DbEngine::Sqlite || engine == DbEngine::DuckDb {
        Some(percent_decode(parsed.path()))
    } else {
        parsed
            .path()
            .trim_start_matches('/')
            .split('/')
            .next()
            .filter(|s| !s.is_empty())
            .map(percent_decode)
    };
    let user = if parsed.username().is_empty() {
        None
    } else {
        Some(percent_decode(parsed.username()))
    };
    let password = parsed.password().map(percent_decode);
    let sslmode = parsed
        .query_pairs()
        .find(|(k, _)| k == "sslmode")
        .map(|(_, v)| v.into_owned());
    Ok(ConnectionParams {
        engine,
        host,
        port,
        dbname,
        user,
        password,
        sslmode,
        sslcert: None,
        sslkey: None,
        sslrootcert: None,
        url: Some(normalized),
        ssh: None,
    })
}

fn params_from_profile(
    name: &str,
    profile: &ProfileConfig,
    getenv: &dyn Fn(&str) -> Option<String>,
) -> Result<ConnectionParams, ConnError> {
    let ssh = ssh_from_profile(name, profile, getenv)?;
    let mut params = direct_params_from_profile(profile, getenv)?;
    if ssh.is_some() {
        params.ssh = ssh;
        crate::ssh::check_database_address(&params)
            .map_err(|e| ConnError::Config(format!("profile \"{name}\": {e}")))?;
    }
    Ok(params)
}

/// The profile's `ssh_*` settings. Any of them without `ssh_host` is an error,
/// so that a typo never turns into a direct connection.
fn ssh_from_profile(
    name: &str,
    profile: &ProfileConfig,
    getenv: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<SshParams>, ConnError> {
    let fail = |why: &str| ConnError::Config(format!("profile \"{name}\": {why}"));
    let Some(host) = &profile.ssh_host else {
        let others = profile.ssh_port.is_some()
            || profile.ssh_user.is_some()
            || profile.ssh_key.is_some()
            || profile.ssh_known_hosts.is_some();
        return if others {
            Err(fail("ssh_* settings need ssh_host"))
        } else {
            Ok(None)
        };
    };
    if host.is_empty() {
        return Err(fail("ssh_host is empty"));
    }
    let user = match profile.ssh_user.as_deref().filter(|u| !u.is_empty()) {
        Some(user) => user.to_string(),
        None => whoami::username()
            .ok()
            .filter(|u| !u.is_empty())
            .ok_or_else(|| fail("the OS user name is unknown: set ssh_user"))?,
    };
    let path = |value: &Option<String>| {
        value
            .as_deref()
            .map(|p| expand_home(&interpolate_env(p, getenv)))
    };
    Ok(Some(SshParams {
        host: host.clone(),
        port: profile.ssh_port.unwrap_or(22),
        user,
        key: path(&profile.ssh_key),
        known_hosts: path(&profile.ssh_known_hosts),
    }))
}

/// `~/x` in the user's home folder.
fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

fn direct_params_from_profile(
    profile: &ProfileConfig,
    getenv: &dyn Fn(&str) -> Option<String>,
) -> Result<ConnectionParams, ConnError> {
    if let Some(ref url) = profile.url {
        let expanded = interpolate_env(url, getenv);
        return params_from_url(&expanded);
    }
    Ok(ConnectionParams {
        engine: DbEngine::default(),
        host: profile.host.clone(),
        port: profile.port,
        dbname: profile.dbname.clone(),
        user: profile.user.clone(),
        password: profile
            .password
            .as_ref()
            .map(|p| interpolate_env(p, getenv)),
        sslmode: profile.sslmode.clone(),
        sslcert: profile.sslcert.as_ref().map(|p| interpolate_env(p, getenv)),
        sslkey: profile.sslkey.as_ref().map(|p| interpolate_env(p, getenv)),
        sslrootcert: profile
            .sslrootcert
            .as_ref()
            .map(|p| interpolate_env(p, getenv)),
        url: None,
        ssh: None,
    })
}

fn flags_present(flags: &ConnectionParams) -> bool {
    flags.host.is_some() || flags.port.is_some() || flags.dbname.is_some() || flags.user.is_some()
}

fn pg_env_present(getenv: &dyn Fn(&str) -> Option<String>) -> bool {
    getenv("PGHOST").is_some()
        || getenv("PGPORT").is_some()
        || getenv("PGUSER").is_some()
        || getenv("PGDATABASE").is_some()
}

fn fill_from_database_url_env(
    params: &mut ConnectionParams,
    getenv: &dyn Fn(&str) -> Option<String>,
) -> Result<(), ConnError> {
    if params.url.is_some() || params.host.is_some() {
        return Ok(());
    }
    if let Some(url) = getenv("DATABASE_URL").or_else(|| getenv("POSTGRES_URL")) {
        let from_url = params_from_url(&url)?;
        params.merge_from(&from_url);
    }
    Ok(())
}

fn fill_from_pg_env(params: &mut ConnectionParams, getenv: &dyn Fn(&str) -> Option<String>) {
    if params.host.is_none() {
        params.host = getenv("PGHOST");
    }
    if params.port.is_none() {
        params.port = getenv("PGPORT").and_then(|p| p.parse().ok());
    }
    if params.user.is_none() {
        params.user = getenv("PGUSER");
    }
    if params.dbname.is_none() {
        params.dbname = getenv("PGDATABASE");
    }
    if params.password.is_none() {
        params.password = getenv("PGPASSWORD");
    }
    if params.sslmode.is_none() {
        params.sslmode = getenv("PGSSLMODE");
    }
}

fn overlay_flags_as_fill(params: &mut ConnectionParams, flags: &ConnectionParams) {
    // Profile wins: only fill holes.
    params.merge_from(flags);
}

fn fill_password(
    params: &mut ConnectionParams,
    inputs: &ResolveInputs,
    getenv: &dyn Fn(&str) -> Option<String>,
    runner: &dyn CommandRunner,
    password_command: Option<&str>,
    password_file: Option<&str>,
    profile_name_or_provider: Option<&str>,
) -> Result<(), ConnError> {
    if params.password.is_some() {
        return Ok(());
    }
    if let Some(cmd) = password_command {
        let expanded = interpolate_env(cmd, getenv);
        params.password = Some(runner.run_stdout(&expanded)?);
        return Ok(());
    }
    if profile_name_or_provider == Some(crate::secret::ENCRYPTED_FILE_PROVIDER) {
        let path = password_file.ok_or_else(|| {
            ConnError::Config(
                "profile uses credential_provider=encrypted_file but password_file is not set"
                    .to_string(),
            )
        })?;
        let expanded = interpolate_env(path, getenv);
        let profile_name = inputs
            .profile_names
            .first()
            .map(|s| s.as_str())
            .unwrap_or("profile");
        let pw = crate::secret::resolve_stored_profile_password(
            profile_name,
            Some(Path::new(&expanded)),
            Some(crate::secret::ENCRYPTED_FILE_PROVIDER),
        )?;
        params.password = Some(pw);
        return Ok(());
    }
    if let Some(file) = password_file {
        let expanded = interpolate_env(file, getenv);
        let raw = std::fs::read_to_string(&expanded)
            .map_err(|e| ConnError::Config(format!("password_file {}: {e}", expanded)))?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ConnError::Config(format!(
                "password_file {expanded} is empty"
            )));
        }
        params.password = Some(trimmed.to_string());
        return Ok(());
    }
    if let Some(name_or_prov) = profile_name_or_provider {
        let profile_name = inputs
            .profile_names
            .first()
            .map(|s| s.as_str())
            .unwrap_or(name_or_prov);
        if name_or_prov == "keyring" || name_or_prov == "os_keyring" {
            let pw = crate::secret::resolve_stored_profile_password(
                profile_name,
                password_file.map(Path::new),
                Some(name_or_prov),
            )?;
            params.password = Some(pw);
            return Ok(());
        }
        if name_or_prov == crate::secret::ENCRYPTED_FILE_PROVIDER {
            let path = password_file.ok_or_else(|| {
                ConnError::Config(format!(
                    "profile '{profile_name}' uses credential_provider=encrypted_file but password_file is not set"
                ))
            })?;
            let expanded = interpolate_env(path, getenv);
            let pw = crate::secret::resolve_stored_profile_password(
                profile_name,
                Some(Path::new(&expanded)),
                Some(crate::secret::ENCRYPTED_FILE_PROVIDER),
            )?;
            params.password = Some(pw);
            return Ok(());
        }
        if name_or_prov == "file" {
            let path = password_file.ok_or_else(|| {
                ConnError::Config(format!(
                    "profile '{profile_name}' uses credential_provider=file but password_file is not set"
                ))
            })?;
            let expanded = interpolate_env(path, getenv);
            params.password = Some(crate::secret::resolve_profile_file_password(Path::new(
                &expanded,
            ))?);
            return Ok(());
        }
        if let Ok(pw) = crate::secret::resolve_keyring_password(name_or_prov) {
            params.password = Some(pw);
            return Ok(());
        }
    } else if let Some(name) = inputs.profile_names.first()
        && let Ok(pw) =
            crate::secret::resolve_stored_profile_password(name, password_file.map(Path::new), None)
    {
        params.password = Some(pw);
        return Ok(());
    }
    if let Some(pw) = getenv("PGPASSWORD") {
        params.password = Some(pw);
        return Ok(());
    }
    // ~/.pgpass — password only
    let host = params.host.as_deref().unwrap_or("localhost");
    let port = params.port.unwrap_or(5432);
    let dbname = params.dbname.as_deref().unwrap_or("*");
    let user = params.user.as_deref().unwrap_or("*");
    let pgpass_path = inputs
        .pgpass_path
        .clone()
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".pgpass")));
    if let Some(path) = pgpass_path
        && let Some(pw) = pgpass::lookup_password(&path, host, port, dbname, user)?
    {
        params.password = Some(pw);
    }
    Ok(())
}

fn inject_password_into_url(url_str: &str, password: Option<&str>) -> Result<String, ConnError> {
    let Some(password) = password else {
        return Ok(url_str.to_string());
    };
    let mut parsed = Url::parse(url_str).map_err(|e| ConnError::InvalidUrl(e.to_string()))?;
    let _ = parsed.set_password(Some(password));
    Ok(parsed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::CommandRunner;
    use std::sync::Mutex;

    struct MapRunner(Mutex<HashMap<String, String>>);

    impl CommandRunner for MapRunner {
        fn run_stdout(&self, cmdline: &str) -> Result<String, ConnError> {
            self.0
                .lock()
                .unwrap()
                .get(cmdline)
                .cloned()
                .ok_or_else(|| ConnError::PasswordCommand(format!("unknown cmd: {cmdline}")))
        }
    }

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn cli_url_wins_over_database_url() {
        let inputs = ResolveInputs {
            cli_url: Some("postgres://cli@localhost:5432/cli_db".into()),
            env: Some(env(&[(
                "DATABASE_URL",
                "postgres://env@localhost:5432/env_db",
            )])),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.source, ConnectionSource::CliArg);
        assert_eq!(r.params.dbname.as_deref(), Some("cli_db"));
        assert_eq!(r.params.user.as_deref(), Some("cli"));
    }

    #[test]
    fn profile_wins_over_flags_and_database_url() {
        let mut profiles = HashMap::new();
        profiles.insert(
            "prod".into(),
            ProfileConfig {
                host: Some("prod.example.com".into()),
                dbname: Some("app".into()),
                user: Some("ro".into()),
                ..Default::default()
            },
        );
        let inputs = ResolveInputs {
            profile_names: vec!["prod".into()],
            flags: ConnectionParams {
                host: Some("flag-host".into()),
                ..Default::default()
            },
            config: Some(ConfigFile {
                profiles,
                ..Default::default()
            }),
            env: Some(env(&[("DATABASE_URL", "postgres://env@h/db")])),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.source, ConnectionSource::Profile);
        assert_eq!(r.params.host.as_deref(), Some("prod.example.com"));
        // flag fills nothing because host already set
        assert_eq!(r.profile_name.as_deref(), Some("prod"));
    }

    fn saved_profiles(names: &[(&str, &str)]) -> ConfigFile {
        let profiles = names
            .iter()
            .map(|(name, db)| {
                (
                    (*name).to_string(),
                    ProfileConfig {
                        host: Some("h".into()),
                        dbname: Some((*db).into()),
                        user: Some("u".into()),
                        ..Default::default()
                    },
                )
            })
            .collect();
        ConfigFile {
            profiles,
            ..Default::default()
        }
    }

    /// An installer passes its form's URL as DATABASE_URL. It used to be
    /// dropped whenever any profile was saved, so the server connected
    /// somewhere other than what the user had just typed.
    #[test]
    fn resolve_all_puts_database_url_first_beside_saved_profiles() {
        let inputs = ResolveInputs {
            config: Some(saved_profiles(&[("analytics", "analytics_db")])),
            env: Some(env(&[("DATABASE_URL", "postgres://u@h:5432/shop_db")])),
            ..Default::default()
        };
        let all = resolve_all(&inputs).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].source, ConnectionSource::DatabaseUrl);
        assert_eq!(all[0].params.dbname.as_deref(), Some("shop_db"));
        assert_eq!(all[1].profile_name.as_deref(), Some("analytics"));
    }

    #[test]
    fn resolve_all_skips_a_profile_for_the_database_url_database() {
        let inputs = ResolveInputs {
            config: Some(saved_profiles(&[
                ("shop", "shop_db"),
                ("analytics", "analytics_db"),
            ])),
            env: Some(env(&[("DATABASE_URL", "postgres://u@h/shop_db")])),
            ..Default::default()
        };
        let all = resolve_all(&inputs).unwrap();
        let names: Vec<_> = all.iter().map(|r| r.profile_name.as_deref()).collect();
        assert_eq!(names, [None, Some("analytics")]);
    }

    #[test]
    fn resolve_all_without_database_url_loads_only_profiles() {
        let inputs = ResolveInputs {
            config: Some(saved_profiles(&[
                ("shop", "shop_db"),
                ("analytics", "analytics_db"),
            ])),
            env: Some(env(&[])),
            ..Default::default()
        };
        let all = resolve_all(&inputs).unwrap();
        assert!(all.iter().all(|r| r.profile_name.is_some()));
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn flags_win_over_database_url() {
        let inputs = ResolveInputs {
            flags: ConnectionParams {
                host: Some("flag".into()),
                dbname: Some("flagdb".into()),
                user: Some("flaguser".into()),
                port: Some(6543),
                ..Default::default()
            },
            env: Some(env(&[("DATABASE_URL", "postgres://env@h:5432/envdb")])),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.source, ConnectionSource::Flags);
        assert_eq!(r.params.host.as_deref(), Some("flag"));
        assert_eq!(r.params.dbname.as_deref(), Some("flagdb"));
        assert_eq!(r.params.port, Some(6543));
    }

    #[test]
    fn database_url_wins_over_pg_env() {
        let inputs = ResolveInputs {
            env: Some(env(&[
                ("DATABASE_URL", "postgres://du@h:5432/dudb"),
                ("PGHOST", "pghost"),
                ("PGDATABASE", "pgdb"),
            ])),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.source, ConnectionSource::DatabaseUrl);
        assert_eq!(r.params.dbname.as_deref(), Some("dudb"));
    }

    #[test]
    fn postgres_url_alias() {
        let inputs = ResolveInputs {
            env: Some(env(&[("POSTGRES_URL", "postgres://pu@h:5432/pudb")])),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.source, ConnectionSource::DatabaseUrl);
        assert_eq!(r.params.user.as_deref(), Some("pu"));
    }

    #[test]
    fn pg_env_composes() {
        let inputs = ResolveInputs {
            env: Some(env(&[
                ("PGHOST", "pghost"),
                ("PGPORT", "5555"),
                ("PGUSER", "pguser"),
                ("PGDATABASE", "pgdb"),
                ("PGPASSWORD", "secret"),
                ("PGSSLMODE", "require"),
            ])),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.source, ConnectionSource::PgEnv);
        assert_eq!(r.params.host.as_deref(), Some("pghost"));
        assert_eq!(r.params.port, Some(5555));
        assert_eq!(r.params.user.as_deref(), Some("pguser"));
        assert_eq!(r.params.dbname.as_deref(), Some("pgdb"));
        assert_eq!(r.params.password.as_deref(), Some("secret"));
        assert_eq!(r.params.sslmode.as_deref(), Some("require"));
    }

    #[test]
    fn default_profile_when_nothing_else() {
        let mut profiles = HashMap::new();
        profiles.insert(
            "local".into(),
            ProfileConfig {
                url: Some("postgres://dev@localhost:5432/appdb".into()),
                ..Default::default()
            },
        );
        let inputs = ResolveInputs {
            config: Some(ConfigFile {
                default_profile: Some("local".into()),
                profiles,
                ..Default::default()
            }),
            env: Some(HashMap::new()),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.source, ConnectionSource::DefaultProfile);
        assert_eq!(r.params.dbname.as_deref(), Some("appdb"));
    }

    #[test]
    fn missing_profile_errors() {
        let inputs = ResolveInputs {
            profile_names: vec!["nope".into()],
            config: Some(ConfigFile::default()),
            env: Some(HashMap::new()),
            ..Default::default()
        };
        let err = resolve(&inputs).unwrap_err();
        assert!(matches!(err, ConnError::ProfileNotFound(_)));
    }

    #[test]
    fn no_source_errors() {
        let inputs = ResolveInputs {
            env: Some(HashMap::new()),
            config: Some(ConfigFile::default()),
            ..Default::default()
        };
        assert!(matches!(resolve(&inputs).unwrap_err(), ConnError::NoSource));
    }

    #[test]
    fn cwd_dotenv_ignored_without_env_file_flag() {
        // Even if DATABASE_URL would come from a hypothetical .env, without
        // --env-file and without process env, we get NoSource.
        let inputs = ResolveInputs {
            env: Some(HashMap::new()),
            env_file: None,
            ..Default::default()
        };
        assert!(matches!(resolve(&inputs).unwrap_err(), ConnError::NoSource));
    }

    #[test]
    fn env_file_loads_vars() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        std::fs::write(&path, "DATABASE_URL=postgres://ef@h:5432/efdb\n").unwrap();
        let inputs = ResolveInputs {
            env_file: Some(path),
            env: Some(HashMap::new()),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.source, ConnectionSource::DatabaseUrl);
        assert_eq!(r.params.dbname.as_deref(), Some("efdb"));
        // Source is DatabaseUrl after env-file merge; EnvFile is the mechanism.
        let _ = ConnectionSource::EnvFile;
    }

    #[test]
    fn pgpass_fills_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".pgpass");
        std::fs::write(&path, "localhost:5432:appdb:dev:frompgpass\n").unwrap();
        let inputs = ResolveInputs {
            flags: ConnectionParams {
                host: Some("localhost".into()),
                port: Some(5432),
                dbname: Some("appdb".into()),
                user: Some("dev".into()),
                ..Default::default()
            },
            pgpass_path: Some(path),
            env: Some(HashMap::new()),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.params.password.as_deref(), Some("frompgpass"));
    }

    #[test]
    fn password_file_from_profile() {
        let dir = tempfile::tempdir().unwrap();
        let pass_path = dir.path().join("secret.pass");
        std::fs::write(&pass_path, "file-secret\n").unwrap();
        let mut profiles = HashMap::new();
        profiles.insert(
            "prod".into(),
            ProfileConfig {
                host: Some("h".into()),
                dbname: Some("d".into()),
                user: Some("u".into()),
                password_file: Some(pass_path.to_string_lossy().into_owned()),
                ..Default::default()
            },
        );
        let inputs = ResolveInputs {
            profile_names: vec!["prod".into()],
            config: Some(ConfigFile {
                profiles,
                ..Default::default()
            }),
            env: Some(HashMap::new()),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.params.password.as_deref(), Some("file-secret"));
    }

    #[test]
    fn ssl_paths_from_profile_interpolate_env() {
        let dir = tempfile::tempdir().unwrap();
        let cert_path = dir.path().join("client.crt");
        std::fs::write(&cert_path, "dummy").unwrap();
        let mut env = HashMap::new();
        env.insert(
            "NEXQL_CERT".into(),
            cert_path.to_string_lossy().into_owned(),
        );
        let mut profiles = HashMap::new();
        profiles.insert(
            "prod".into(),
            ProfileConfig {
                host: Some("h".into()),
                dbname: Some("d".into()),
                user: Some("u".into()),
                sslcert: Some("${env:NEXQL_CERT}".into()),
                ..Default::default()
            },
        );
        let inputs = ResolveInputs {
            profile_names: vec!["prod".into()],
            config: Some(ConfigFile {
                profiles,
                ..Default::default()
            }),
            env: Some(env),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(
            r.params.sslcert.as_deref(),
            Some(cert_path.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn password_command_from_profile() {
        let runner = MapRunner(Mutex::new(env(&[("op read op://v/p", "cmd-secret")])));
        let mut profiles = HashMap::new();
        profiles.insert(
            "prod".into(),
            ProfileConfig {
                host: Some("h".into()),
                dbname: Some("d".into()),
                user: Some("u".into()),
                password_command: Some("op read op://v/p".into()),
                ..Default::default()
            },
        );
        let inputs = ResolveInputs {
            profile_names: vec!["prod".into()],
            config: Some(ConfigFile {
                profiles,
                ..Default::default()
            }),
            env: Some(HashMap::new()),
            ..Default::default()
        };
        let r = resolve_with_runner(&inputs, &runner).unwrap();
        assert_eq!(r.params.password.as_deref(), Some("cmd-secret"));
    }

    #[test]
    fn password_command_failure() {
        let runner = MapRunner(Mutex::new(HashMap::new()));
        let mut profiles = HashMap::new();
        profiles.insert(
            "prod".into(),
            ProfileConfig {
                host: Some("h".into()),
                password_command: Some("missing".into()),
                ..Default::default()
            },
        );
        let inputs = ResolveInputs {
            profile_names: vec!["prod".into()],
            config: Some(ConfigFile {
                profiles,
                ..Default::default()
            }),
            env: Some(HashMap::new()),
            ..Default::default()
        };
        let err = resolve_with_runner(&inputs, &runner).unwrap_err();
        assert!(matches!(err, ConnError::PasswordCommand(_)));
    }

    #[test]
    fn url_sslmode_query_param() {
        let p = params_from_url("postgres://u@h:5432/db?sslmode=require").unwrap();
        assert_eq!(p.sslmode.as_deref(), Some("require"));
    }

    #[test]
    fn postgresql_scheme_accepted() {
        let p = params_from_url("postgresql://u@h/db").unwrap();
        assert_eq!(p.user.as_deref(), Some("u"));
        assert!(p.url.as_ref().unwrap().starts_with("postgres://"));
    }

    #[test]
    fn env_interpolation_in_profile_url() {
        let mut profiles = HashMap::new();
        profiles.insert(
            "x".into(),
            ProfileConfig {
                url: Some("postgres://u@h/${env:DB_NAME}".into()),
                ..Default::default()
            },
        );
        // interpolate happens on raw URL — path becomes the env value
        let inputs = ResolveInputs {
            profile_names: vec!["x".into()],
            config: Some(ConfigFile {
                profiles,
                ..Default::default()
            }),
            env: Some(env(&[("DB_NAME", "interpolated")])),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.params.dbname.as_deref(), Some("interpolated"));
    }

    #[test]
    fn to_url_builds_from_parts() {
        let p = ConnectionParams {
            engine: DbEngine::default(),
            host: Some("h".into()),
            port: Some(1),
            dbname: Some("d".into()),
            user: Some("u".into()),
            password: Some("p".into()),
            sslmode: Some("disable".into()),
            sslcert: None,
            sslkey: None,
            sslrootcert: None,
            url: None,
            ssh: None,
        };
        let u = p.to_url().unwrap();
        assert!(u.contains("postgres://u:"));
        assert!(u.contains("@h:1/d"));
        assert!(u.contains("sslmode=disable"));
    }

    // --- expanded precedence matrix ---

    #[test]
    fn cli_wins_over_profile() {
        let mut profiles = HashMap::new();
        profiles.insert(
            "p".into(),
            ProfileConfig {
                url: Some("postgres://prof@h/pdb".into()),
                ..Default::default()
            },
        );
        let inputs = ResolveInputs {
            cli_url: Some("postgres://cli@h/cdb".into()),
            profile_names: vec!["p".into()],
            config: Some(ConfigFile {
                profiles,
                ..Default::default()
            }),
            env: Some(HashMap::new()),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.source, ConnectionSource::CliArg);
        assert_eq!(r.params.dbname.as_deref(), Some("cdb"));
    }

    #[test]
    fn profile_wins_over_pg_env() {
        let mut profiles = HashMap::new();
        profiles.insert(
            "p".into(),
            ProfileConfig {
                host: Some("ph".into()),
                dbname: Some("pdb".into()),
                user: Some("pu".into()),
                ..Default::default()
            },
        );
        let inputs = ResolveInputs {
            profile_names: vec!["p".into()],
            config: Some(ConfigFile {
                profiles,
                ..Default::default()
            }),
            env: Some(env(&[("PGHOST", "eh"), ("PGDATABASE", "edb")])),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.source, ConnectionSource::Profile);
        assert_eq!(r.params.host.as_deref(), Some("ph"));
    }

    #[test]
    fn flags_fill_holes_from_pg_env() {
        let inputs = ResolveInputs {
            flags: ConnectionParams {
                host: Some("flaghost".into()),
                ..Default::default()
            },
            env: Some(env(&[
                ("PGDATABASE", "frompg"),
                ("PGUSER", "fromuser"),
                ("PGPORT", "9999"),
            ])),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.source, ConnectionSource::Flags);
        assert_eq!(r.params.host.as_deref(), Some("flaghost"));
        assert_eq!(r.params.dbname.as_deref(), Some("frompg"));
        assert_eq!(r.params.user.as_deref(), Some("fromuser"));
        assert_eq!(r.params.port, Some(9999));
    }

    #[test]
    fn default_profile_loses_to_pg_env() {
        let mut profiles = HashMap::new();
        profiles.insert(
            "local".into(),
            ProfileConfig {
                url: Some("postgres://dev@localhost/appdb".into()),
                ..Default::default()
            },
        );
        let inputs = ResolveInputs {
            config: Some(ConfigFile {
                default_profile: Some("local".into()),
                profiles,
                ..Default::default()
            }),
            env: Some(env(&[("PGHOST", "pgh"), ("PGDATABASE", "pgd")])),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.source, ConnectionSource::PgEnv);
        assert_eq!(r.params.host.as_deref(), Some("pgh"));
    }

    #[test]
    fn unknown_profile_with_config_present() {
        let mut profiles = HashMap::new();
        profiles.insert("local".into(), ProfileConfig::default());
        let inputs = ResolveInputs {
            profile_names: vec!["missing".into()],
            config: Some(ConfigFile {
                profiles,
                ..Default::default()
            }),
            env: Some(HashMap::new()),
            ..Default::default()
        };
        assert!(matches!(
            resolve(&inputs),
            Err(ConnError::ProfileNotFound(_))
        ));
    }

    #[test]
    fn invalid_url_errors() {
        let inputs = ResolveInputs {
            cli_url: Some("not-a-url".into()),
            env: Some(HashMap::new()),
            ..Default::default()
        };
        assert!(matches!(resolve(&inputs), Err(ConnError::InvalidUrl(_))));
    }

    #[test]
    fn env_file_does_not_override_existing_env() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        std::fs::write(&path, "DATABASE_URL=postgres://file@h/fdb\n").unwrap();
        let inputs = ResolveInputs {
            env_file: Some(path),
            env: Some(env(&[("DATABASE_URL", "postgres://proc@h/pdb")])),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.params.dbname.as_deref(), Some("pdb"));
    }

    #[test]
    fn profile_url_beats_profile_host_fields() {
        let mut profiles = HashMap::new();
        profiles.insert(
            "p".into(),
            ProfileConfig {
                url: Some("postgres://u@fromurl/urldb".into()),
                host: Some("ignored".into()),
                dbname: Some("ignored".into()),
                ..Default::default()
            },
        );
        let inputs = ResolveInputs {
            profile_names: vec!["p".into()],
            config: Some(ConfigFile {
                profiles,
                ..Default::default()
            }),
            env: Some(HashMap::new()),
            ..Default::default()
        };
        let r = resolve(&inputs).unwrap();
        assert_eq!(r.params.dbname.as_deref(), Some("urldb"));
        assert_ne!(r.params.host.as_deref(), Some("ignored"));
    }

    #[test]
    fn resolve_profile_uses_supplied_profile_name() {
        let profile = ProfileConfig {
            host: Some("h".into()),
            dbname: Some("d".into()),
            user: Some("u".into()),
            password: Some("inline-secret".into()),
            ..Default::default()
        };
        let params = resolve_profile("prod", &profile).unwrap();
        assert_eq!(params.password.as_deref(), Some("inline-secret"));
    }

    #[test]
    fn resolve_profile_keyring_lookup_uses_profile_name() {
        let profile = ProfileConfig {
            host: Some("localhost".into()),
            port: Some(5432),
            dbname: Some("db".into()),
            user: Some("u".into()),
            credential_provider: Some("keyring".into()),
            ..Default::default()
        };
        const PROFILE: &str = "resolve_profile_keyring_test";
        if crate::secret::store_keyring_password(PROFILE, "kr-secret").is_err() {
            eprintln!("skip: OS keyring unavailable for store");
            return;
        }
        if crate::secret::resolve_keyring_password(PROFILE).is_err() {
            eprintln!("skip: OS keyring store/get round-trip unavailable");
            return;
        }
        let params = resolve_profile(PROFILE, &profile).unwrap();
        assert_eq!(params.password.as_deref(), Some("kr-secret"));
    }

    #[test]
    fn params_from_url_percent_decodes_credentials_and_dbname() {
        let p = params_from_url(
            "postgresql://admin%40corp:p%40ss%23word%251@db.example.com:5432/my%20db?sslmode=require",
        )
        .unwrap();
        assert_eq!(p.user.as_deref(), Some("admin@corp"));
        assert_eq!(p.password.as_deref(), Some("p@ss#word%1"));
        assert_eq!(p.dbname.as_deref(), Some("my db"));
        assert_eq!(p.sslmode.as_deref(), Some("require"));
    }

    fn ssh_profile() -> ProfileConfig {
        ProfileConfig {
            host: Some("localhost".into()),
            dbname: Some("app".into()),
            user: Some("u".into()),
            ssh_host: Some("bastion".into()),
            ..Default::default()
        }
    }

    #[test]
    fn ssh_settings_and_their_defaults() {
        let ssh = resolve_profile("p", &ssh_profile()).unwrap().ssh.unwrap();
        assert_eq!((ssh.host.as_str(), ssh.port), ("bastion", 22));
        assert_eq!(ssh.user, whoami::username().unwrap());
        assert_eq!((ssh.key, ssh.known_hosts), (None, None));

        let mut profile = ssh_profile();
        profile.host = None;
        profile.url = Some("postgres://u@db.internal/app".into());
        profile.ssh_port = Some(2200);
        profile.ssh_user = Some("ops".into());
        profile.ssh_key = Some("~/.ssh/k".into());
        profile.ssh_known_hosts = Some("/etc/kh".into());
        let ssh = resolve_profile("p", &profile).unwrap().ssh.unwrap();
        assert_eq!((ssh.port, ssh.user.as_str()), (2200, "ops"));
        assert_eq!(ssh.key, Some(std::env::home_dir().unwrap().join(".ssh/k")));
        assert_eq!(ssh.known_hosts, Some("/etc/kh".into()));
    }

    #[test]
    fn unusable_ssh_settings_are_errors_that_name_the_profile() {
        let error = |edit: fn(&mut ProfileConfig)| {
            let mut profile = ssh_profile();
            edit(&mut profile);
            resolve_profile("billing", &profile)
                .unwrap_err()
                .to_string()
        };
        for edit in [
            (|p| p.ssh_port = Some(22)) as fn(&mut ProfileConfig),
            |p| p.ssh_user = Some("x".into()),
            |p| p.ssh_key = Some("k".into()),
            |p| p.ssh_known_hosts = Some("k".into()),
        ] {
            let mut profile = ssh_profile();
            profile.ssh_host = None;
            edit(&mut profile);
            let message = resolve_profile("billing", &profile)
                .unwrap_err()
                .to_string();
            assert!(
                message.contains("\"billing\"") && message.contains("need ssh_host"),
                "{message}"
            );
        }
        assert!(error(|p| p.ssh_host = Some(String::new())).contains("empty"));
        assert!(error(|p| p.host = Some("/var/run/postgresql".into())).contains("Unix socket"));
        assert!(
            error(|p| {
                p.host = None;
                p.url = Some("postgres://u@%2Fvar%2Frun%2Fpostgresql/app".into());
            })
            .contains("Unix socket")
        );
        assert!(error(|p| p.host = None).contains("needs `host`"));
        assert!(error(|p| p.host = None).contains("\"billing\""));
    }

    #[test]
    fn profiles_behind_different_ssh_servers_are_both_loaded() {
        let mut config = ConfigFile::default();
        for (name, server) in [("a", "one"), ("b", "two")] {
            let mut profile = ssh_profile();
            profile.ssh_host = Some(server.into());
            config.profiles.insert(name.into(), profile);
        }
        let inputs = ResolveInputs {
            config: Some(config),
            env: Some(HashMap::new()),
            ..Default::default()
        };
        assert_eq!(resolve_all(&inputs).unwrap().len(), 2);
    }
}
