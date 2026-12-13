pub(crate) mod access;
pub(crate) mod action_groups;
pub(crate) mod activity_log;
pub(crate) mod camera_health;
pub(crate) mod camera_recording_rule_conditions;
pub(crate) mod camera_recording_rule_groups;
pub(crate) mod camera_recording_rules;
pub(crate) mod camera_recording_segments;
pub(crate) mod camera_recording_sessions;
pub(crate) mod cameras;
pub(crate) mod command_choices;
#[cfg(test)]
mod contention_tests;
pub(crate) mod device_event_log;
pub(crate) mod devices;
pub(crate) mod interface;
mod models;
pub(crate) mod pending_commands;
pub(crate) mod personal;
pub(crate) mod rooms;
pub(crate) mod schedule_drafts;
pub(crate) mod settings;
pub(crate) mod state_alias_contexts;
pub(crate) mod subscriptions;
pub(crate) mod telegram_message_claims;
pub(crate) mod ui_confirmations;
pub(crate) mod ui_drafts;
pub(crate) mod ui_text_pages;
pub(crate) mod user;
pub(crate) mod user_display;
pub(crate) mod user_notification_schedule;

use anyhow::{Context, Result};
use log::info;
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqlitePool};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use user::*;

const SLOW_SQLITE_OPERATION_WARNING: Duration = Duration::from_secs(2);

pub async fn init(db_path: &Path, migrations_dir: &Path) -> Result<SqlitePool> {
    crate::config::validate_migrations_directory(migrations_dir)?;
    let migrator = Migrator::new(migrations_dir)
        .await
        .with_context(|| format!("Cannot load migrations from {}", migrations_dir.display()))?;
    anyhow::ensure!(
        migrator
            .iter()
            .any(|migration| migration.migration_type.is_up_migration()),
        "MIGRATIONS_PATH has no migrations to apply: {}",
        migrations_dir.display()
    );

    // SQLite still treats a leading `file:` or the special name `:memory:`
    // as a connection directive when SQLx is given a relative filename.
    let db_path = if db_path.is_absolute() {
        db_path.to_owned()
    } else {
        std::env::current_dir()
            .context("Error resolving the database path")?
            .join(db_path)
    };
    prepare_db_dir(&db_path).context("Error preparing db dir")?;

    let opts = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .busy_timeout(std::time::Duration::from_secs(30));

    let pool = SqlitePool::connect_with(opts)
        .await
        .context("Error connecting to database")?;

    migrator
        .run(&pool)
        .await
        .context("Error running migrations")?;
    info!("Migrations applied.");

    Ok(pool)
}

pub(crate) fn sanitize_error(error: &str) -> String {
    let mut value = error.replace('\n', " ");
    if value.len() > 500 {
        let mut end = 500;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value.truncate(end);
    }
    value
}

pub(crate) async fn log_slow_operation<T, F>(operation: &'static str, future: F) -> T
where
    F: Future<Output = T>,
{
    let started_at = Instant::now();
    let result = future.await;
    let elapsed = started_at.elapsed();

    if elapsed >= SLOW_SQLITE_OPERATION_WARNING {
        log::warn!("Slow SQLite operation {} took {:?}", operation, elapsed);
    }

    result
}

fn prepare_db_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            info!("Create DB folder: {:?}", parent);
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Fail create dir {:?}", parent))?;
        }
    }

    Ok(())
}

#[derive(Debug, Clone)]
pub struct SystemStats {
    pub users: i64,
    pub rooms: i64,
    pub active_devices: i64,
    pub archived_devices: i64,
    pub subscriptions: i64,
    pub recent_events: i64,
}

