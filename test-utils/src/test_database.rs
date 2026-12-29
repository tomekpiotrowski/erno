//! A fresh Postgres database for each test program.
//!
//! Every git worktree of a project, and every second run started while the
//! first was still going, used to share the one database in
//! `config/test.toml`. A run on older migrations reset it under the others
//! ("migration file ... is missing"), and two APIs on one database took each
//! other's jobs, so verification emails landed in the wrong mock inbox.
//!
//! The first [`setup_test`](crate::setup_test()) in a process creates
//! `<test database>_run_<process id>` with the admin role from
//! `ERNO_ADMIN_DATABASE_URL` or `~/.erno/config.toml`, and labels it with a
//! comment naming this machine and process. Rust tests have no hook that runs
//! after the last test, so the database outlives its program; the next program
//! on this machine drops every labelled database whose process is gone. Without
//! admin access (continuous integration) the plain database is used, as before.
//!
//! `erno test` and `erno clean` read and write the same label, so the format in
//! [`run_label`] must not change without changing the CLI as well.

use std::env;
use std::fs;
use std::io::Error as IoError;
use std::path::{Path, PathBuf};
use std::process;
use std::time::Duration;

use config_rs::{Config as RawConfig, File as ConfigFile, FileFormat};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, DbErr,
    Statement,
};
use thiserror::Error;

/// What every run database's comment starts with.
pub const RUN_LABEL_PREFIX: &str = "erno test run: ";

/// Postgres truncates identifiers longer than this many bytes.
const NAME_LIMIT: usize = 63;

/// Variable that names the admin connection, ahead of `~/.erno/config.toml`.
pub const ADMIN_URL_VARIABLE: &str = "ERNO_ADMIN_DATABASE_URL";

#[derive(Debug, Error)]
pub enum TestDatabaseError {
    #[error("`{0}` names no database")]
    NoDatabaseName(String),
    #[error("could not connect as admin: {0}")]
    Admin(DbErr),
    #[error("could not create `{name}`: {source}")]
    Create { name: String, source: DbErr },
    #[error("the app role cannot connect to `{name}`: {source}")]
    AppRole { name: String, source: DbErr },
    #[error("`{0}` names no role to give the database to")]
    NoRole(String),
    #[error("`{0}` already exists and isn't a finished run of this process id here")]
    Taken(String),
}

/// Who made a run database, as written in its comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLabel {
    pub host: String,
    pub pid: u32,
}

/// The comment a run database carries.
#[must_use]
pub fn run_label(host: &str, pid: u32) -> String {
    format!("{RUN_LABEL_PREFIX}host={host} pid={pid}")
}

/// Read a comment written by [`run_label`]; anything else is `None`.
#[must_use]
pub fn parse_run_label(comment: &str) -> Option<RunLabel> {
    let rest = comment.strip_prefix(RUN_LABEL_PREFIX)?;
    let (host, pid) = rest.strip_prefix("host=")?.rsplit_once(" pid=")?;
    if host.is_empty() || pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(RunLabel {
        host: host.to_string(),
        pid: pid.parse().ok()?,
    })
}

/// `<base>_run_<pid>`, with `base` shortened to fit Postgres's identifier limit.
#[must_use]
pub fn run_database_name(base: &str, pid: u32) -> String {
    let suffix = format!("_run_{pid}");
    let mut keep = NAME_LIMIT.saturating_sub(suffix.len()).min(base.len());
    while !base.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}{suffix}", &base[..keep])
}

/// Whether `name` is a run database of `base` left behind by a finished process.
///
/// Only a database that is named for `base`, labelled by this `host`, and
/// whose process `alive` says is gone counts. Anything else, labelled or not,
/// is never dropped.
pub fn is_leftover(
    name: &str,
    comment: Option<&str>,
    base: &str,
    host: &str,
    alive: impl Fn(u32) -> bool,
) -> bool {
    let Some(label) = comment.and_then(parse_run_label) else {
        return false;
    };
    label.host == host && run_database_name(base, label.pid) == name && !alive(label.pid)
}

