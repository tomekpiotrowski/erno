use crate::global_config::{GlobalConfig, PostgresConfig};
use crate::ui;

pub async fn handle_setup() -> ui::Cmd {
    let defaults = GlobalConfig::default();

    ui::section(ui::icon::SETUP, "Global settings");
    ui::detail("Configuring ~/.erno/config.toml.");
    ui::blank();

    let admin_url = ui::prompt(
        &format!(
            "PostgreSQL admin connection URL [{}]",
            defaults.postgres.admin_url
        ),
        &defaults.postgres.admin_url,
    );

    verify_postgres_connection(&admin_url).await.map_err(|e| {
        format!(
            "PostgreSQL check failed: {e}\n\
             Check that PostgreSQL is running and the role has CREATEDB and CREATEROLE privileges."
        )
    })?;
    ui::ok("PostgreSQL connection and privileges");

    let config = GlobalConfig {
        postgres: PostgresConfig { admin_url },
    };
    config
        .save()
        .map_err(|e| format!("could not write the config: {e}"))?;

    let path = GlobalConfig::path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/.erno/config.toml".to_string());
    ui::section(ui::icon::DONE, "Done");
    ui::finished(ui::icon::DONE, format!("Config saved to {path}"));
    ui::detail("Run `erno doctor` to verify your environment.");
    Ok(())
}

async fn verify_postgres_connection(url: &str) -> Result<(), String> {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let _ = connection.await;
    });

    // Check role privileges directly instead of creating/dropping a probe DB
    // (which swallowed errors and could not detect missing CREATEROLE).
    let row = client
        .query_one(
            "SELECT rolsuper, rolcreatedb, rolcreaterole FROM pg_roles WHERE rolname = current_user",
            &[],
        )
        .await
        .map_err(|e| e.to_string())?;
    let is_super: bool = row.get(0);
    let can_create_db: bool = row.get(1);
    let can_create_role: bool = row.get(2);

    if !is_super {
        let mut missing = Vec::new();
        if !can_create_db {
            missing.push("CREATEDB");
        }
        if !can_create_role {
            missing.push("CREATEROLE");
        }
        if !missing.is_empty() {
            return Err(format!(
                "role is missing required PostgreSQL privileges: {}",
                missing.join(", ")
            ));
        }
    }
    Ok(())
}
