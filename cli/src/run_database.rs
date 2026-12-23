//! Fresh, labelled test databases for single runs.
//!
//! Two end-to-end runs at once used to boot two APIs on one test database:
//! each API's worker took the other's email jobs, so verification emails went
//! missing from the mock inbox. `erno test` gives the API its own database for
//! the run instead.
//!
//! This mirrors `erno::tests::test_database`, which does the same for every
//! `cargo test` program: names are `<test database>_run_<process id>`, and the
//! comment `erno test run: host=<machine> pid=<process id>` marks a database as
//! one Erno may drop once that process is gone. Both sides must keep the
//! format in step.

use std::time::Duration;

use tokio_postgres::{Client, Config, NoTls};

use crate::global_config::GlobalConfig;

pub const RUN_LABEL_PREFIX: &str = "erno test run: ";

/// Variable that names the admin connection, ahead of `~/.erno/config.toml`.
pub const ADMIN_URL_VARIABLE: &str = "ERNO_ADMIN_DATABASE_URL";

/// Postgres truncates identifiers longer than this many bytes.
const NAME_LIMIT: usize = 63;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLabel {
    pub host: String,
    pub pid: u32,
}

#[must_use]
pub fn run_label(host: &str, pid: u32) -> String {
    format!("{RUN_LABEL_PREFIX}host={host} pid={pid}")
}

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

/// Whether `name` is a run database of `base` left behind on `host` by a
/// process `alive` says is gone.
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

/// `url` connecting to `name` instead, keeping credentials, host and query.
#[must_use]
pub fn with_database(url: &str, name: &str) -> Option<String> {
    let scheme_end = url.find("://")? + 3;
    let before_query = url.find('?').unwrap_or(url.len());
    let host_start = url[scheme_end..before_query]
        .rfind('@')
        .map_or(scheme_end, |at| scheme_end + at + 1);
    let slash = host_start + url[host_start..].find('/')?;
    let path = &url[slash + 1..];
    let query = path.find('?').map_or("", |at| &path[at..]);
    Some(format!("{}/{name}{query}", &url[..slash]))
}

#[must_use]
pub fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn quote_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// This machine, as written in run labels: its name, plus on Linux the
/// process-id namespace.
///
/// A container sharing the host's name (`--network host`) has process ids of
/// its own, so its labels must not be judged by the host's processes. The api
/// crate's `erno::tests::test_database::host_name` writes the same.
#[must_use]
pub fn host_name() -> String {
    let name = machine_name();
    match std::fs::read_link("/proc/self/ns/pid") {
        Ok(namespace) => format!("{name}/{}", namespace.display()),
        Err(_) => name,
    }
}

fn machine_name() -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is valid for its whole length, and gethostname writes
    // at most that many bytes.
    let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if result == 0 {
        let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
        return String::from_utf8_lossy(&buffer[..end]).into_owned();
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_string())
}

/// The admin connection: `ERNO_ADMIN_DATABASE_URL`, else `~/.erno/config.toml`.
///
/// The same order the api crate's test setup uses, so a test program and the
/// end-to-end API agree on whether runs get their own databases.
pub fn admin_url() -> Option<String> {
    if let Ok(url) = std::env::var(ADMIN_URL_VARIABLE) {
        if !url.trim().is_empty() {
            return Some(url);
        }
    }
    GlobalConfig::load().ok().map(|c| c.postgres.admin_url)
}

/// Whether a process with this id is running here. Unsure means yes.
#[must_use]
pub fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return true;
    };
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn db_err(error: &tokio_postgres::Error) -> String {
    error
        .as_db_error()
        .map(|d| d.message().to_string())
        .unwrap_or_else(|| error.to_string())
}

pub async fn connect(url: &str) -> Result<Client, String> {
    let mut config: Config = url.parse().map_err(|e| db_err(&e))?;
    // An address that silently drops traffic would otherwise hold `erno test`
    // for the operating system's two-minute timeout before falling back.
    config.connect_timeout(Duration::from_secs(5));
    let (client, connection) = config.connect(NoTls).await.map_err(|e| db_err(&e))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
}

