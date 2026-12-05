#[allow(unused_macros)]
macro_rules! println {
    ($($arg:tt)*) => {{
        tavily_hikari::emit_legacy_stdio_event(
            tavily_hikari::LegacyStdIoLevel::Info,
            module_path!(),
            file!(),
            line!(),
            format_args!($($arg)*),
        )
    }};
}

#[allow(unused_macros)]
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        tavily_hikari::emit_legacy_stdio_event(
            tavily_hikari::LegacyStdIoLevel::Warn,
            module_path!(),
            file!(),
            line!(),
            format_args!($($arg)*),
        )
    }};
}

mod server;

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

use argon2::password_hash::PasswordHash;
use clap::{Parser, Subcommand};
use dotenvy::dotenv;
use tavily_hikari::{
    AdminPasskeyScope, DEFAULT_UPSTREAM, HaMode, LOW_QUOTA_DEPLETION_THRESHOLD_DEFAULT,
    PgConfigError, PgStartupPlan, PgStore, RuntimeLogFormat, TavilyProxy, TavilyProxyOptions,
    create_admin_passkey_reset_token_for_database,
};
use tracing::{error, info, warn};

#[derive(Debug, Parser)]
#[command(
    author,
    version = env!("APP_EFFECTIVE_VERSION"),
    about = "Tavily reverse proxy with key rotation"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<CliCommand>,

    /// Tavily API keys（逗号分隔或重复传参）
    #[arg(
        long,
        value_delimiter = ',',
        env = "TAVILY_API_KEYS",
        hide_env_values = true
    )]
    keys: Vec<String>,

    /// 上游 Tavily MCP 端点
    #[arg(long, env = "TAVILY_UPSTREAM", default_value = DEFAULT_UPSTREAM)]
    upstream: String,

    /// 代理监听地址
    #[arg(long, env = "PROXY_BIND", default_value = "127.0.0.1")]
    bind: String,

    /// 代理监听端口
    #[arg(long, env = "PROXY_PORT", default_value_t = 8787)]
    port: u16,

    /// SQLite 数据库存储路径
    #[arg(long, env = "PROXY_DB_PATH", default_value = "data/tavily_proxy.db")]
    db_path: String,

    /// PostgreSQL 连接串；留空时启动直接拒绝（服务端只支持 PostgreSQL）
    #[arg(long, env = "PROXY_DATABASE_URL", hide_env_values = true)]
    database_url: Option<String>,

    /// 跳过启动时的 PostgreSQL 自动迁移，只校验结构（缺表即拒绝启动）
    #[arg(long, default_value_t = false)]
    no_auto_migrate: bool,

    /// Xray binary path used for share-link based forward proxies.
    #[arg(long, env = "XRAY_BINARY", default_value = "xray")]
    xray_binary: String,

    /// Xray runtime directory for generated per-node configs.
    #[arg(long, env = "XRAY_RUNTIME_DIR")]
    xray_runtime_dir: Option<PathBuf>,

    /// Web 静态资源目录（指向打包后的前端 dist）
    #[arg(long, env = "WEB_STATIC_DIR")]
    static_dir: Option<PathBuf>,

    /// Forward proxy 用户标识请求头
    #[arg(long, env = "FORWARD_AUTH_HEADER")]
    forward_auth_header: Option<String>,

    /// Forward proxy 管理员标识值
    #[arg(long, env = "FORWARD_AUTH_ADMIN_VALUE")]
    forward_auth_admin_value: Option<String>,

    /// Forward proxy 昵称请求头
    #[arg(long, env = "FORWARD_AUTH_NICKNAME_HEADER")]
    forward_auth_nickname_header: Option<String>,

    /// 管理员模式昵称（覆盖前端显示）
    #[arg(long, env = "ADMIN_MODE_NAME")]
    admin_mode_name: Option<String>,

    /// Enable/disable ForwardAuth admin authentication (default false).
    #[arg(
        long,
        env = "ADMIN_AUTH_FORWARD_ENABLED",
        num_args = 0..=1,
        default_missing_value = "true"
    )]
    admin_auth_forward_enabled: Option<bool>,

    /// Enable/disable built-in admin login (cookie session) (default false).
    #[arg(long, env = "ADMIN_AUTH_BUILTIN_ENABLED", default_value_t = false)]
    admin_auth_builtin_enabled: bool,

    /// Built-in admin password (legacy; prefer ADMIN_AUTH_BUILTIN_PASSWORD_HASH).
    #[arg(long, env = "ADMIN_AUTH_BUILTIN_PASSWORD", hide_env_values = true)]
    admin_auth_builtin_password: Option<String>,

    /// Built-in admin password hash (PHC string, recommended).
    #[arg(long, env = "ADMIN_AUTH_BUILTIN_PASSWORD_HASH", hide_env_values = true)]
    admin_auth_builtin_password_hash: Option<String>,

    /// Enable/disable passkey admin login.
    #[arg(long, env = "ADMIN_AUTH_PASSKEY_ENABLED", default_value_t = false)]
    admin_auth_passkey_enabled: bool,

    /// WebAuthn relying-party ID for admin passkeys, normally the public host.
    #[arg(long, env = "ADMIN_PASSKEY_RP_ID")]
    admin_passkey_rp_id: Option<String>,

    /// WebAuthn origin for admin passkeys, for example https://tavily-tw.ivanli.cc.
    #[arg(long, env = "ADMIN_PASSKEY_RP_ORIGIN")]
    admin_passkey_rp_origin: Option<String>,

    /// One-time passkey challenge TTL.
    #[arg(long, env = "ADMIN_PASSKEY_CHALLENGE_TTL_SECS", default_value_t = 300)]
    admin_passkey_challenge_ttl_secs: i64,

    /// Admin passkey session cookie max age.
    #[arg(
        long,
        env = "ADMIN_PASSKEY_SESSION_MAX_AGE_SECS",
        default_value_t = 60 * 60 * 24 * 14
    )]
    admin_passkey_session_max_age_secs: i64,

    /// 开发模式：放开管理接口权限（仅本地验证使用）
    #[arg(long, env = "DEV_OPEN_ADMIN", default_value_t = false)]
    dev_open_admin: bool,

    /// Tavily Usage API base (for quota/usage sync)
    #[arg(
        long,
        env = "TAVILY_USAGE_BASE",
        default_value = "https://api.tavily.com"
    )]
    usage_base: String,

    /// Low remaining-credit threshold for suppressing monthly auto-restore after Tavily 432.
    #[arg(
        long,
        env = "LOW_QUOTA_DEPLETION_THRESHOLD",
        default_value_t = LOW_QUOTA_DEPLETION_THRESHOLD_DEFAULT.to_string()
    )]
    low_quota_depletion_threshold: String,

    /// Hosted API origin used to resolve registration IP geo metadata for imported API keys.
    #[arg(
        long,
        env = "API_KEY_IP_GEO_ORIGIN",
        default_value = "https://api.country.is"
    )]
    api_key_ip_geo_origin: String,

    /// Enable/disable LinuxDo OAuth2 login for user-facing flow.
    #[arg(long, env = "LINUXDO_OAUTH_ENABLED", default_value_t = false)]
    linuxdo_oauth_enabled: bool,

    /// LinuxDo OAuth2 client id.
    #[arg(long, env = "LINUXDO_OAUTH_CLIENT_ID")]
    linuxdo_oauth_client_id: Option<String>,

    /// LinuxDo OAuth2 client secret.
    #[arg(long, env = "LINUXDO_OAUTH_CLIENT_SECRET", hide_env_values = true)]
    linuxdo_oauth_client_secret: Option<String>,

    /// LinuxDo OAuth2 authorize endpoint.
    #[arg(
        long,
        env = "LINUXDO_OAUTH_AUTHORIZE_URL",
        default_value = "https://connect.linux.do/oauth2/authorize"
    )]
    linuxdo_oauth_authorize_url: String,

    /// LinuxDo OAuth2 token endpoint.
    #[arg(
        long,
        env = "LINUXDO_OAUTH_TOKEN_URL",
        default_value = "https://connect.linux.do/oauth2/token"
    )]
    linuxdo_oauth_token_url: String,

    /// LinuxDo OAuth2 userinfo endpoint.
    #[arg(
        long,
        env = "LINUXDO_OAUTH_USERINFO_URL",
        default_value = "https://connect.linux.do/api/user"
    )]
    linuxdo_oauth_userinfo_url: String,

    /// LinuxDo OAuth2 requested scope.
    #[arg(long, env = "LINUXDO_OAUTH_SCOPE", default_value = "user")]
    linuxdo_oauth_scope: String,

    /// OAuth callback URL for this service.
    #[arg(long, env = "LINUXDO_OAUTH_REDIRECT_URL")]
    linuxdo_oauth_redirect_url: Option<String>,

    /// Encryption key used to persist LinuxDo refresh tokens (32 raw bytes or base64/base64url).
    #[arg(
        long,
        env = "LINUXDO_OAUTH_REFRESH_TOKEN_CRYPT_KEY",
        hide_env_values = true
    )]
    linuxdo_oauth_refresh_token_crypt_key: Option<String>,

    /// Enable/disable the daily LinuxDo user profile sync scheduler.
    #[arg(long, env = "LINUXDO_OAUTH_USER_SYNC_ENABLED", default_value_t = true)]
    linuxdo_oauth_user_sync_enabled: bool,

    /// Daily LinuxDo user profile sync time in server local time (`HH:mm`).
    #[arg(long, env = "LINUXDO_OAUTH_USER_SYNC_AT", default_value = "06:20")]
    linuxdo_oauth_user_sync_at: String,

    /// Max age for persisted user session cookie.
    #[arg(long, env = "USER_SESSION_MAX_AGE_SECS", default_value_t = 60 * 60 * 24 * 14)]
    user_session_max_age_secs: i64,

    /// One-time OAuth login state TTL.
    #[arg(long, env = "OAUTH_LOGIN_STATE_TTL_SECS", default_value_t = 600)]
    oauth_login_state_ttl_secs: i64,

    /// Enable LinuxDo Credit recharge payment flow.
    #[arg(long, env = "LINUXDO_CREDIT_ENABLED", default_value_t = false)]
    linuxdo_credit_enabled: bool,

    /// LinuxDo Credit application client id.
    #[arg(long, env = "LINUXDO_CREDIT_CLIENT_ID")]
    linuxdo_credit_client_id: Option<String>,

    /// LinuxDo Credit application client secret.
    #[arg(long, env = "LINUXDO_CREDIT_CLIENT_SECRET", hide_env_values = true)]
    linuxdo_credit_client_secret: Option<String>,

    /// Ed25519 merchant private key for LinuxDo Credit LDC signing.
    #[arg(
        long,
        env = "LINUXDO_CREDIT_MERCHANT_PRIVATE_KEY",
        hide_env_values = true
    )]
    linuxdo_credit_merchant_private_key: Option<String>,

    /// LinuxDo Credit LDC submit endpoint.
    #[arg(
        long,
        env = "LINUXDO_CREDIT_SUBMIT_URL",
        default_value = "https://credit.linux.do/epay/pay/submit.php"
    )]
    linuxdo_credit_submit_url: String,

    /// Optional order-level LinuxDo Credit notify URL.
    #[arg(long, env = "LINUXDO_CREDIT_NOTIFY_URL")]
    linuxdo_credit_notify_url: Option<String>,

    /// Optional order-level LinuxDo Credit return URL.
    #[arg(long, env = "LINUXDO_CREDIT_RETURN_URL")]
    linuxdo_credit_return_url: Option<String>,

    /// Enable test pricing: 1 LDC buys 1 monthly credit.
    #[arg(
        long,
        env = "LINUXDO_CREDIT_TEST_PRICE_ENABLED",
        default_value_t = false
    )]
    linuxdo_credit_test_price_enabled: bool,

    /// Compatibility switch. Only `single` is supported; any other value fails startup.
    #[arg(long, env = "HA_MODE", default_value = "single")]
    ha_mode: String,

    /// Stable node id used for the node-local admin passkey scope.
    #[arg(long, env = "NODE_ID", default_value = "single")]
    node_id: String,

    /// Process role: `all` serves both planes (default), `control` owns API/SPA/schedulers,
    /// `core` owns only the data plane (`/mcp` and `/api/tavily/*`).
    #[arg(long, env = "HIKARI_ROLE", default_value = "all", value_parser = server::Role::parse)]
    role: server::Role,

    /// Runtime log formatter (`json` by default, `text` for fallback grep workflows).
    #[arg(long, env = "RUNTIME_LOG_FORMAT", value_enum, default_value_t = RuntimeLogFormat::Json)]
    log_format: RuntimeLogFormat,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    Admin(AdminCommand),
}

