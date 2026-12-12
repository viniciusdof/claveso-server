use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::auth::{AuthService, Keep};
use crate::backup;
use crate::config::Config;
use crate::db::Database;
use crate::metrics::Metrics;
use crate::settings::SettingsService;
use crate::telemetry;

#[derive(usage_rs::Cli)]
#[usage(bin = "claveso-server", version)]
struct Cli {
    #[usage(subcommand)]
    command: Option<Command>,
}

#[derive(usage_rs::Subcommands)]
enum Command {
    /// Run the server (default).
    Serve,
    /// Create a user or reset a password.
    User(UserArgs),
    /// Write a database backup, or list existing ones.
    Backup(BackupArgs),
    /// Replace the database with a backup.
    Restore(RestoreArgs),
}

#[derive(Debug, usage_rs::Args)]
struct UserArgs {
    #[usage(subcommand)]
    command: UserCommand,
}

#[derive(Debug, usage_rs::Subcommands)]
enum UserCommand {
    Create(Create),
    /// Sign the user out everywhere and set a new password.
    ResetPassword(ResetPassword),
}

#[derive(Debug, usage_rs::Args)]
struct Create {
    /// Grant the admin role.
    #[usage(long)]
    admin: bool,
    /// Read the password from stdin instead of prompting.
    #[usage(long)]
    password_stdin: bool,
    /// Username.
    username: String,
}

#[derive(Debug, usage_rs::Args)]
struct ResetPassword {
    /// Read the password from stdin instead of prompting.
    #[usage(long)]
    password_stdin: bool,
    /// Username.
    username: String,
}

#[derive(Debug, usage_rs::Args)]
struct BackupArgs {
    /// Write the backup to this file instead of the backups directory.
    #[usage(long)]
    out: Option<PathBuf>,
    #[usage(subcommand)]
    command: Option<BackupCommand>,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BackupCommand {
    /// List existing backups, newest first.
    List,
}

#[derive(Debug, usage_rs::Args)]
struct RestoreArgs {
    /// Backup file to restore.
    file: PathBuf,
    /// Restore without asking for confirmation.
    #[usage(long)]
    yes: bool,
}

impl UserCommand {
    fn wants_stdin_password(&self) -> bool {
        match self {
            Self::Create(args) => args.password_stdin,
            Self::ResetPassword(args) => args.password_stdin,
        }
    }
}

pub fn main() -> ExitCode {
    match Cli::parse().command {
        Some(Command::User(args)) => with_runtime(|config| async move {
            let password = password(args.command.wants_stdin_password())?;
            run_user(&config, args.command, &password).await
        }),
        Some(Command::Backup(args)) => {
            with_runtime(|config| async move { run_backup(&config, args.out, args.command).await })
        }
        Some(Command::Restore(args)) => {
            with_runtime(|config| async move { run_restore(&config, args).await })
        }
        None | Some(Command::Serve) => serve(),
    }
}

fn with_runtime<F>(command: impl FnOnce(Config) -> F) -> ExitCode
where
    F: std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>,
{
    let config = match Config::load() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("failed to load configuration: {err}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("failed to start the async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(command(config)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn serve() -> ExitCode {
    let config = match Config::load() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("failed to load configuration: {err}");
            return ExitCode::FAILURE;
        }
    };

    // The OTLP exporter's blocking HTTP client must be built and dropped outside the runtime.
    let telemetry_guard = match telemetry::init(&config.logging) {
        Ok(guard) => guard,
        Err(err) => {
            eprintln!("failed to initialize telemetry: {err}");
            return ExitCode::FAILURE;
        }
    };

    let exit_code = match tokio::runtime::Runtime::new() {
        Ok(runtime) => match runtime.block_on(crate::run(config, telemetry_guard.exporting())) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                tracing::error!(error = %err, "server exited with error");
                ExitCode::FAILURE
            }
        },
        Err(err) => {
            tracing::error!(error = %err, "failed to start the async runtime");
            ExitCode::FAILURE
        }
    };

    telemetry_guard.shutdown();
    exit_code
}

async fn run_user(
    config: &Config,
    command: UserCommand,
    password: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open(&config.storage.database_path()).await?;
    let settings = SettingsService::new(
        db.clone(),
        Metrics::new(),
        SettingsService::load(&db).await?,
    );
    let auth = AuthService::new(db.clone(), settings);
    match command {
        UserCommand::Create(args) => {
            auth.create_user(&args.username, password, args.admin)
                .await?;
            say(format_args!("created user {}", args.username.trim()));
        }
        UserCommand::ResetPassword(args) => {
            let (id, _) = auth.find_by_username(&args.username).await?;
            auth.set_password(id, password, Keep::Nothing).await?;
            say(format_args!(
                "password reset for {}; every device and browser sign-in ended",
                args.username.trim()
            ));
        }
    }
    db.close().await;
    Ok(())
}

async fn run_backup(
    config: &Config,
    out: Option<PathBuf>,
    command: Option<BackupCommand>,
) -> Result<(), Box<dyn std::error::Error>> {
    if command.is_some() {
        for backup in backup::list(&config.storage.backups_dir()).await? {
            say(format_args!(
                "{}\t{} bytes\t{}",
                backup.name(),
                backup.bytes,
                crate::web::format_utc(backup.modified)
            ));
        }
        return Ok(());
    }
    let db = Database::open(&config.storage.database_path()).await?;
    let backup = match out {
        Some(path) => backup::create_at(&db, &path).await?,
        None => backup::create(&db, &config.storage.backups_dir()).await?,
    };
    db.close().await;
    say(format_args!("{}", backup.path.display()));
    Ok(())
}