/// The database a Postgres URL connects to.
#[must_use]
pub fn database_name(url: &str) -> Option<String> {
    let (_, path) = split_database(url)?;
    let name = path.split('?').next()?;
    (!name.is_empty()).then(|| name.to_string())
}

/// The role a Postgres URL connects as.
#[must_use]
pub fn database_user(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let (credentials, _) = rest.split_once('@')?;
    let user = credentials.split(':').next()?.trim();
    (!user.is_empty()).then(|| user.to_string())
}

/// `url` connecting to `name` instead, keeping credentials, host and query.
#[must_use]
pub fn with_database(url: &str, name: &str) -> Option<String> {
    let (start, path) = split_database(url)?;
    let query = path.find('?').map_or("", |at| &path[at..]);
    Some(format!("{start}/{name}{query}"))
}

/// Split a URL into everything before the database path, and the path itself.
///
/// The path starts at the first `/` after the credentials, so a password
/// holding a `/` doesn't end the host early.
fn split_database(url: &str) -> Option<(&str, &str)> {
    let scheme_end = url.find("://")? + 3;
    let before_query = url.find('?').unwrap_or(url.len());
    let host_start = url[scheme_end..before_query]
        .rfind('@')
        .map_or(scheme_end, |at| scheme_end + at + 1);
    let slash = host_start + url[host_start..].find('/')?;
    Some((&url[..slash], &url[slash + 1..]))
}

/// The admin connection: the variable if set, otherwise `erno setup`'s file.
#[must_use]
pub fn admin_url_from(variable: Option<String>, home: Option<&Path>) -> Option<String> {
    if let Some(url) = variable.filter(|v| !v.trim().is_empty()) {
        return Some(url);
    }
    let file = home?.join(".erno").join("config.toml");
    if !file.is_file() {
        return None;
    }
    RawConfig::builder()
        .add_source(ConfigFile::from(file).format(FileFormat::Toml))
        .build()
        .ok()?
        .get_string("postgres.admin_url")
        .ok()
        .filter(|url| !url.trim().is_empty())
}

fn admin_url() -> Option<String> {
    let home = env::var_os("HOME").map(PathBuf::from);
    admin_url_from(env::var(ADMIN_URL_VARIABLE).ok(), home.as_deref())
}

/// Double-quote a Postgres identifier.
#[must_use]
pub fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn quote_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// This machine, as written in run labels.
///
/// Its name, plus on Linux the process-id namespace: a container that shares
/// the host's name (`--network host`) has process ids of its own, so a label
/// from it must not be judged by the host's processes, or the other way round.
#[must_use]
pub fn host_name() -> String {
    let name = machine_name();
    match fs::read_link("/proc/self/ns/pid") {
        Ok(namespace) => format!("{name}/{}", namespace.display()),
        Err(_) => name,
    }
}

fn machine_name() -> String {
    #[cfg(unix)]
    {
        let mut buffer = [0u8; 256];
        // SAFETY: the buffer is valid for its whole length, and gethostname
        // writes at most that many bytes.
        let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
        if result == 0 {
            let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
            return String::from_utf8_lossy(&buffer[..end]).into_owned();
        }
    }
    env::var("HOSTNAME")
        .or_else(|_| env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
}

/// Whether a process with this id is running on this machine.
///
/// Where that can't be checked, every process counts as running, so nothing
/// is dropped.
#[must_use]
pub fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return true;
        };
        // SAFETY: signal 0 only checks that the process exists.
        if unsafe { libc::kill(pid, 0) } == 0 {
            return true;
        }
        IoError::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

async fn connect(url: &str) -> Result<DatabaseConnection, DbErr> {
    let mut options = ConnectOptions::new(url.to_string());
    // Short timeouts: an unreachable admin only means falling back to the
    // configured database, which shouldn't hold the first test up for long.
    options
        .sqlx_logging(false)
        .max_connections(1)
        .min_connections(1)
        .connect_timeout(Duration::from_secs(5))
        .acquire_timeout(Duration::from_secs(5));
    Database::connect(options).await
}

