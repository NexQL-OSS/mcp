// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! `profile readonly-role --create`: make a read-only login with an admin
//! connection that is used once, and save a profile for it. CLI only.
//!
//! The password is generated here and only ever leaves as a SCRAM-SHA-256
//! verifier (in `CREATE ROLE`) or through the secret store, so it reaches
//! neither the terminal, the config file, nor the server's statement log.

use std::io::{IsTerminal, Write};
use std::path::Path;

use nexql_conn::{
    ConfigFile, ConnError, ConnectionParams, ENCRYPTED_FILE_PROVIDER, ProfileConfig,
    ResolvedConnection, StoredCredential, connect_once, connection_target, postgres_error_reason,
    resolve_profile,
};
use nexql_policy::{NEXQL_READONLY_ROLE, readonly_role_sql, readonly_role_statements};
use postgres_protocol::escape::{escape_identifier, escape_literal};
use tokio_postgres::config::Host;
use tokio_postgres::{Client, GenericClient};

/// `pg_read_all_data` first appeared here.
const MIN_SERVER_VERSION: i32 = 140_000;
const PASSWORD_PLACEHOLDER: &str = "'<password verifier>'";

#[derive(clap::Args, Debug, Default, Clone)]
pub struct Args {
    /// Create the role and save a read-only profile for it. The connection
    /// given by --profile, the URL, flags or environment is used as the admin
    /// login for this one run and is not saved.
    #[arg(long)]
    pub create: bool,
    /// Name of the role. Default: nexql_readonly.
    #[arg(long)]
    pub role: Option<String>,
    /// Name of the saved profile. Default: <database>-readonly.
    #[arg(long, value_name = "PROFILE", requires = "create")]
    pub save_as: Option<String>,
    /// Run without asking for confirmation.
    #[arg(long, requires = "create")]
    pub yes: bool,
    /// The role exists: give it a new password and apply the grants again.
    #[arg(long, requires = "create")]
    pub rotate_password: bool,
    /// Overwrite a saved profile with the same name.
    #[arg(long, requires = "create")]
    pub replace: bool,
    /// Also run `REVOKE CREATE ON SCHEMA public FROM PUBLIC`, which affects
    /// every role. Needed where the server still grants it.
    #[arg(long, requires = "create")]
    pub revoke_public_create: bool,
    /// Print the new password if it cannot be saved. Off by default.
    #[arg(long, requires = "create")]
    pub show_password_on_failure: bool,
}

impl Args {
    fn role_name(&self) -> Result<&str, String> {
        let role = self.role.as_deref().unwrap_or(NEXQL_READONLY_ROLE);
        let reason = if role.is_empty() {
            "it is empty"
        } else if role.len() > 63 {
            "PostgreSQL cuts names off after 63 bytes"
        } else if role.chars().any(char::is_control) {
            "it holds a control character"
        } else if role.starts_with("pg_") || role == "public" || role == "none" {
            "PostgreSQL reserves it"
        } else {
            return Ok(role);
        };
        Err(format!(
            "cannot use this role name: {reason}. Pick another with --role."
        ))
    }

    /// The SQL shown without `--create`.
    pub fn printed_sql(&self) -> Result<String, String> {
        let role = self.role_name()?;
        Ok(match self.role {
            Some(_) => readonly_role_sql().replace(NEXQL_READONLY_ROLE, &escape_identifier(role)),
            None => readonly_role_sql().to_owned(),
        })
    }
}

/// Ask on the terminal. Without one there is nobody to ask.
pub fn confirm_on_terminal() -> Result<bool, String> {
    if !std::io::stdin().is_terminal() {
        return Err(
            "stdin is not a terminal, so there is no way to confirm. Nothing was changed. \
Pass --yes to run without asking."
                .into(),
        );
    }
    print!("Run this? [y/N] ");
    std::io::stdout().flush().map_err(|e| e.to_string())?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|e| e.to_string())?;
    Ok(is_yes(&answer))
}

fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Where the new password is kept; [`nexql_conn::store_profile_password`].
pub type StoreSecret<'a> = &'a dyn Fn(&str, &str) -> Result<StoredCredential, ConnError>;