/// Every run database left behind on this machine, for any of `bases`.
pub async fn leftovers(admin: &Client, bases: &[String], host: &str) -> Vec<String> {
    let sql = format!(
        "SELECT datname, shobj_description(oid, 'pg_database') \
         FROM pg_database WHERE shobj_description(oid, 'pg_database') LIKE {}",
        quote_literal(&format!("{RUN_LABEL_PREFIX}%"))
    );
    let Ok(rows) = admin.query(&sql, &[]).await else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for row in rows {
        let name: String = row.get(0);
        let comment: Option<String> = row.get(1);
        if bases
            .iter()
            .any(|base| is_leftover(&name, comment.as_deref(), base, host, process_alive))
        {
            found.push(name);
        }
    }
    found.sort();
    found
}

pub async fn drop_database(admin: &Client, name: &str) -> Result<(), String> {
    admin
        .execute(
            &format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                quote_identifier(name)
            ),
            &[],
        )
        .await
        .map(|_| ())
        .map_err(|e| db_err(&e))
}

/// Whether a database labelled `comment` may be replaced by process `pid` on
/// `host`: only an earlier process with the same id on this machine, which
/// must have finished since this one holds the id now.
#[must_use]
pub fn may_replace(comment: Option<&str>, host: &str, pid: u32) -> bool {
    comment
        .and_then(parse_run_label)
        .is_some_and(|label| label.host == host && label.pid == pid)
}

/// Create and label `<base>_run_<pid>` for `owner`, after dropping `base`'s
/// leftovers. Returns the new database's name and URL.
///
/// The admin role may not be allowed to create a database owned by the app
/// role (Cubeast's can't `SET ROLE` to it). Then it is created unowned, and the
/// app role is granted it and handed its public schema, as
/// `ensure_test_database` does. On an error nothing half-made is left behind,
/// and nothing this process didn't create is dropped.
pub async fn create_run_database(
    admin_url: &str,
    base_url: &str,
    base: &str,
    owner: &str,
    host: &str,
    pid: u32,
) -> Result<(String, String), String> {
    let name = run_database_name(base, pid);
    let url = with_database(base_url, &name)
        .ok_or_else(|| format!("could not point {base_url} at {name}"))?;
    let admin = connect(admin_url)
        .await
        .map_err(|e| format!("could not connect as admin: {e}"))?;
    for leftover in leftovers(&admin, &[base.to_string()], host).await {
        if drop_database(&admin, &leftover).await.is_ok() {
            crate::ui::ok(format!("dropped leftover test database {leftover}"));
        }
    }

    let existing = admin
        .query_opt(
            "SELECT shobj_description(oid, 'pg_database') FROM pg_database WHERE datname = $1",
            &[&name],
        )
        .await
        .map_err(|e| db_err(&e))?;
    if let Some(row) = existing {
        let comment: Option<String> = row.get(0);
        if !may_replace(comment.as_deref(), host, pid) {
            return Err(format!(
                "{name} already exists and isn't a finished run of this process id here"
            ));
        }
        drop_database(&admin, &name).await?;
    }

    let database = quote_identifier(&name);
    let role = quote_identifier(owner);
    let owned = admin
        .execute(&format!("CREATE DATABASE {database} OWNER {role}"), &[])
        .await
        .is_ok();
    if !owned {
        admin
            .execute(&format!("CREATE DATABASE {database}"), &[])
            .await
            .map_err(|e| format!("could not create {name}: {}", db_err(&e)))?;
    }
    let finished = finish(
        &admin,
        admin_url,
        &name,
        &role,
        owned,
        &run_label(host, pid),
    )
    .await;
    let usable = match finished {
        Ok(()) => connect(&url)
            .await
            .map(|_| ())
            .map_err(|e| format!("the app role cannot connect to {name}: {e}")),
        Err(e) => Err(e),
    };
    if let Err(e) = usable {
        let _ = drop_database(&admin, &name).await;
        return Err(e);
    }
    Ok((name, url))
}