#[derive(Debug, Parser)]
struct AdminCommand {
    #[command(subcommand)]
    command: AdminSubcommand,
}

#[derive(Debug, Subcommand)]
enum AdminSubcommand {
    Passkey(AdminPasskeyCommand),
}

#[derive(Debug, Parser)]
struct AdminPasskeyCommand {
    #[command(subcommand)]
    command: AdminPasskeySubcommand,
}

#[derive(Debug, Subcommand)]
enum AdminPasskeySubcommand {
    /// Create a one-time URL for admin passkey enrollment.
    ResetUrl(AdminPasskeyResetUrlCommand),
}

#[derive(Debug, Parser)]
struct AdminPasskeyResetUrlCommand {
    /// Public base URL for the Hikari instance, for example https://tavily.example.com.
    #[arg(long)]
    base_url: String,

    /// One-time reset URL TTL in seconds.
    #[arg(long, default_value_t = 3600)]
    ttl_secs: i64,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenv().ok();
    let cli = Cli::parse();
    tavily_hikari::init_runtime_logging(cli.log_format);
    let ha_mode = HaMode::parse(&cli.ha_mode);
    if ha_mode != HaMode::Single {
        return Err(format!(
            "HA_MODE={} is no longer supported; this build serves single-node only",
            ha_mode.as_str()
        )
        .into());
    }
    let role = cli.role;
    info!(
        component = "startup",
        event = "role_resolved",
        role = role.as_str(),
        serves_core = role.serves_core(),
        serves_control = role.serves_control(),
        schedulers = role.runs_schedulers(),
        "resolved process role"
    );