pub async fn create(
    admin: &ResolvedConnection,
    config_path: &Path,
    args: &Args,
    confirm: &mut dyn FnMut() -> Result<bool, String>,
    store: StoreSecret<'_>,
    out: &mut dyn Write,
) -> Result<(), String> {
    let role = args.role_name()?;
    let ident = escape_identifier(role);
    let config = load_config(config_path)?;

    let target = connection_target(&admin.params);
    let mut client = connect_once(&admin.params)
        .await
        .map_err(|e| format!("could not connect to {target}: {}", reason(&e)))?;
    let row = client
        .query_one(
            "SELECT current_setting('server_version_num')::int, current_setting('server_version'), \
             current_database()::text, current_user::text",
            &[],
        )
        .await
        .map_err(sql_error)?;
    let version_num: i32 = row.get(0);
    let version: String = row.get(1);
    let database: String = row.get(2);
    let admin_user: String = row.get(3);
    check_server_version(version_num, &version)?;

    let save_as = args
        .save_as
        .clone()
        .unwrap_or_else(|| format!("{database}-readonly"));
    let existing = config.profiles.get(&save_as);
    if existing.is_some() && !args.replace {
        return Err(format!(
            "a profile named '{save_as}' already exists. Pass --replace to overwrite it, or \
--save-as to use another name. Nothing was changed."
        ));
    }

    // Keep the restrictions of the profile being replaced, else of the admin's,
    // so that switching to the new profile never shows more than before.
    let mut profile = profile_for(&admin.params, &database, role)?;
    // The new profile goes the same way as the admin's connection did.
    if let Some(from) = &admin.profile
        && admin.params.ssh.is_some()
    {
        profile.keep_ssh_from(from);
    }
    if let Some(from) = existing.or(admin.profile.as_ref()) {
        profile.schemas = from.schemas.clone();
        profile.deny_schemas = from.deny_schemas.clone();
        profile.deny_tables = from.deny_tables.clone();
        profile.pii_columns = from.pii_columns.clone();
    }
    check_profile_reaches(&save_as, &profile, role, &database)?;

    let role_exists = client
        .query_opt("SELECT 1 FROM pg_roles WHERE rolname = $1::text", &[&role])
        .await
        .map_err(sql_error)?
        .is_some();
    match (role_exists, args.rotate_password) {
        (true, false) => {
            return Err(format!(
                "role {ident} already exists. Pass --rotate-password to give it a new password \
and apply the grants again, or --role to create a different one. Nothing was changed."
            ));
        }
        (false, true) => {
            return Err(format!(
                "role {ident} does not exist, so there is no password to rotate. Run without \
--rotate-password. Nothing was changed."
            ));
        }
        (true, true) => check_existing_role(&client, role).await?,
        (false, false) => {}
    }

    let public_create = can_create_in_public(&client, "public").await?;
    if public_create && !args.revoke_public_create {
        return Err(
            "this server lets every role create tables in schema public (the default up to \
PostgreSQL 14), so the new role could too. Pass --revoke-public-create to also run \
REVOKE CREATE ON SCHEMA public FROM PUBLIC. That affects all roles: grant CREATE back to \
the ones that need it. Nothing was changed."
                .into(),
        );
    }
    let public_writable = writable_tables(&client, "public").await?;

    let statements = |password: &str| {
        let [create_role, grant_read, read_only] = readonly_role_statements(&ident, password);
        let mut sql = vec![
            if role_exists {
                format!("ALTER ROLE {ident} PASSWORD {password}")
            } else {
                create_role
            },
            format!(
                "GRANT CONNECT ON DATABASE {} TO {ident}",
                escape_identifier(&database)
            ),
            grant_read,
            read_only,
        ];
        if public_create {
            sql.push("REVOKE CREATE ON SCHEMA public FROM PUBLIC".into());
        }
        sql
    };

    let io = |e: std::io::Error| e.to_string();
    writeln!(out, "Server:   {target} (PostgreSQL {version})").map_err(io)?;
    writeln!(out, "Database: {database} (admin login: {admin_user})").map_err(io)?;
    writeln!(
        out,
        "Profile:  '{save_as}' (read-only) in {}",
        config_path.display()
    )
    .map_err(io)?;
    writeln!(out, "\nSQL, run in one transaction:\n  BEGIN;").map_err(io)?;
    for statement in statements(PASSWORD_PLACEHOLDER) {
        writeln!(out, "  {statement};").map_err(io)?;
    }
    writeln!(out, "  COMMIT;\n").map_err(io)?;
    if !public_writable.is_empty() {
        writeln!(
            out,
            "warning: every role may write to these tables, so this one can too: {}. \
REVOKE those grants from PUBLIC if that is not intended.\n",
            public_writable[..public_writable.len().min(5)].join(", ")
        )
        .map_err(io)?;
    }
    out.flush().map_err(io)?;
    if !args.yes && !confirm()? {
        return Err("Cancelled. Nothing was changed.".into());
    }

    let password = new_password()?;
    let verifier = postgres_protocol::password::scram_sha_256(password.as_bytes());
    let tx = client.transaction().await.map_err(sql_error)?;
    for statement in statements(&escape_literal(&verifier)) {
        tx.batch_execute(&statement)
            .await
            .map_err(|e| format!("{} Nothing was changed.", sql_error(e)))?;
    }
    // A REVOKE by someone who does not own the schema only warns.
    if can_create_in_public(&tx, role).await? {
        return Err(format!(
            "role {ident} could still create tables in schema public. Run this as the schema's \
owner or a superuser. Nothing was changed."
        ));
    }
    tx.commit().await.map_err(sql_error)?;
    let done = if role_exists { "updated" } else { "created" };

    // The password is lost unless it is saved, so say how to get a new one.
    let not_saved = |what: String| {
        let shown = if args.show_password_on_failure {
            format!(" The password is: {password}")
        } else {
            String::new()
        };
        format!(
            "role {ident} was {done}, but {what} No profile was saved. Fix that, then run this \
again with --rotate-password (and --replace if the profile exists).{shown}"
        )
    };

    let mut with_password = profile.clone();
    with_password.password = Some(password.clone());
    verify_login(&save_as, &with_password, role)
        .await
        .map_err(|e| {
            not_saved(format!(
                "logging in as it failed: {e}. Check that pg_hba.conf allows this role to log \
in with a password from this machine."
            ))
        })?;

    let stored = store(&save_as, &password)
        .map_err(|e| not_saved(format!("its password could not be stored: {e}.")))?;
    let encrypted_file = stored.provider == ENCRYPTED_FILE_PROVIDER;
    profile.credential_provider = Some(stored.provider);
    profile.password_file = stored.password_file;
    // Read again: the file may have changed while we waited at the prompt.
    let mut config = load_config(config_path).map_err(|e| not_saved(format!("{e}.")))?;
    config.upsert_profile(save_as.clone(), profile);
    config.save(config_path).map_err(|e| {
        not_saved(format!(
            "{} could not be written: {e}.",
            config_path.display()
        ))
    })?;

    if encrypted_file {
        writeln!(
            out,
            "warning: {}",
            nexql_conn::encrypted_file_storage_warning()
        )
        .map_err(io)?;
    }
    writeln!(
        out,
        "Role {ident} {done} and checked. Saved read-only profile '{save_as}'. \
Use it with: nexql-mcp --profile {save_as:?}"
    )
    .map_err(io)
}