/// Grant a database the admin had to keep to `role`, then label it.
async fn finish(
    admin: &Client,
    admin_url: &str,
    name: &str,
    role: &str,
    owned: bool,
    label: &str,
) -> Result<(), String> {
    let database = quote_identifier(name);
    let failed = |e: tokio_postgres::Error| format!("could not set up {name}: {}", db_err(&e));
    if !owned {
        admin
            .execute(
                &format!("GRANT ALL PRIVILEGES ON DATABASE {database} TO {role}"),
                &[],
            )
            .await
            .map_err(failed)?;
        let inside_url = with_database(admin_url, name)
            .ok_or_else(|| format!("could not point {admin_url} at {name}"))?;
        let inside = connect(&inside_url).await?;
        inside
            .execute(&format!("GRANT ALL ON SCHEMA public TO {role}"), &[])
            .await
            .map_err(failed)?;
        // Owning the schema needs the same `SET ROLE` right as `OWNER`; the
        // grant alone is enough to run the API.
        let _ = inside
            .execute(&format!("ALTER SCHEMA public OWNER TO {role}"), &[])
            .await;
    }
    // Unlabelled, it would never be cleaned up.
    admin
        .execute(
            &format!("COMMENT ON DATABASE {database} IS {}", quote_literal(label)),
            &[],
        )
        .await
        .map_err(failed)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use lets_expect::lets_expect;

    use super::*;

    /// The id of a process that has already exited.
    fn finished_process() -> u32 {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    fn only_process_1_runs(pid: u32) -> bool {
        pid == 1
    }

    lets_expect! {
        expect(run_label(host, pid)) {
            when(host = "laptop", pid = 4242) as a_machine_and_process {
                // The api crate's `erno::tests::test_database` writes exactly this.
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
            when(comment = "kept for debugging") as another_comment { to be_none }
        }

        expect(run_database_name(base, pid)) {
            when(base = "cubeast_api_test", pid = 4242) as a_short_base {
                to equal("cubeast_api_test_run_4242".to_string())
            }
            when(base = &"a".repeat(60), pid = 4242) as a_base_too_long {
                to equal(format!("{}_run_4242", "a".repeat(54)))
            }
            when(base = &format!("{}é", "a".repeat(53)), pid = 4242) as a_cut_inside_a_character {
                to equal(format!("{}_run_4242", "a".repeat(53)))
            }
        }

        expect(is_leftover(name, comment, "app_test", "laptop", only_process_1_runs)) {
            let comment = Some("erno test run: host=laptop pid=7");

            when(name = "app_test_run_7") as a_finished_process { to be_true }
            when(name = "app_test_run_1", comment = Some("erno test run: host=laptop pid=1")) as a_running_process { to be_false }
            when(name = "app_test_run_7", comment = Some("erno test run: host=desktop pid=7")) as another_machine { to be_false }
            when(name = "other_test_run_7") as another_project { to be_false }
            when(name = "app_test_run_8") as a_name_and_label_that_disagree { to be_false }
            when(name = "app_test_run_7", comment = None) as no_label { to be_false }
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

        expect(with_database(url, "app_test_run_7")) {
            when(url = "postgres://u:p@localhost/app_test") as a_plain_url {
                to equal(Some("postgres://u:p@localhost/app_test_run_7".to_string()))
            }
            when(url = "postgres://u:p@localhost:5432/app_test?sslmode=disable") as a_query {
                to equal(Some("postgres://u:p@localhost:5432/app_test_run_7?sslmode=disable".to_string()))
            }
            when(url = "postgres://u:p/a@localhost/app_test") as a_slash_in_the_password {
                to equal(Some("postgres://u:p/a@localhost/app_test_run_7".to_string()))
            }
            when(url = "postgres://localhost") as no_path { to be_none }
        }

        expect(process_alive(pid)) {
            when(pid = std::process::id()) as this_process { to be_true }
            when(pid = finished_process()) as a_finished_process { to be_false }
        }
    }
}