pub async fn get_system_stats(pool: &SqlitePool) -> Result<SystemStats> {
    Ok(SystemStats {
        users: count_query("SELECT COUNT(*) FROM users", pool).await?,
        rooms: count_query("SELECT COUNT(*) FROM rooms WHERE hide = 0", pool).await?,
        active_devices: count_query("SELECT COUNT(*) FROM devices WHERE archived = 0", pool)
            .await?,
        archived_devices: count_query("SELECT COUNT(*) FROM devices WHERE archived != 0", pool)
            .await?,
        subscriptions: count_query("SELECT COUNT(*) FROM subscriptions", pool).await?,
        recent_events: count_query("SELECT COUNT(*) FROM device_event_log", pool).await?,
    })
}

async fn count_query(sql: &'static str, pool: &SqlitePool) -> Result<i64> {
    Ok(sqlx::query_scalar::<_, i64>(sql).fetch_one(pool).await?)
}

pub async fn create_timestamped_backup(pool: &SqlitePool) -> Result<PathBuf> {
    let mut connection = pool.acquire().await?;
    let database_file: String =
        sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
            .fetch_one(&mut *connection)
            .await?;
    anyhow::ensure!(
        !database_file.is_empty(),
        "A file-backed SQLite database is required to create a persistent backup"
    );
    let database_dir = Path::new(&database_file)
        .parent()
        .context("SQLite database has no parent directory")?;
    let backup_root = database_dir.join("backups");
    std::fs::create_dir_all(&backup_root)
        .with_context(|| format!("Cannot create backup directory {}", backup_root.display()))?;

    let suffix: String = sqlx::query_scalar("SELECT lower(hex(randomblob(16)))")
        .fetch_one(&mut *connection)
        .await?;
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let backup_dir = backup_root.join(format!("bot_data_{stamp}_{suffix}"));
    let mut directory = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directory.mode(0o700);
    }
    directory
        .create(&backup_dir)
        .with_context(|| format!("Cannot reserve backup directory {}", backup_dir.display()))?;

    let staging = backup_dir.join(".partial.db");
    let path = backup_dir.join("bot_data.db");
    let result = async {
        let mut file = std::fs::OpenOptions::new();
        file.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            file.mode(0o600);
        }
        file.open(&staging)
            .context("Cannot reserve temporary backup file")?;
        create_backup(&staging, &mut connection).await?;
        std::fs::rename(&staging, &path).context("Cannot publish SQLite backup")?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(error) = result {
        // Only remove the unpublished file in the directory that we reserved.
        let _ = std::fs::remove_file(&staging);
        let _ = std::fs::remove_dir(&backup_dir);
        return Err(error);
    }
    info!("SQLite backup created: {}", path.display());
    Ok(path)
}

async fn create_backup(path: &Path, connection: &mut SqliteConnection) -> Result<()> {
    sqlx::query("VACUUM INTO ?")
        .bind(path.to_str().context("SQLite backup path is not UTF-8")?)
        .execute(connection)
        .await
        .context("DB backup create error")?;
    Ok(())
}