fn check_server_version(version_num: i32, version: &str) -> Result<(), String> {
    if version_num >= MIN_SERVER_VERSION {
        return Ok(());
    }
    Err(format!(
        "PostgreSQL {version} has no pg_read_all_data role; --create needs 14 or newer. \
On an older server, create the role by hand and grant it SELECT on the tables it should \
read. Nothing was changed."
    ))
}

fn load_config(path: &Path) -> Result<ConfigFile, String> {
    if !path.exists() {
        return Ok(ConfigFile::default());
    }
    ConfigFile::load_path_migrated(path)
        .map(|(config, _)| config)
        .map_err(|e| {
            format!(
                "could not read {} ({e}); fix or move it first",
                path.display()
            )
        })
}

/// The new profile: where the admin connected, as `role`. The admin's password
/// and client certificate are left behind.
fn profile_for(
    admin: &ConnectionParams,
    database: &str,
    role: &str,
) -> Result<ProfileConfig, String> {
    let config = nexql_conn::tls::pg_config_from_params(admin).map_err(|e| e.to_string())?;
    let host = match config.get_hosts().first() {
        Some(Host::Tcp(name)) if name.contains(':') && !name.starts_with('[') => {
            format!("[{name}]")
        }
        Some(Host::Tcp(name)) => name.clone(),
        // A socket directory has to be percent-encoded to sit in a URL.
        #[cfg(unix)]
        Some(Host::Unix(path)) => path.display().to_string().replace('/', "%2F"),
        None => "localhost".into(),
    };
    Ok(ProfileConfig {
        host: Some(host),
        port: Some(config.get_ports().first().copied().unwrap_or(5432)),
        dbname: Some(database.to_owned()),
        user: Some(role.to_owned()),
        sslmode: admin.sslmode.clone(),
        sslrootcert: admin.sslrootcert.clone(),
        access_mode: Some("read".into()),
        ..Default::default()
    })
}