    // Ensure parent directory for database exists when using nested path like data/tavily_proxy.db
    let db_path = Path::new(&cli.db_path);
    if let Some(parent) = db_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    info!(
        component = "startup",
        event = "database_path_resolved",
        path = %db_path.display(),
        log_format = %cli.log_format,
        "resolved runtime database path"
    );

    if let Some(command) = &cli.command {
        handle_cli_command(command, &cli).await?;
        return Ok(());
    }

    // PostgreSQL is the only storage backend, so the handle for this probe stays alive for
    // the process lifetime and the pool it opened serves the request path. The dedicated
    // core role owns no database: it serves from its CoreRuntime snapshot and never opens
    // a pool, so the gate is skipped entirely.
    let _postgres_store = if role_requires_postgres_gate(role) {
        match start_postgres_gate_if_configured(&cli).await {
            Ok(store) => store,
            Err(err) => {
                // Print the `Display` message (missing relations, connection cause) instead of
                // the derived `Debug` that `main` would emit for a boxed error.
                error!(
                    component = "startup",
                    event = "pg_startup_gate_failed",
                    err = %err,
                    "postgresql startup gate failed; refusing to start"
                );
                std::process::exit(1);
            }
        }
    } else {
        info!(
            component = "startup",
            event = "pg_startup_gate_skipped",
            role = role.as_str(),
            "core role skips the postgresql startup gate"
        );
        None
    };