/// Drop `base`'s run databases left behind by finished processes on this machine.
///
/// Returns the names it dropped. A database it fails to drop is skipped, so a
/// stuck one never blocks a test run.
pub async fn drop_leftovers(admin: &DatabaseConnection, base: &str, host: &str) -> Vec<String> {
    let Ok(rows) = admin
        .query_all(Statement::from_string(
            DatabaseBackend::Postgres,
            format!(
                "SELECT datname, shobj_description(oid, 'pg_database') AS comment \
                 FROM pg_database WHERE shobj_description(oid, 'pg_database') LIKE {}",
                quote_literal(&format!("{RUN_LABEL_PREFIX}%"))
            ),
        ))
        .await
    else {
        return Vec::new();
    };
    let mut dropped = Vec::new();
    for row in rows {
        let Ok(name) = row.try_get::<String>("", "datname") else {
            continue;
        };
        let comment = row.try_get::<Option<String>>("", "comment").ok().flatten();
        if !is_leftover(&name, comment.as_deref(), base, host, process_alive) {
            continue;
        }
        let sql = format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            quote_identifier(&name)
        );
        if admin.execute_unprepared(&sql).await.is_ok() {
            dropped.push(name);
        }
    }
    dropped
}

/// The comment on database `name`: `None` if there is no such database,
/// `Some(None)` if it exists without one.
async fn existing_comment(
    admin: &DatabaseConnection,
    name: &str,
) -> Result<Option<Option<String>>, DbErr> {
    let row = admin
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            format!(
                "SELECT shobj_description(oid, 'pg_database') AS comment \
                 FROM pg_database WHERE datname = {}",
                quote_literal(name)
            ),
        ))
        .await?;
    Ok(row.map(|row| row.try_get::<Option<String>>("", "comment").ok().flatten()))
}

/// Whether a database labelled `comment` may be replaced by process `pid` on
/// `host`.
///
/// Only an earlier process with the same id on this machine: that one must
/// have finished, since this process holds the id now. Anything else might be
/// in use, by another machine or by hand.
#[must_use]
pub fn may_replace(comment: Option<&str>, host: &str, pid: u32) -> bool {
    comment
        .and_then(parse_run_label)
        .is_some_and(|label| label.host == host && label.pid == pid)
}