async fn run_restore(config: &Config, args: RestoreArgs) -> Result<(), Box<dyn std::error::Error>> {
    if !args.file.exists() {
        return Err(format!("{} does not exist", args.file.display()).into());
    }
    if !args.yes && !confirm(&args.file)? {
        return Err("restore cancelled".into());
    }
    let safety = backup::restore(
        &args.file,
        &config.storage.data_dir,
        &config.storage.backups_dir(),
        &config.storage.database_path(),
    )
    .await?;
    say(format_args!(
        "restored {}; the previous database is {}",
        args.file.display(),
        safety.display()
    ));
    Ok(())
}

fn confirm(backup: &Path) -> Result<bool, std::io::Error> {
    eprintln!(
        "Restore {} over the database? Type \"yes\" to continue.",
        backup.display()
    );
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().eq_ignore_ascii_case("yes"))
}

#[allow(clippy::print_stdout, reason = "a CLI reports its results on stdout")]
fn say(message: impl std::fmt::Display) {
    println!("{message}");
}

fn password(from_stdin: bool) -> Result<String, Box<dyn std::error::Error>> {
    if from_stdin {
        let mut password = String::new();
        std::io::stdin().read_to_string(&mut password)?;
        return Ok(password.trim_end_matches(['\n', '\r']).to_owned());
    }
    Ok(rpassword::prompt_password("Password: ")?)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn parses_the_documented_commands() {
        let command = |argv: &[&str]| {
            let argv: Vec<&std::ffi::OsStr> =
                argv.iter().map(|arg| std::ffi::OsStr::new(*arg)).collect();
            Cli::parse_from(&argv).unwrap().command
        };

        assert!(command(&[]).is_none());
        assert!(matches!(command(&["serve"]), Some(Command::Serve)));
        let Some(Command::User(UserArgs {
            command: UserCommand::Create(create),
        })) = command(&["user", "create", "alice", "--admin"])
        else {
            panic!("user create");
        };
        assert!(create.admin);
        assert_eq!(create.username, "alice");
        let Some(Command::User(UserArgs {
            command: UserCommand::ResetPassword(reset),
        })) = command(&["user", "reset-password", "alice"])
        else {
            panic!("user reset-password");
        };
        assert_eq!(reset.username, "alice");
    }

    fn config(dir: &crate::testing::TempDir) -> Config {
        let mut config = Config::default();
        config.storage.data_dir = PathBuf::from(dir.path());
        config
    }

    #[tokio::test]
    async fn creates_an_admin_and_resets_its_password() {
        let dir = crate::testing::TempDir::new();
        let config = config(&dir);
        run_user(
            &config,
            UserCommand::Create(Create {
                admin: true,
                password_stdin: true,
                username: "alice".to_owned(),
            }),
            "password123",
        )
        .await
        .unwrap();

        let db = Database::open(&config.storage.database_path())
            .await
            .unwrap();
        let (id, is_admin): (i64, bool) =
            sqlx::query_as("SELECT id, is_admin FROM users WHERE username = 'alice'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert!(is_admin);

        sqlx::query(
            "INSERT INTO devices (id, user_id, name, token_hash, created_at)
             VALUES (1, ?, 'phone', zeroblob(32), 0)",
        )
        .bind(id)
        .execute(db.pool())
        .await
        .unwrap();

        run_user(
            &config,
            UserCommand::ResetPassword(ResetPassword {
                password_stdin: true,
                username: "alice".to_owned(),
            }),
            "password456",
        )
        .await
        .unwrap();

        let settings = SettingsService::new(
            db.clone(),
            Metrics::new(),
            SettingsService::load(&db).await.unwrap(),
        );
        let auth = AuthService::new(db.clone(), settings);
        assert!(auth.find_by_username("alice").await.is_ok());
        assert!(matches!(
            auth.find_by_username("bob").await,
            Err(crate::auth::AuthError::UserNotFound)
        ));
        let revoked: Option<i64> =
            sqlx::query_scalar("SELECT revoked_at FROM devices WHERE user_id = ?")
                .bind(id)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert!(revoked.is_some(), "the reset signs the device out");
        db.close().await;
    }

    #[tokio::test]
    async fn refuses_a_short_password_and_a_taken_name() {
        let dir = crate::testing::TempDir::new();
        let config = config(&dir);
        let short = run_user(
            &config,
            UserCommand::Create(Create {
                admin: false,
                password_stdin: true,
                username: "alice".to_owned(),
            }),
            "short",
        )
        .await;
        assert!(short.is_err());

        create(&config, "alice").await;
        let taken = run_user(
            &config,
            UserCommand::Create(Create {
                admin: false,
                password_stdin: true,
                username: "Alice".to_owned(),
            }),
            "password123",
        )
        .await;
        assert!(taken.is_err());
    }

    async fn create(config: &Config, username: &str) {
        let db = Database::open(&config.storage.database_path())
            .await
            .unwrap();
        let settings = SettingsService::new(
            db.clone(),
            Metrics::new(),
            SettingsService::load(&db).await.unwrap(),
        );
        AuthService::new(db.clone(), settings)
            .create_user(username, "password123", false)
            .await
            .unwrap();
        db.close().await;
    }
}