    let admin_passkey_rp_id = trim_optional(cli.admin_passkey_rp_id.clone());
    let admin_passkey_rp_origin = trim_optional(cli.admin_passkey_rp_origin.clone());

    let proxy_options = TavilyProxyOptions {
        xray_binary: cli.xray_binary,
        xray_runtime_dir: cli.xray_runtime_dir.unwrap_or_else(|| {
            TavilyProxyOptions::from_database_path(&cli.db_path).xray_runtime_dir
        }),
        forward_proxy_trace_url: TavilyProxyOptions::from_database_path(&cli.db_path)
            .forward_proxy_trace_url,
        low_quota_depletion_threshold: tavily_hikari::parse_low_quota_depletion_threshold(
            Some(&cli.low_quota_depletion_threshold),
            "LOW_QUOTA_DEPLETION_THRESHOLD",
        ),
        health_readiness_grace_period: std::time::Duration::from_secs(90),
        database_url: if role.serves_control() {
            cli.database_url.clone()
        } else {
            None
        },
    };
    let proxy_startup = if role.serves_control() {
        server::ProxyStartup::Ready(Box::new(
            TavilyProxy::with_options(cli.keys, &cli.upstream, &cli.db_path, proxy_options).await?,
        ))
    } else {
        // The core shell is assembled inside `serve`, after the CoreRuntime it takes its
        // offline snapshot defaults from has been opened.
        server::ProxyStartup::Core {
            upstream: cli.upstream.clone(),
            options: proxy_options,
        }
    };
    let addr: SocketAddr = format!("{}:{}", cli.bind, cli.port).parse()?;

    let forward_auth_header = parse_header_name(cli.forward_auth_header, "FORWARD_AUTH_HEADER")?;
    let forward_auth_nickname_header = parse_header_name(
        cli.forward_auth_nickname_header,
        "FORWARD_AUTH_NICKNAME_HEADER",
    )?;
    let forward_auth_admin_value = cli
        .forward_auth_admin_value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let forward_auth_enabled = effective_forward_auth_enabled(
        cli.admin_auth_forward_enabled,
        forward_auth_header.is_some(),
        forward_auth_admin_value.is_some(),
    );
    if forward_auth_enabled && cli.admin_auth_forward_enabled.is_none() {
        warn!(
            component = "startup",
            event = "forward_auth_compat_auto_enabled",
            "ForwardAuth auto-enabled because FORWARD_AUTH_HEADER and FORWARD_AUTH_ADMIN_VALUE are configured; set ADMIN_AUTH_FORWARD_ENABLED=true to make this explicit"
        );
    }