/// Create `name` for `owner` and label it, as the admin role.
///
/// The admin role may not be allowed to create a database owned by the app
/// role (Cubeast's admin can't `SET ROLE` to it). Then the database is created
/// unowned, and the app role is granted it and handed its public schema.
///
/// A database already called `name` is replaced only when [`may_replace`]
/// allows it. If anything after creating fails, the new database is dropped
/// again.
async fn create_run_database(
    admin: &DatabaseConnection,
    admin_url: &str,
    name: &str,
    owner: &str,
    host: &str,
    pid: u32,
) -> Result<(), TestDatabaseError> {
    let database = quote_identifier(name);
    let create_failed = |source| TestDatabaseError::Create {
        name: name.to_string(),
        source,
    };
    match existing_comment(admin, name).await.map_err(create_failed)? {
        None => {}
        Some(comment) if may_replace(comment.as_deref(), host, pid) => {
            admin
                .execute_unprepared(&format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"))
                .await
                .map_err(create_failed)?;
        }
        Some(_) => return Err(TestDatabaseError::Taken(name.to_string())),
    }

    let role = quote_identifier(owner);
    let owned = admin
        .execute_unprepared(&format!("CREATE DATABASE {database} OWNER {role}"))
        .await
        .is_ok();
    if !owned {
        admin
            .execute_unprepared(&format!("CREATE DATABASE {database}"))
            .await
            .map_err(create_failed)?;
    }
    let finished = finish_run_database(admin, admin_url, name, &role, owned, &run_label(host, pid))
        .await
        .map_err(create_failed);
    if finished.is_err() {
        let _ = admin
            .execute_unprepared(&format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"))
            .await;
    }
    finished
}

/// Grant a database the admin had to keep to `role`, then label it.
async fn finish_run_database(
    admin: &DatabaseConnection,
    admin_url: &str,
    name: &str,
    role: &str,
    owned: bool,
    label: &str,
) -> Result<(), DbErr> {
    let database = quote_identifier(name);
    if !owned {
        admin
            .execute_unprepared(&format!(
                "GRANT ALL PRIVILEGES ON DATABASE {database} TO {role}"
            ))
            .await?;
        let url = with_database(admin_url, name)
            .ok_or_else(|| DbErr::Custom(format!("`{admin_url}` names no database")))?;
        let inside = connect(&url).await?;
        inside
            .execute_unprepared(&format!("GRANT ALL ON SCHEMA public TO {role}"))
            .await?;
        // Owning the schema lets the test setup drop it in one go, but needs
        // the same `SET ROLE` right as `OWNER`; the grant alone is enough to
        // run the tests.
        let _ = inside
            .execute_unprepared(&format!("ALTER SCHEMA public OWNER TO {role}"))
            .await;
        let _ = inside.close().await;
    }
    // Without the label the database would never be cleaned up, so failing to
    // write it fails the whole attempt.
    admin
        .execute_unprepared(&format!(
            "COMMENT ON DATABASE {database} IS {}",
            quote_literal(label)
        ))
        .await?;
    Ok(())
}

/// Drop leftovers and create this process's run database for `base_url`.
///
/// Returns the URL to use. The caller falls back to `base_url` on an error,
/// by which point nothing half-made is left behind.
pub async fn create_fresh_database(
    admin_url: &str,
    base_url: &str,
    host: &str,
    pid: u32,
) -> Result<String, TestDatabaseError> {
    let base = database_name(base_url)
        .ok_or_else(|| TestDatabaseError::NoDatabaseName(base_url.to_string()))?;
    // Without a role in the address there is no one to grant the database
    // to, and the role that connects couldn't create tables in it.
    let owner =
        database_user(base_url).ok_or_else(|| TestDatabaseError::NoRole(base_url.to_string()))?;
    let name = run_database_name(&base, pid);
    let url = with_database(base_url, &name)
        .ok_or_else(|| TestDatabaseError::NoDatabaseName(base_url.to_string()))?;

    let admin = connect(admin_url).await.map_err(TestDatabaseError::Admin)?;
    for dropped in drop_leftovers(&admin, &base, host).await {
        eprintln!("erno: dropped leftover test database {dropped}");
    }
    let created = create_run_database(&admin, admin_url, &name, &owner, host, pid).await;
    let checked = match created {
        Ok(()) => match connect(&url).await {
            Ok(app) => {
                let _ = app.close().await;
                Ok(())
            }
            Err(source) => {
                let _ = admin
                    .execute_unprepared(&format!(
                        "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                        quote_identifier(&name)
                    ))
                    .await;
                Err(TestDatabaseError::AppRole {
                    name: name.clone(),
                    source,
                })
            }
        },
        Err(e) => Err(e),
    };
    let _ = admin.close().await;
    checked.map(|()| url)
}

/// The database URL this test program should use, given the configured one.
///
/// A fresh run database when admin access is available, otherwise
/// `configured` itself. Failures are printed and fall back to `configured`, so
/// a machine that could run the tests before still can.
pub async fn test_database_url(configured: &str) -> String {
    test_database_url_with(admin_url(), configured).await
}

async fn test_database_url_with(admin_url: Option<String>, configured: &str) -> String {
    let Some(admin_url) = admin_url else {
        return configured.to_string();
    };
    match create_fresh_database(&admin_url, configured, &host_name(), process::id()).await {
        Ok(url) => url,
        Err(e) => {
            eprintln!("erno: using the shared test database, because a fresh one failed: {e}");
            configured.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    use lets_expect::lets_expect;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    use super::*;
    use crate::setup_test::test_database_url_for_process;

    fn only_process_1_runs(pid: u32) -> bool {
        pid == 1
    }

    lets_expect! {
        expect(run_label(host, pid)) {
            when(host = "laptop", pid = 4242) as a_machine_and_process {
                to equal("erno test run: host=laptop pid=4242".to_string())
            }
        }

        expect(parse_run_label(comment)) {
            when(comment = "erno test run: host=laptop pid=4242") as a_label {
                to equal(Some(RunLabel { host: "laptop".into(), pid: 4242 }))
            }
            when(comment = "erno test run: host=my laptop pid=7") as a_host_with_a_space {
                to equal(Some(RunLabel { host: "my laptop".into(), pid: 7 }))
            }
            when(comment = "erno test run: host= pid=7") as no_host { to be_none }
            when(comment = "erno test run: host=laptop pid=") as no_pid { to be_none }
            when(comment = "erno test run: host=laptop pid=12x") as a_pid_that_is_not_a_number { to be_none }
            when(comment = "erno test run: host=laptop pid=99999999999") as a_pid_too_large { to be_none }
            when(comment = "erno test run: host=laptop") as a_missing_pid { to be_none }
            when(comment = "kept for debugging") as another_comment { to be_none }
            when(comment = "") as an_empty_comment { to be_none }
        }

        expect(run_database_name(base, pid)) {
            when(base = "cubeast_api_test", pid = 4242) as a_short_base {
                to equal("cubeast_api_test_run_4242".to_string())
            }
            when(base = &"a".repeat(60), pid = 4242) as a_base_too_long {
                to equal(format!("{}_run_4242", "a".repeat(54)))
            }
            when(base = &"a".repeat(54), pid = 4242) as a_base_that_just_fits {
                to equal(format!("{}_run_4242", "a".repeat(54)))
            }
            when(base = &format!("{}é", "a".repeat(53)), pid = 4242) as a_cut_inside_a_character {
                to equal(format!("{}_run_4242", "a".repeat(53)))
            }
        }

        expect(run_database_name(&"b".repeat(80), pid).len()) {
            when(pid = 4_194_304) as the_longest_pid_on_linux { to equal(63) }
        }

        expect(is_leftover(name, comment, "app_test", "laptop", only_process_1_runs)) {
            let comment = Some("erno test run: host=laptop pid=7");

            when(name = "app_test_run_7") as a_finished_process { to be_true }
            when(name = "app_test_run_1", comment = Some("erno test run: host=laptop pid=1")) as a_running_process { to be_false }
            when(name = "app_test_run_7", comment = Some("erno test run: host=desktop pid=7")) as another_machine { to be_false }
            when(name = "other_test_run_7") as another_project { to be_false }
            when(name = "app_test_run_8") as a_name_and_label_that_disagree { to be_false }
            when(name = "app_test_run_7", comment = None) as no_label { to be_false }
            when(name = "app_test_run_7", comment = Some("hand made")) as another_comment { to be_false }
            when(name = "app_test") as the_plain_database { to be_false }
        }

        expect(may_replace(comment, "laptop", 7)) {
            when(comment = Some("erno test run: host=laptop pid=7")) as an_earlier_process_with_this_id_here { to be_true }
            when(comment = Some("erno test run: host=desktop pid=7")) as another_machine { to be_false }
            when(comment = Some("erno test run: host=laptop pid=8")) as another_process { to be_false }
            when(comment = Some("made by hand")) as another_comment { to be_false }
            when(comment = None) as no_label { to be_false }
        }

        expect(host_name().starts_with(&machine_name())) {
            when this_machine { to be_true }
        }

        expect(database_name(url)) {
            when(url = "postgres://u:p@localhost/app_test") as a_plain_url { to equal(Some("app_test".to_string())) }
            when(url = "postgres://u:p@localhost:5432/app_test?sslmode=disable") as a_query { to equal(Some("app_test".to_string())) }
            when(url = "postgres://u:p@localhost/") as no_database { to be_none }
            when(url = "postgres://u:p@localhost") as no_path { to be_none }
            when(url = "not a url") as not_a_url { to be_none }
        }

        expect(database_user(url)) {
            when(url = "postgres://cubeast_api:secret@localhost/cubeast_api_test") as a_password { to equal(Some("cubeast_api".to_string())) }
            when(url = "postgres://erno@localhost/erno") as no_password { to equal(Some("erno".to_string())) }
            when(url = "postgres://localhost/erno") as no_user { to be_none }
            when(url = "postgres://:secret@localhost/erno") as an_empty_user { to be_none }
        }

        expect(with_database(url, "app_test_run_7")) {
            when(url = "postgres://u:p@localhost/app_test") as a_plain_url {
                to equal(Some("postgres://u:p@localhost/app_test_run_7".to_string()))
            }
            when(url = "postgres://u:p@localhost:5432/app_test?sslmode=disable&x=1") as a_query {
                to equal(Some("postgres://u:p@localhost:5432/app_test_run_7?sslmode=disable&x=1".to_string()))
            }
            when(url = "postgres://u:p/a@localhost/app_test") as a_slash_in_the_password {
                to equal(Some("postgres://u:p/a@localhost/app_test_run_7".to_string()))
            }
            when(url = "postgres://localhost") as no_path { to be_none }
        }

        expect(quote_identifier(name)) {
            when(name = "app_test") as a_plain_name { to equal("\"app_test\"".to_string()) }
            when(name = "we\"ird") as a_quote { to equal("\"we\"\"ird\"".to_string()) }
        }
    }

    /// A temporary home with an optional `~/.erno/config.toml`.
    fn home_with(config: Option<&str>) -> PathBuf {
        let home = env::temp_dir().join(format!(
            "erno-test-home-{}-{}",
            process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(home.join(".erno")).unwrap();
        if let Some(config) = config {
            fs::write(home.join(".erno").join("config.toml"), config).unwrap();
        }
        home
    }

    const FILE: &str = "[postgres]\nadmin_url = \"postgres://admin:a@localhost/postgres\"\n";

    lets_expect! {
        expect(admin_url_from(variable, home.as_deref())) {
            let variable: Option<String> = None;
            let home: Option<PathBuf> = None;

            when(variable = Some("postgres://v@localhost/postgres".to_string()), home = Some(home_with(Some(FILE)))) as the_variable_and_the_file {
                to equal(Some("postgres://v@localhost/postgres".to_string()))
            }
            when(variable = Some("  ".to_string()), home = Some(home_with(Some(FILE)))) as a_blank_variable {
                to equal(Some("postgres://admin:a@localhost/postgres".to_string()))
            }
            when(home = Some(home_with(Some(FILE)))) as only_the_file {
                to equal(Some("postgres://admin:a@localhost/postgres".to_string()))
            }
            when(home = Some(home_with(None))) as no_file { to be_none }
            when(home = Some(home_with(Some("[postgres]\n")))) as a_file_without_the_address { to be_none }
            when(home = Some(home_with(Some("not toml [")))) as a_broken_file { to be_none }
            when no_home { to be_none }
        }

        expect(process_alive(pid)) {
            when(pid = process::id()) as this_process { to be_true }
            when(pid = finished_process()) as a_finished_process { to be_false }
        }
    }

    /// The id of a process that has already exited.
    fn finished_process() -> u32 {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    fn configured_url() -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../api/config/test.toml");
        RawConfig::builder()
            .add_source(ConfigFile::from(path).format(FileFormat::Toml))
            .build()
            .expect("read api/config/test.toml")
            .get_string("database.url")
            .expect("database.url in api/config/test.toml")
    }

    async fn exists(admin: &DatabaseConnection, name: &str) -> bool {
        admin
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "SELECT 1 FROM pg_database WHERE datname = {}",
                    quote_literal(name)
                ),
            ))
            .await
            .unwrap()
            .is_some()
    }

    #[tokio::test]
    async fn without_admin_access_the_configured_database_is_used() {
        let configured = "postgres://u:p@localhost/app_test";
        assert_eq!(test_database_url_with(None, configured).await, configured);
    }

    #[tokio::test]
    async fn a_failing_admin_connection_falls_back_to_the_configured_database() {
        let configured = configured_url();
        let unreachable = "postgres://nobody:wrong@127.0.0.1:1/postgres".to_string();
        assert_eq!(
            test_database_url_with(Some(unreachable), &configured).await,
            configured
        );
    }

    #[tokio::test]
    async fn creates_a_labelled_database_and_drops_only_finished_runs() {
        let Some(admin_url) = admin_url() else {
            eprintln!("skipped: no admin access to Postgres");
            return;
        };
        let configured = configured_url();
        let base = database_name(&configured).unwrap();
        let admin = connect(&admin_url).await.unwrap();
        let host = host_name();
        let owner = database_user(&configured).unwrap();

        // Two other "runs": one finished, one still going.
        let finished = finished_process();
        let mut running = Command::new("sleep").arg("60").spawn().unwrap();
        let finished_name = run_database_name(&base, finished);
        let running_name = run_database_name(&base, running.id());
        create_run_database(&admin, &admin_url, &finished_name, &owner, &host, finished)
            .await
            .unwrap();
        create_run_database(
            &admin,
            &admin_url,
            &running_name,
            &owner,
            &host,
            running.id(),
        )
        .await
        .unwrap();

        // A third process asks for its own database.
        let third = finished_process();
        let url = create_fresh_database(&admin_url, &configured, &host, third)
            .await
            .unwrap();
        let third_name = run_database_name(&base, third);

        assert_eq!(database_name(&url), Some(third_name.clone()));
        assert!(!exists(&admin, &finished_name).await, "finished run kept");
        assert!(exists(&admin, &running_name).await, "running run dropped");
        assert!(exists(&admin, &third_name).await, "new database missing");

        // The app role can use it.
        let app = connect(&url).await.unwrap();
        app.execute_unprepared("CREATE TABLE t (id INT)")
            .await
            .unwrap();
        let _ = app.close().await;

        running.kill().unwrap();
        running.wait().unwrap();
        for name in [&running_name, &third_name] {
            admin
                .execute_unprepared(&format!(
                    "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                    quote_identifier(name)
                ))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn never_replaces_a_database_it_cannot_prove_is_a_finished_run() {
        let Some(admin_url) = admin_url() else {
            eprintln!("skipped: no admin access to Postgres");
            return;
        };
        let configured = configured_url();
        let base = database_name(&configured).unwrap();
        let admin = connect(&admin_url).await.unwrap();
        let pid = finished_process();
        let name = run_database_name(&base, pid);

        for comment in [
            None,
            Some("made by hand".to_string()),
            Some(run_label("another-machine", pid)),
        ] {
            let database = quote_identifier(&name);
            admin
                .execute_unprepared(&format!("CREATE DATABASE {database}"))
                .await
                .unwrap();
            if let Some(comment) = &comment {
                admin
                    .execute_unprepared(&format!(
                        "COMMENT ON DATABASE {database} IS {}",
                        quote_literal(comment)
                    ))
                    .await
                    .unwrap();
            }

            let result = create_fresh_database(&admin_url, &configured, &host_name(), pid).await;
            assert!(
                matches!(result, Err(TestDatabaseError::Taken(_))),
                "{comment:?}: {result:?}"
            );
            assert!(exists(&admin, &name).await, "{comment:?}: dropped");
            admin
                .execute_unprepared(&format!("DROP DATABASE {database} WITH (FORCE)"))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn an_address_without_a_role_falls_back_to_the_configured_database() {
        let Some(admin_url) = admin_url() else {
            eprintln!("skipped: no admin access to Postgres");
            return;
        };
        let configured = "postgres://localhost/app_test";
        let result = create_fresh_database(&admin_url, configured, &host_name(), 7).await;
        assert!(
            matches!(result, Err(TestDatabaseError::NoRole(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn this_program_runs_on_its_own_database_when_admin_access_exists() {
        let configured = configured_url();
        let used = test_database_url_for_process(&configured).await;
        if admin_url().is_some() {
            assert_eq!(
                database_name(&used),
                Some(run_database_name(
                    &database_name(&configured).unwrap(),
                    process::id()
                ))
            );
        } else {
            assert_eq!(used, configured);
        }
    }
}