/// A saved profile becomes a URL; refuse names that would not survive it,
/// rather than save a profile that logs in as someone else.
fn check_profile_reaches(
    name: &str,
    profile: &ProfileConfig,
    role: &str,
    database: &str,
) -> Result<(), String> {
    let mut probe = profile.clone();
    probe.password = Some("probe".into());
    let intact = resolve_profile(name, &probe)
        .and_then(|params| nexql_conn::tls::pg_config_from_params(&params))
        .is_ok_and(|c| c.get_user() == Some(role) && c.get_dbname() == Some(database));
    if intact {
        return Ok(());
    }
    Err(
        "a profile cannot hold this role or database name: characters such as / ? # % : \
change its meaning in a connection URL. Pick another --role. Nothing was changed."
            .into(),
    )
}

/// Rotating must not hand out, as "read-only", a role that can do more.
async fn check_existing_role(client: &Client, role: &str) -> Result<(), String> {
    let row = client
        .query_one(
            "SELECT rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication OR rolbypassrls, \
             rolcanlogin AND rolinherit FROM pg_roles WHERE rolname = $1::text",
            &[&role],
        )
        .await
        .map_err(sql_error)?;
    let refuse = |why: String| {
        Err(format!(
            "role {} {why}. Fix that, or pick a new name with --role. Nothing was changed.",
            escape_identifier(role)
        ))
    };
    if row.get(0) {
        return refuse(
            "is a superuser or may create databases or roles, replicate, or bypass row security"
                .into(),
        );
    }
    if !row.get::<_, bool>(1) {
        return refuse("cannot log in or does not inherit its grants (LOGIN INHERIT)".into());
    }
    let member_of: Vec<String> = client
        .query(
            "SELECT rolname::text FROM pg_roles WHERE rolname <> $1::text \
             AND rolname <> 'pg_read_all_data' AND pg_has_role($1::text::name, oid, 'MEMBER') \
             ORDER BY 1",
            &[&role],
        )
        .await
        .map_err(sql_error)?
        .iter()
        .map(|r| r.get(0))
        .collect();
    if !member_of.is_empty() {
        return refuse(format!("is also a member of {}", member_of.join(", ")));
    }
    let public = writable_tables(client, "public").await?;
    let own: Vec<String> = writable_tables(client, role)
        .await?
        .into_iter()
        .filter(|t| !public.contains(t))
        .collect();
    if !own.is_empty() {
        return refuse(format!("may write to {}", own.join(", ")));
    }
    if can_create_in_public(client, role).await? && !can_create_in_public(client, "public").await? {
        return refuse("may create tables in schema public".into());
    }
    Ok(())
}

/// `who` is a role name, or `public` for what every role is granted.
async fn can_create_in_public(client: &impl GenericClient, who: &str) -> Result<bool, String> {
    client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = 'public' \
             AND has_schema_privilege($1::text::name, oid, 'CREATE'))",
            &[&who],
        )
        .await
        .map(|r| r.get(0))
        .map_err(sql_error)
}

/// Tables and views outside the system schemas that `who` may change.
async fn writable_tables(client: &Client, who: &str) -> Result<Vec<String>, String> {
    let rows = client
        .query(
            "SELECT format('%I.%I', n.nspname, c.relname) FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') \
               AND n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\\_%' \
               AND has_schema_privilege($1::text::name, n.oid, 'USAGE') \
               AND (has_table_privilege($1::text::name, c.oid, 'INSERT, UPDATE, DELETE, TRUNCATE') \
                    OR has_any_column_privilege($1::text::name, c.oid, 'INSERT, UPDATE')) \
             ORDER BY 1",
            &[&who],
        )
        .await
        .map_err(sql_error)?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

/// Log in the way the saved profile will, and check what the role turned out to be.
async fn verify_login(name: &str, profile: &ProfileConfig, role: &str) -> Result<(), String> {
    let params = resolve_profile(name, profile).map_err(|e| e.to_string())?;
    let client = connect_once(&params).await.map_err(|e| reason(&e))?;
    let row = client
        .query_one(
            "SELECT current_user::text = $1::text AND current_setting('is_superuser') = 'off' \
             AND NOT pg_has_role('pg_read_server_files', 'MEMBER')",
            &[&role],
        )
        .await
        .map_err(sql_error)?;
    if row.get(0) {
        Ok(())
    } else {
        Err("the login is not the plain read-only role that was asked for".into())
    }
}

/// 32 random bytes, hex encoded so it needs no escaping anywhere.
fn new_password() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| format!("could not generate a password: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn reason(err: &ConnError) -> String {
    match err {
        ConnError::Postgres(pg) => postgres_error_reason(pg),
        other => other.to_string(),
    }
}

fn sql_error(err: tokio_postgres::Error) -> String {
    format!("the server refused: {}.", postgres_error_reason(&err))
}

#[cfg(test)]
#[path = "readonly_role_tests.rs"]
mod tests;