    let forward_auth = server::ForwardAuthConfig::new(
        forward_auth_header,
        forward_auth_admin_value,
        forward_auth_nickname_header,
        cli.admin_mode_name
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
    );
    let builtin_password = cli
        .admin_auth_builtin_password
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let builtin_password_hash = cli
        .admin_auth_builtin_password_hash
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());

    if let Some(ref hash) = builtin_password_hash {
        PasswordHash::new(hash)
            .map(|_| ())
            .map_err(|_| "ADMIN_AUTH_BUILTIN_PASSWORD_HASH must be a valid PHC string")?;
    }

    // Admin authentication is control-plane configuration; the core role serves no admin
    // surface and has no store to read persisted password settings from.
    if role.serves_control() {
        let persisted_admin_password_available = if cli.admin_auth_builtin_enabled
            && builtin_password.is_none()
            && builtin_password_hash.is_none()
        {
            proxy_startup
                .ready()
                .ok_or("control role must own a store-backed proxy")?
                .get_admin_password_settings()
                .await?
                .is_some_and(admin_password_settings_has_enabled_hash)
        } else {
            false
        };

        if builtin_admin_requires_startup_secret(
            cli.admin_auth_builtin_enabled,
            builtin_password.is_some(),
            builtin_password_hash.is_some(),
            persisted_admin_password_available,
        ) {
            return Err(
                "ADMIN_AUTH_BUILTIN_PASSWORD (or ADMIN_AUTH_BUILTIN_PASSWORD_HASH) must be set when ADMIN_AUTH_BUILTIN_ENABLED=true"
                    .into(),
            );
        }
    }

    if cli.admin_auth_builtin_enabled {
        match (&builtin_password_hash, &builtin_password) {
            (Some(_), Some(_)) => info!(
                component = "startup",
                event = "builtin_auth_configured",
                mode = "password_hash_preferred",
                "built-in auth configured with both password and password hash; preferring hash"
            ),
            (None, Some(_)) => warn!(
                component = "startup",
                event = "builtin_auth_configured",
                mode = "plaintext_password",
                "built-in auth configured with plaintext password; prefer ADMIN_AUTH_BUILTIN_PASSWORD_HASH"
            ),
            _ => {}
        }
    }

    let admin_auth = server::AdminAuthOptions {
        forward_auth_enabled,
        builtin_auth_enabled: cli.admin_auth_builtin_enabled,
        builtin_auth_password: builtin_password,
        builtin_auth_password_hash: builtin_password_hash,
        passkey_auth_enabled: cli.admin_auth_passkey_enabled,
        passkey_rp_id: admin_passkey_rp_id,
        passkey_rp_origin: admin_passkey_rp_origin,
        passkey_challenge_ttl_secs: cli.admin_passkey_challenge_ttl_secs,
        passkey_session_max_age_secs: cli.admin_passkey_session_max_age_secs,
    };

    let linuxdo_oauth_client_id = cli
        .linuxdo_oauth_client_id
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let linuxdo_oauth_client_secret = cli
        .linuxdo_oauth_client_secret
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let linuxdo_oauth_redirect_url = cli
        .linuxdo_oauth_redirect_url
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let linuxdo_oauth_scope = {
        let scope = cli.linuxdo_oauth_scope.trim();
        if scope.is_empty() {
            "user".to_string()
        } else {
            scope.to_string()
        }
    };
    let linuxdo_oauth_refresh_token_crypt_key =
        match parse_linuxdo_refresh_token_crypt_key(cli.linuxdo_oauth_refresh_token_crypt_key) {
            Ok(value) => value,
            Err(err) => {
                warn!(
                    component = "startup",
                    event = "linuxdo_refresh_token_key_invalid",
                    err = %err,
                    "linuxdo refresh-token persistence and daily user sync stay disabled"
                );
                None
            }
        };
    let linuxdo_oauth_user_sync_at =
        parse_hhmm(&cli.linuxdo_oauth_user_sync_at).ok_or_else(|| {
            format!(
                "LINUXDO_OAUTH_USER_SYNC_AT must use HH:mm format, got '{}'",
                cli.linuxdo_oauth_user_sync_at
            )
        })?;

    if cli.linuxdo_oauth_enabled
        && (linuxdo_oauth_client_id.is_none()
            || linuxdo_oauth_client_secret.is_none()
            || linuxdo_oauth_redirect_url.is_none())
    {
        return Err(
            "LINUXDO_OAUTH_CLIENT_ID, LINUXDO_OAUTH_CLIENT_SECRET and LINUXDO_OAUTH_REDIRECT_URL are required when LINUXDO_OAUTH_ENABLED=true"
                .into(),
        );
    }

    let linuxdo_oauth = server::LinuxDoOAuthOptions {
        enabled: cli.linuxdo_oauth_enabled,
        client_id: linuxdo_oauth_client_id,
        client_secret: linuxdo_oauth_client_secret,
        authorize_url: cli.linuxdo_oauth_authorize_url.trim().to_string(),
        token_url: cli.linuxdo_oauth_token_url.trim().to_string(),
        userinfo_url: cli.linuxdo_oauth_userinfo_url.trim().to_string(),
        scope: linuxdo_oauth_scope,
        redirect_url: linuxdo_oauth_redirect_url,
        refresh_token_crypt_key: linuxdo_oauth_refresh_token_crypt_key,
        user_sync_enabled: cli.linuxdo_oauth_user_sync_enabled,
        user_sync_at: linuxdo_oauth_user_sync_at,
        session_max_age_secs: cli.user_session_max_age_secs.max(60),
        login_state_ttl_secs: cli.oauth_login_state_ttl_secs.max(60),
    };
    let linuxdo_credit = server::LinuxDoCreditOptions {
        enabled: cli.linuxdo_credit_enabled,
        client_id: cli
            .linuxdo_credit_client_id
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
        client_secret: cli
            .linuxdo_credit_client_secret
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
        merchant_private_key: cli
            .linuxdo_credit_merchant_private_key
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
        submit_url: cli.linuxdo_credit_submit_url.trim().to_string(),
        notify_url: cli
            .linuxdo_credit_notify_url
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
        return_url: cli
            .linuxdo_credit_return_url
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
        test_price_enabled: cli.linuxdo_credit_test_price_enabled,
    };
    let static_dir = cli.static_dir.or_else(|| {
        let default = PathBuf::from("web/dist");
        if default.exists() {
            Some(default)
        } else {
            None
        }
    });

    server::serve(
        addr,
        proxy_startup,
        static_dir,
        forward_auth,
        admin_auth,
        cli.dev_open_admin,
        cli.usage_base,
        cli.api_key_ip_geo_origin,
        cli.node_id.trim().to_string(),
        linuxdo_oauth,
        linuxdo_credit,
        role,
    )
    .await?;

    Ok(())
}