pub type StateMap = std::collections::HashMap<String, std::collections::HashMap<String, String>>;
pub async fn get_state_aliases(pool: &SqlitePool) -> StateMap {
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT entity_id, original_state, human_state FROM state_aliases")
            .fetch_all(pool)
            .await
            .unwrap_or_default();

    let mut map = std::collections::HashMap::new();
    for (eid, orig, human) in rows {
        map.entry(eid)
            .or_insert_with(std::collections::HashMap::new)
            .insert(orig, human);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn database_reopens_literal_filenames_with_url_punctuation() -> Result<()> {
        const CHILD: &str = "TELEGRAM_HA_LITERAL_DATABASE_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let root = std::env::temp_dir().join(format!(
                "ha-literal-database-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap()
            ));
            std::fs::create_dir(&root)?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "db::tests::database_reopens_literal_filenames_with_url_punctuation",
                    "--nocapture",
                ])
                .current_dir(&root)
                .env(CHILD, "1")
                .output();
            let cleanup = std::fs::remove_dir_all(&root);
            let output = output?;
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            cleanup?;
            return Ok(());
        }

        let migrations = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        let names = [
            "bot.db",
            "дом%20архив.db",
            "дом?архив.db",
            "file:configured.db",
            ":memory:",
        ];
        for (index, name) in names.into_iter().enumerate() {
            let path = Path::new(name);
            let pool = init(path, &migrations).await?;
            let user = index as u64 + 42;
            add_user(user, &pool).await?;
            assert_eq!(
                sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
                    .fetch_one(&pool)
                    .await?,
                "wal"
            );
            pool.close().await;
            assert!(path.is_file(), "Expected {}", path.display());
            let reopened = init(path, &migrations).await?;
            assert!(user_exists(user, &reopened).await);
            reopened.close().await;
        }
        assert_eq!(std::fs::read_dir(".")?.count(), names.len());
        Ok(())
    }

    #[tokio::test]
    async fn invalid_migration_source_leaves_new_and_existing_databases_untouched() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "ha-migration-source-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir(&root)?;
        let missing = root.join("missing");
        let file = root.join("migration-file.sql");
        std::fs::write(&file, "SELECT 1;")?;
        let empty = root.join("empty");
        std::fs::create_dir(&empty)?;
        let unreadable = root.join("invalid-encoding");
        std::fs::create_dir(&unreadable)?;
        std::fs::write(unreadable.join("1_invalid.sql"), [0xff])?;
        let new_db_dir = root.join("new");
        let db_path = new_db_dir.join("bot.sqlite3");
        for source in [&missing, &file, &empty, &unreadable] {
            let error = init(&db_path, source).await.unwrap_err();
            assert!(error.to_string().contains(source.to_str().unwrap()));
            assert!(!new_db_dir.exists());
        }

        let pool = init(&db_path, Path::new("migrations")).await?;
        add_user(42, &pool).await?;
        pool.close().await;
        let before = std::fs::read(&db_path)?;
        assert!(init(&db_path, &missing).await.is_err());
        assert_eq!(std::fs::read(&db_path)?, before);
        let reopened = init(&db_path, Path::new("migrations")).await?;
        assert!(user_exists(42, &reopened).await);
        reopened.close().await;
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn error_messages_keep_valid_utf8_within_byte_limit() {
        for input in [
            "a".repeat(499),
            "a".repeat(500),
            "a".repeat(501),
            format!("x{}", "я".repeat(300)),
            format!("{}🙂", "a".repeat(499)),
            "я🙂\n".repeat(100),
        ] {
            let clean = input.replace('\n', " ");
            let actual = sanitize_error(&input);
            assert!(actual.len() <= 500);
            assert!(clean.starts_with(&actual));
            assert!(!actual.contains('\n'));
            assert!(
                actual.len() == clean.len()
                    || actual.len() + clean[actual.len()..].chars().next().unwrap().len_utf8()
                        > 500
            );
        }
    }

    #[tokio::test]
    async fn activity_log_accepts_long_multibyte_error() -> Result<()> {
        let pool = SqlitePool::connect("sqlite::memory:").await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        let message = format!("x{}\n🙂", "я".repeat(300));
        activity_log::log(
            activity_log::NewActivity {
                user_id: None,
                kind: "test",
                entity_type: "test",
                entity_id: None,
                action: "test",
                status: "error",
                message: Some(&message),
            },
            &pool,
        )
        .await?;
        let rows = activity_log::list_recent(None, true, 1, &pool).await?;
        assert_eq!(
            rows[0].message.as_deref(),
            Some(sanitize_error(&message).as_str())
        );
        Ok(())
    }

    #[tokio::test]
    async fn backup_binds_paths_with_quotes_and_preserves_data() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "ha-backup-{}-{}-'quote'.db",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let source_path = path.with_extension("source.db");
        // Use a disk database as in production. SQLite OPEN_MEMORY also applies
        // to attached databases used internally by VACUUM INTO.
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&source_path)
                    .create_if_missing(true),
            )
            .await?;
        sqlx::query("CREATE TABLE backup_probe (value TEXT NOT NULL)")
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO backup_probe VALUES (?)")
            .bind("Проверка резервной копии")
            .execute(&pool)
            .await?;
        let mut connection = pool.acquire().await?;
        create_backup(&path, &mut connection).await?;
        assert!(create_backup(&path, &mut connection).await.is_err());
        drop(connection);
        anyhow::ensure!(path.is_file(), "Backup file missing: {}", path.display());
        let backup = SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .read_only(true),
        )
        .await?;
        let value: String = sqlx::query_scalar("SELECT value FROM backup_probe")
            .fetch_one(&backup)
            .await?;
        assert_eq!(value, "Проверка резервной копии");
        backup.close().await;
        pool.close().await;
        std::fs::remove_file(path)?;
        std::fs::remove_file(source_path)?;
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_admin_backups_are_published_beside_the_wal_database() -> Result<()> {
        let data = std::env::temp_dir().join(format!(
            "ha-backup-volume-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir(&data)?;
        let pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(data.join("source.db"))
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                .create_if_missing(true),
        )
        .await?;
        sqlx::query("CREATE TABLE probe (value TEXT NOT NULL)")
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO probe VALUES ('persisted')")
            .execute(&pool)
            .await?;

        let (first, second) = tokio::try_join!(
            create_timestamped_backup(&pool),
            create_timestamped_backup(&pool)
        )?;
        assert_ne!(first, second);
        pool.close().await;
        let backup_root = data.join("backups").canonicalize()?;
        for path in [first, second] {
            assert!(path.canonicalize()?.starts_with(&backup_root));
            assert!(!path.with_file_name(".partial.db").exists());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(std::fs::metadata(&path)?.permissions().mode() & 0o077, 0);
            }
            let restored = SqlitePool::connect_with(
                SqliteConnectOptions::new().filename(path).read_only(true),
            )
            .await?;
            let value: String = sqlx::query_scalar("SELECT value FROM probe")
                .fetch_one(&restored)
                .await?;
            assert_eq!(value, "persisted");
            restored.close().await;
        }
        std::fs::remove_dir_all(&data)?;
        Ok(())
    }

    #[tokio::test]
    async fn system_stats_counts_core_tables() -> Result<()> {
        let pool = SqlitePool::connect("sqlite::memory:").await?;
        sqlx::query("CREATE TABLE users (id INTEGER PRIMARY KEY)")
            .execute(&pool)
            .await?;
        sqlx::query("CREATE TABLE rooms (id INTEGER PRIMARY KEY, hide INTEGER NOT NULL DEFAULT 0)")
            .execute(&pool)
            .await?;
        sqlx::query(
            "CREATE TABLE devices (id INTEGER PRIMARY KEY, archived INTEGER NOT NULL DEFAULT 0)",
        )
        .execute(&pool)
        .await?;
        sqlx::query("CREATE TABLE subscriptions (user_id INTEGER, entity_id TEXT)")
            .execute(&pool)
            .await?;
        sqlx::query("CREATE TABLE device_event_log (id INTEGER PRIMARY KEY)")
            .execute(&pool)
            .await?;

        sqlx::query("INSERT INTO users (id) VALUES (1), (2)")
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO rooms (id, hide) VALUES (1, 0), (2, 1)")
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO devices (id, archived) VALUES (1, 0), (2, 1)")
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO subscriptions (user_id, entity_id) VALUES (1, 'sensor.a')")
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO device_event_log (id) VALUES (1), (2), (3)")
            .execute(&pool)
            .await?;

        let stats = get_system_stats(&pool).await?;

        assert_eq!(stats.users, 2);
        assert_eq!(stats.rooms, 1);
        assert_eq!(stats.active_devices, 1);
        assert_eq!(stats.archived_devices, 1);
        assert_eq!(stats.subscriptions, 1);
        assert_eq!(stats.recent_events, 3);

        Ok(())
    }
}