/// Resolves the startup storage mode from CLI/env inputs.
///
/// `--no-auto-migrate` only inverts the migration step; it never selects PostgreSQL.
fn resolve_storage_plan(cli: &Cli) -> Result<PgStartupPlan, PgConfigError> {
    PgStartupPlan::resolve(cli.database_url.as_deref(), !cli.no_auto_migrate)
}

/// Only the roles that own the control plane open PostgreSQL.
fn role_requires_postgres_gate(role: server::Role) -> bool {
    role.serves_control()
}

/// Connects to PostgreSQL, applies migrations unless disabled, and asserts the baseline
/// schema. A missing database URL is a startup error: PostgreSQL is the only backend.
async fn start_postgres_gate_if_configured(
    cli: &Cli,
) -> Result<Option<PgStore>, Box<dyn std::error::Error>> {
    let PgStartupPlan::Postgres(config) = resolve_storage_plan(cli)?;

    let auto_migrate = config.auto_migrate();
    let database = config.redacted_url();
    let store = PgStore::connect_with(config).await?;
    if auto_migrate {
        let report = PgStore::run_migrations(store.pool()).await?;
        info!(
            component = "startup",
            event = "pg_startup_gate",
            database = %database,
            applied_migrations = report.applied_count(),
            applied_versions = ?report.applied_versions(),
            "postgresql startup gate: migrations applied"
        );
    } else {
        info!(
            component = "startup",
            event = "pg_auto_migrate_disabled",
            database = %database,
            "postgresql startup gate: skipping migrations because --no-auto-migrate was set"
        );
    }
    PgStore::assert_schema_present(store.pool()).await?;
    warn!(
        component = "startup",
        event = "pg_runtime_started",
        database = %database,
        "postgresql runtime started; every storage path serves from this pool"
    );
    Ok(Some(store))
}

async fn handle_cli_command(
    command: &CliCommand,
    cli: &Cli,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        CliCommand::Admin(admin) => match &admin.command {
            AdminSubcommand::Passkey(passkey) => match &passkey.command {
                AdminPasskeySubcommand::ResetUrl(command) => {
                    print_admin_passkey_reset_url(cli, command).await
                }
            },
        },
    }
}

async fn print_admin_passkey_reset_url(
    cli: &Cli,
    command: &AdminPasskeyResetUrlCommand,
) -> Result<(), Box<dyn std::error::Error>> {
    let scope = admin_passkey_scope_for_cli(cli)?;
    let base_url = url::Url::parse(command.base_url.trim())?;
    if base_url.origin().ascii_serialization() != scope.rp_origin
        || base_url.path() != "/"
        || base_url.query().is_some()
        || base_url.fragment().is_some()
    {
        return Err(
            "--base-url origin must exactly match the effective admin passkey RP origin".into(),
        );
    }
    let token = create_admin_passkey_reset_token_for_database(
        &cli.db_path,
        cli.database_url.as_deref(),
        &scope,
        command.ttl_secs,
    )
    .await?;
    let raw_token = token
        .token
        .as_deref()
        .ok_or("admin passkey reset token was not returned")?;
    let encoded = urlencoding::encode(raw_token);
    std::println!("{}/login?adminPasskeyResetToken={encoded}", scope.rp_origin);
    Ok(())
}

fn admin_passkey_scope_for_cli(cli: &Cli) -> Result<AdminPasskeyScope, Box<dyn std::error::Error>> {
    let rp_id = trim_optional(cli.admin_passkey_rp_id.clone())
        .ok_or("admin passkey RP ID is not configured")?;
    let rp_origin = trim_optional(cli.admin_passkey_rp_origin.clone())
        .ok_or("admin passkey RP origin is not configured")?;
    AdminPasskeyScope::new(&cli.node_id, &rp_id, &rp_origin)
        .map_err(|err| format!("invalid admin passkey scope: {err}").into())
}

fn trim_optional(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn effective_forward_auth_enabled(
    explicit_enabled: Option<bool>,
    header_configured: bool,
    admin_value_configured: bool,
) -> bool {
    explicit_enabled.unwrap_or(header_configured && admin_value_configured)
}

fn builtin_admin_requires_startup_secret(
    builtin_enabled: bool,
    password_present: bool,
    password_hash_present: bool,
    persisted_password_available: bool,
) -> bool {
    builtin_enabled && !password_present && !password_hash_present && !persisted_password_available
}

fn admin_password_settings_has_enabled_hash(
    settings: tavily_hikari::AdminPasswordSettingsRecord,
) -> bool {
    settings.disabled_at.is_none()
        && settings
            .password_hash
            .as_deref()
            .map(str::trim)
            .is_some_and(|hash| !hash.is_empty())
}

#[cfg(test)]
mod main_tests {
    use super::{
        Cli, PgConfigError, PgStartupPlan, builtin_admin_requires_startup_secret,
        effective_forward_auth_enabled,
    };
    use clap::{CommandFactory, Parser};

    #[test]
    fn cli_version_uses_the_embedded_product_version() {
        assert_eq!(
            Cli::command().get_version(),
            Some(env!("APP_EFFECTIVE_VERSION"))
        );
    }

    #[test]
    fn startup_plan_without_database_url_is_rejected() {
        let cli = Cli::parse_from(["tavily-hikari"]);
        assert!(super::resolve_storage_plan(&cli).is_err());
    }

    #[test]
    fn only_control_plane_roles_open_the_postgresql_gate() {
        assert!(!super::role_requires_postgres_gate(
            super::server::Role::Core
        ));
        assert!(super::role_requires_postgres_gate(
            super::server::Role::Control
        ));
        assert!(super::role_requires_postgres_gate(super::server::Role::All));
    }

    #[test]
    fn startup_plan_with_database_url_enables_auto_migration() {
        let cli = Cli::parse_from([
            "tavily-hikari",
            "--database-url",
            "postgres://app@db.internal:5432/hikari",
        ]);
        let PgStartupPlan::Postgres(config) =
            super::resolve_storage_plan(&cli).expect("valid database url");
        assert!(config.auto_migrate());
    }

    #[test]
    fn startup_plan_with_no_auto_migrate_only_asserts_the_schema() {
        let cli = Cli::parse_from([
            "tavily-hikari",
            "--database-url",
            "postgres://app@db.internal:5432/hikari",
            "--no-auto-migrate",
        ]);
        assert!(cli.no_auto_migrate);
        let PgStartupPlan::Postgres(config) =
            super::resolve_storage_plan(&cli).expect("valid database url");
        assert!(!config.auto_migrate());
    }

    #[test]
    fn startup_plan_rejects_a_non_postgresql_database_url() {
        let cli = Cli::parse_from([
            "tavily-hikari",
            "--database-url",
            "sqlite:///var/lib/hikari.db",
        ]);
        let err = super::resolve_storage_plan(&cli).expect_err("sqlite url must be rejected");
        assert_eq!(
            err,
            PgConfigError::UnsupportedScheme {
                scheme: "sqlite".to_owned()
            }
        );
        assert!(err.to_string().contains("postgres://"));
    }

    #[test]
    fn forward_auth_stays_compatible_when_legacy_headers_are_configured() {
        assert!(effective_forward_auth_enabled(None, true, true));
        assert!(effective_forward_auth_enabled(Some(true), false, false));
        assert!(!effective_forward_auth_enabled(None, true, false));
        assert!(!effective_forward_auth_enabled(None, false, true));
        assert!(!effective_forward_auth_enabled(Some(false), true, true));
    }

    #[test]
    fn builtin_admin_startup_secret_can_come_from_persisted_settings() {
        assert!(builtin_admin_requires_startup_secret(
            true, false, false, false
        ));
        assert!(!builtin_admin_requires_startup_secret(
            true, true, false, false
        ));
        assert!(!builtin_admin_requires_startup_secret(
            true, false, true, false
        ));
        assert!(!builtin_admin_requires_startup_secret(
            true, false, false, true
        ));
        assert!(!builtin_admin_requires_startup_secret(
            false, false, false, false
        ));
    }

    #[test]
    fn builtin_admin_startup_secret_requires_enabled_persisted_password_hash() {
        assert!(super::admin_password_settings_has_enabled_hash(
            tavily_hikari::AdminPasswordSettingsRecord {
                password_hash: Some(" stored-hash ".to_string()),
                disabled_at: None,
                updated_at: 123,
                login_totp_required: false,
            }
        ));
        assert!(!super::admin_password_settings_has_enabled_hash(
            tavily_hikari::AdminPasswordSettingsRecord {
                password_hash: None,
                disabled_at: None,
                updated_at: 123,
                login_totp_required: true,
            }
        ));
        assert!(!super::admin_password_settings_has_enabled_hash(
            tavily_hikari::AdminPasswordSettingsRecord {
                password_hash: Some("stored-hash".to_string()),
                disabled_at: Some(456),
                updated_at: 123,
                login_totp_required: false,
            }
        ));
    }
}

fn parse_header_name(
    value: Option<String>,
    field: &str,
) -> Result<Option<axum::http::HeaderName>, Box<dyn std::error::Error>> {
    let Some(raw) = value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };

    match raw.parse::<axum::http::HeaderName>() {
        Ok(parsed) => Ok(Some(parsed)),
        Err(err) => Err(format!("invalid header name for {field}: {err}").into()),
    }
}

fn parse_hhmm(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim();
    let mut parts = trimmed.split(':');
    let hour = parts.next()?;
    let minute = parts.next()?;
    if parts.next().is_some() || hour.len() != 2 || minute.len() != 2 {
        return None;
    }
    let hour = hour.parse::<u32>().ok()?;
    let minute = minute.parse::<u32>().ok()?;
    (hour <= 23 && minute <= 59).then_some((hour, minute))
}

fn parse_linuxdo_refresh_token_crypt_key(
    value: Option<String>,
) -> Result<Option<[u8; 32]>, String> {
    fn decode_32_bytes(raw: &str) -> Option<[u8; 32]> {
        use base64::Engine as _;
        use base64::engine::general_purpose::{
            STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD,
        };

        for engine in [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD] {
            if let Ok(decoded) = engine.decode(raw)
                && decoded.len() == 32
            {
                let mut key = [0u8; 32];
                key.copy_from_slice(&decoded);
                return Some(key);
            }
        }
        None
    }

    let Some(raw) = value
        .map(|it| it.trim().to_owned())
        .filter(|it| !it.is_empty())
    else {
        return Ok(None);
    };

    if raw.len() == 32 {
        let mut key = [0u8; 32];
        key.copy_from_slice(raw.as_bytes());
        return Ok(Some(key));
    }

    decode_32_bytes(&raw).map(Some).ok_or_else(|| {
        "LINUXDO_OAUTH_REFRESH_TOKEN_CRYPT_KEY must be 32 raw bytes or decode to 32 bytes from base64/base64url".to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hhmm_accepts_strict_two_digit_format() {
        assert_eq!(parse_hhmm("06:20"), Some((6, 20)));
        assert_eq!(parse_hhmm("23:59"), Some((23, 59)));
        assert_eq!(parse_hhmm("6:20"), None);
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("06:60"), None);
    }

    #[test]
    fn parse_linuxdo_refresh_token_crypt_key_accepts_raw_and_base64_inputs() {
        use base64::Engine as _;

        let raw = "0123456789abcdef0123456789abcdef".to_string();
        let parsed = parse_linuxdo_refresh_token_crypt_key(Some(raw.clone()))
            .expect("parse raw key")
            .expect("raw key");
        assert_eq!(parsed, *b"0123456789abcdef0123456789abcdef");

        let base64_key = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
        let parsed = parse_linuxdo_refresh_token_crypt_key(Some(base64_key))
            .expect("parse base64 key")
            .expect("decoded base64 key");
        assert_eq!(parsed, *b"0123456789abcdef0123456789abcdef");

        let url_safe_key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw.as_bytes());
        let parsed = parse_linuxdo_refresh_token_crypt_key(Some(url_safe_key))
            .expect("parse base64url key")
            .expect("decoded base64url key");
        assert_eq!(parsed, *b"0123456789abcdef0123456789abcdef");
    }

    #[test]
    fn parse_linuxdo_refresh_token_crypt_key_rejects_invalid_lengths() {
        let err = parse_linuxdo_refresh_token_crypt_key(Some("short-key".to_string()))
            .expect_err("invalid key should be rejected");
        assert!(err.contains("decode to 32 bytes"));
    }
}
