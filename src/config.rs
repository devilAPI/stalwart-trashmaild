use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::env;
use std::net::SocketAddr;
use std::path::Path;

const DEFAULT_RESERVED_PREFIXES: &[&str] = &[
    "abuse", "admin", "administrator", "hostmaster", "noreply", "no-reply", "postmaster",
    "root", "security", "webmaster",
];

#[derive(Debug, Clone)]
pub struct TtlConfig {
    pub min_minutes: i64,
    pub max_minutes: i64,
    pub step_minutes: i64,
    pub default_minutes: i64,
    pub allow_custom: bool,
}

#[derive(Debug, Clone)]
pub struct PrefixConfig {
    pub allow_custom: bool,
    pub min_length: usize,
    pub max_length: usize,
    pub reserved: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub bind_addr: SocketAddr,
    pub database_url: String,
    pub domains: Vec<String>,
    pub default_domain: String,
    pub ttl: TtlConfig,
    pub prefix: PrefixConfig,

    pub stalwart_url: String,
    pub stalwart_host_header: Option<String>,
    pub stalwart_tls_insecure: bool,
    pub stalwart_user: String,
    pub stalwart_password: String,

    pub max_active_addresses: i64,
    pub cleanup_interval_secs: u64,
    pub cleanup_batch_size: i64,
    pub cleanup_retry_base_secs: u64,
    pub cleanup_retry_max_secs: u64,
    pub cleanup_purge_timeout_secs: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FileConfig {
    bind: Option<String>,
    database_url: Option<String>,
    domains: Option<Vec<String>>,
    default_domain: Option<String>,
    ttl: FileTtl,
    prefix: FilePrefix,
    stalwart: FileStalwart,
    limits: FileLimits,
    cleanup: FileCleanup,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FileTtl {
    min_minutes: Option<i64>,
    max_minutes: Option<i64>,
    step_minutes: Option<i64>,
    default_minutes: Option<i64>,
    allow_custom: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FilePrefix {
    allow_custom: Option<bool>,
    min_length: Option<usize>,
    max_length: Option<usize>,
    reserved: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FileStalwart {
    url: Option<String>,
    host_header: Option<String>,
    tls_insecure: Option<bool>,
    user: Option<String>,
    password: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FileLimits {
    max_active_addresses: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FileCleanup {
    interval_secs: Option<u64>,
    batch_size: Option<i64>,
    retry_base_secs: Option<u64>,
    retry_max_secs: Option<u64>,
    purge_timeout_secs: Option<u64>,
}

fn env_opt(key: &str) -> Option<String> {
    env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn parse_bool(raw: &str, key: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => bail!("{key}: expected a boolean (true/false)"),
    }
}

fn env_bool(key: &str) -> Result<Option<bool>> {
    match env_opt(key) {
        Some(v) => Ok(Some(parse_bool(&v, key)?)),
        None => Ok(None),
    }
}

fn env_parse<T: std::str::FromStr>(key: &str) -> Result<Option<T>>
where
    T::Err: std::fmt::Display,
{
    match env_opt(key) {
        Some(v) => v.parse::<T>().map(Some).map_err(|e| anyhow::anyhow!("{key}: invalid value ({e})")),
        None => Ok(None),
    }
}

/// Reads `--config <path>` or `--config=<path>` from the process arguments.
fn cli_config_path() -> Option<String> {
    let args: Vec<String> = env::args().collect();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--config" {
            return args.get(i + 1).cloned();
        }
        if let Some(rest) = args[i].strip_prefix("--config=") {
            return Some(rest.to_string());
        }
        i += 1;
    }
    None
}

impl Config {
    /// Load configuration from a TOML file (optional) plus environment overrides.
    ///
    /// Precedence: CLI `--config` > `$TRASHMAIL_CONFIG` > `/etc/stalwart-trashmaild/config.toml`
    /// (if it exists) > environment-only mode. Explicit environment variables override values
    /// from the TOML file, which keeps existing env-based deployments and systemd `Environment=`
    /// overrides working.
    pub fn load() -> Result<Self> {
        let _ = dotenvy::dotenv();

        let path = cli_config_path()
            .or_else(|| env_opt("TRASHMAIL_CONFIG"))
            .or_else(|| {
                let default = "/etc/stalwart-trashmaild/config.toml";
                if Path::new(default).exists() {
                    Some(default.to_string())
                } else {
                    None
                }
            });
        let file: FileConfig = match path {
            Some(p) => {
                let text = std::fs::read_to_string(&p).with_context(|| format!("reading config file {p}"))?;
                toml::from_str(&text).with_context(|| format!("parsing config file {p}"))?
            }
            None => FileConfig::default(),
        };

        // --- network bind ---
        let bind_raw = env_opt("BIND_ADDR")
            .or(file.bind)
            .unwrap_or_else(|| "127.0.0.1:8080".to_string());
        let bind_addr: SocketAddr = bind_raw
            .parse()
            .with_context(|| format!("invalid bind address '{bind_raw}'"))?;

        // --- domains ---
        let env_domains = env_opt("MAIL_DOMAINS").or_else(|| env_opt("MAIL_DOMAIN"));
        let raw_domains: Vec<String> = match env_domains {
            Some(list) => list.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
            None => file.domains.unwrap_or_default(),
        };
        let mut domains = Vec::new();
        for raw in raw_domains {
            let d = raw.trim().trim_end_matches('.').to_ascii_lowercase();
            if d.is_empty() || !d.contains('.') || d.contains('@') || d.contains(char::is_whitespace) {
                bail!("invalid mail domain '{raw}'");
            }
            if !domains.contains(&d) {
                domains.push(d);
            }
        }
        if domains.is_empty() {
            bail!("no mail domains configured: set `domains = [\"trashmail.example.com\"]` in the config file or set MAIL_DOMAIN/MAIL_DOMAINS");
        }
        let default_domain = env_opt("DEFAULT_DOMAIN")
            .or(file.default_domain)
            .unwrap_or_else(|| domains[0].clone())
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if !domains.contains(&default_domain) {
            bail!("default_domain '{default_domain}' must be one of the configured domains");
        }

        // --- TTL ---
        let min_minutes = env_parse::<i64>("MIN_TTL_MINUTES")?.or(file.ttl.min_minutes).unwrap_or(5);
        let max_minutes = env_parse::<i64>("MAX_TTL_MINUTES")?.or(file.ttl.max_minutes).unwrap_or(60);
        let step_minutes = env_parse::<i64>("TTL_STEP_MINUTES")?.or(file.ttl.step_minutes).unwrap_or(5);
        let allow_custom = env_bool("ALLOW_CUSTOM_TTL")?.or(file.ttl.allow_custom).unwrap_or(true);
        if min_minutes < 1 || max_minutes > 10080 {
            bail!("TTL range must be within 1..=10080 minutes (7 days)");
        }
        if min_minutes > max_minutes {
            bail!("min TTL must not exceed max TTL");
        }
        if step_minutes < 1 {
            bail!("TTL step must be at least 1 minute");
        }
        let ttl = TtlConfig { min_minutes, max_minutes, step_minutes, default_minutes: 0, allow_custom };
        let default_minutes = env_parse::<i64>("DEFAULT_TTL_MINUTES")?
            .or(file.ttl.default_minutes)
            .unwrap_or_else(|| {
                ttl.options().into_iter().find(|m| *m >= 10).unwrap_or(min_minutes)
            });
        if !(min_minutes..=max_minutes).contains(&default_minutes) {
            bail!("default TTL must be within min..=max");
        }
        let mut ttl = ttl;
        ttl.default_minutes = default_minutes;
        if !ttl.allow_custom && !ttl.discrete_values().contains(&ttl.default_minutes) {
            bail!("default TTL must be one of the configured dropdown steps when allow_custom = false");
        }

        // --- prefixes ---
        let prefix_min = env_parse::<usize>("PREFIX_MIN_LENGTH")?.or(file.prefix.min_length).unwrap_or(3);
        let prefix_max = env_parse::<usize>("PREFIX_MAX_LENGTH")?.or(file.prefix.max_length).unwrap_or(24);
        if prefix_min < 1 || prefix_max > 64 || prefix_min > prefix_max {
            bail!("prefix length must satisfy 1 <= min_length <= max_length <= 64");
        }
        let reserved = match (env_opt("PREFIX_RESERVED"), file.prefix.reserved) {
            (Some(list), _) => list
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            (None, Some(list)) => list.into_iter().map(|s| s.trim().to_ascii_lowercase()).collect(),
            (None, None) => DEFAULT_RESERVED_PREFIXES.iter().map(|s| s.to_string()).collect(),
        };
        let prefix = PrefixConfig {
            allow_custom: env_bool("ALLOW_CUSTOM_PREFIX")?.or(file.prefix.allow_custom).unwrap_or(true),
            min_length: prefix_min,
            max_length: prefix_max,
            reserved,
        };

        // --- Stalwart connection ---
        let stalwart_url = env_opt("STALWART_URL")
            .or(file.stalwart.url)
            .ok_or_else(|| anyhow::anyhow!("missing Stalwart URL (config `[stalwart].url` or STALWART_URL)"))?
            .trim_end_matches('/')
            .to_string();
        let stalwart_host_header = env_opt("STALWART_HOST_HEADER")
            .or(file.stalwart.host_header)
            .filter(|v| !v.is_empty());
        let stalwart_tls_insecure = env_bool("STALWART_TLS_INSECURE")?
            .or(file.stalwart.tls_insecure)
            .unwrap_or(false);
        let stalwart_user = env_opt("STALWART_USER")
            .or(file.stalwart.user)
            .ok_or_else(|| anyhow::anyhow!("missing Stalwart service user (STALWART_USER or [stalwart].user)"))?;
        let stalwart_password = env_opt("STALWART_PASSWORD")
            .or(file.stalwart.password)
            .ok_or_else(|| anyhow::anyhow!("missing Stalwart service password (STALWART_PASSWORD or [stalwart].password)"))?;

        let database_url = env_opt("DATABASE_URL")
            .or(file.database_url)
            .ok_or_else(|| anyhow::anyhow!("missing DATABASE_URL (or `database_url` in config.toml)"))?;

        let max_active_addresses = env_parse::<i64>("MAX_ACTIVE_ADDRESSES")?
            .or(file.limits.max_active_addresses)
            .unwrap_or(5000);
        if max_active_addresses < 1 {
            bail!("max_active_addresses must be at least 1");
        }
        let cleanup_interval_secs = env_parse::<u64>("CLEANUP_INTERVAL_SECS")?
            .or(file.cleanup.interval_secs)
            .unwrap_or(60);
        let cleanup_batch_size = env_parse::<i64>("CLEANUP_BATCH_SIZE")?.or(file.cleanup.batch_size).unwrap_or(50);
        let cleanup_retry_base_secs = env_parse::<u64>("CLEANUP_RETRY_BASE_SECS")?.or(file.cleanup.retry_base_secs).unwrap_or(5);
        let cleanup_retry_max_secs = env_parse::<u64>("CLEANUP_RETRY_MAX_SECS")?.or(file.cleanup.retry_max_secs).unwrap_or(300);
        let cleanup_purge_timeout_secs = env_parse::<u64>("CLEANUP_PURGE_TIMEOUT_SECS")?.or(file.cleanup.purge_timeout_secs).unwrap_or(60);
        if cleanup_interval_secs == 0 {
            bail!("cleanup interval must be at least 1 second");
        }
        if !(1..=500).contains(&cleanup_batch_size) {
            bail!("cleanup batch size must be within 1..=500");
        }
        if cleanup_retry_base_secs == 0 || cleanup_retry_max_secs < cleanup_retry_base_secs {
            bail!("invalid cleanup retry configuration");
        }
        if cleanup_purge_timeout_secs == 0 {
            bail!("cleanup purge timeout must be at least 1 second");
        }

        Ok(Self {
            bind_addr,
            database_url,
            domains,
            default_domain,
            ttl,
            prefix,
            stalwart_url,
            stalwart_host_header,
            stalwart_tls_insecure,
            stalwart_user,
            stalwart_password,
            max_active_addresses,
            cleanup_interval_secs,
            cleanup_batch_size,
            cleanup_retry_base_secs,
            cleanup_retry_max_secs,
            cleanup_purge_timeout_secs,
        })
    }

    /// Backoff before retry number `attempt` (1-based): base * 2^(attempt-1), capped.
    pub fn retry_backoff_secs(&self, attempt: u32) -> u64 {
        retry_backoff_secs(
            self.cleanup_retry_base_secs,
            self.cleanup_retry_max_secs,
            attempt,
        )
    }

    /// Normalize and validate a user-chosen local part (prefix).
    pub fn validate_prefix(&self, raw: &str) -> std::result::Result<String, String> {
        let p = raw.trim().to_ascii_lowercase();
        if p.len() < self.prefix.min_length || p.len() > self.prefix.max_length {
            return Err(format!(
                "prefix must be between {} and {} characters long",
                self.prefix.min_length, self.prefix.max_length
            ));
        }
        if !p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_')) {
            return Err("prefix may only contain letters, digits, dots, hyphens and underscores".to_string());
        }
        let bytes = p.as_bytes();
        let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        if !alnum(bytes[0]) || !alnum(bytes[bytes.len() - 1]) {
            return Err("prefix must start and end with a letter or digit".to_string());
        }
        if p.contains("..") {
            return Err("prefix must not contain consecutive dots".to_string());
        }
        if self.prefix.reserved.iter().any(|r| r == &p) {
            return Err("this prefix is reserved, please choose another one".to_string());
        }
        Ok(p)
    }
}

impl TtlConfig {
    /// Values shown in the dropdown: min, min+step, ... and always max as the last entry.
    pub fn options(&self) -> Vec<i64> {
        let mut values = Vec::new();
        let mut v = self.min_minutes;
        while v <= self.max_minutes {
            values.push(v);
            match v.checked_add(self.step_minutes) {
                Some(next) if next > v => v = next,
                _ => break,
            }
        }
        if values.last().copied() != Some(self.max_minutes) {
            values.push(self.max_minutes);
        }
        values
    }

    /// Values accepted when `allow_custom = false`.
    pub fn discrete_values(&self) -> Vec<i64> {
        self.options()
    }

    /// Validate a requested TTL and return a user-facing error message on failure.
    pub fn validate(&self, ttl_minutes: i64) -> std::result::Result<(), String> {
        if ttl_minutes < self.min_minutes || ttl_minutes > self.max_minutes {
            return Err(format!(
                "ttl_minutes must be between {} and {}",
                self.min_minutes, self.max_minutes
            ));
        }
        if !self.allow_custom && !self.discrete_values().contains(&ttl_minutes) {
            return Err(format!(
                "ttl_minutes must be one of the configured values: {}",
                self.discrete_values()
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        Ok(())
    }
}

pub fn retry_backoff_secs(base: u64, max: u64, attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(20);
    base.saturating_mul(1u64 << shift).min(max)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ttl(min: i64, max: i64, step: i64, allow_custom: bool) -> TtlConfig {
        TtlConfig { min_minutes: min, max_minutes: max, step_minutes: step, default_minutes: min, allow_custom }
    }

    #[test]
    fn backoff_doubles_and_is_capped() {
        assert_eq!(retry_backoff_secs(5, 300, 1), 5);
        assert_eq!(retry_backoff_secs(5, 300, 2), 10);
        assert_eq!(retry_backoff_secs(5, 300, 5), 80);
        assert_eq!(retry_backoff_secs(5, 300, 6), 160);
        assert_eq!(retry_backoff_secs(5, 300, 7), 300);
        assert_eq!(retry_backoff_secs(5, 300, 0), 5);
        assert_eq!(retry_backoff_secs(5, 300, 100), 300);
    }

    #[test]
    fn ttl_dropdown_options_include_max() {
        assert_eq!(ttl(5, 15, 5, true).options(), vec![5, 10, 15]);
        assert_eq!(ttl(5, 60, 10, true).options(), vec![5, 15, 25, 35, 45, 55, 60]);
        assert_eq!(ttl(10, 10, 5, true).options(), vec![10]);
    }

    #[test]
    fn ttl_validation_respects_custom_switch() {
        let discrete = ttl(5, 15, 5, false);
        assert!(discrete.validate(5).is_ok());
        assert!(discrete.validate(10).is_ok());
        assert!(discrete.validate(12).is_err());
        assert!(discrete.validate(4).is_err());
        let custom = ttl(5, 15, 5, true);
        assert!(custom.validate(12).is_ok());
        assert!(custom.validate(16).is_err());
    }

    fn prefix_cfg() -> PrefixConfig {
        PrefixConfig {
            allow_custom: true,
            min_length: 3,
            max_length: 16,
            reserved: vec!["admin".into(), "postmaster".into()],
        }
    }

    fn config_with_prefix(prefix: PrefixConfig) -> Config {
        Config {
            bind_addr: "127.0.0.1:8080".parse().unwrap(),
            database_url: "mysql://user:pass@localhost/db".into(),
            domains: vec!["trashmail.example.com".into()],
            default_domain: "trashmail.example.com".into(),
            ttl: ttl(5, 15, 5, true),
            prefix,
            stalwart_url: "https://mail.example.com".into(),
            stalwart_host_header: None,
            stalwart_tls_insecure: false,
            stalwart_user: "service@example.com".into(),
            stalwart_password: String::new(),
            max_active_addresses: 100,
            cleanup_interval_secs: 60,
            cleanup_batch_size: 50,
            cleanup_retry_base_secs: 5,
            cleanup_retry_max_secs: 300,
            cleanup_purge_timeout_secs: 60,
        }
    }

    #[test]
    fn prefix_validation_rules() {
        let cfg = config_with_prefix(prefix_cfg());
        assert_eq!(cfg.validate_prefix("  My-Tag.1 ").unwrap(), "my-tag.1");
        assert!(cfg.validate_prefix("ab").is_err());
        assert!(cfg.validate_prefix("admin").is_err());
        assert!(cfg.validate_prefix("-abc").is_err());
        assert!(cfg.validate_prefix("abc-").is_err());
        assert!(cfg.validate_prefix("a..b").is_err());
        assert!(cfg.validate_prefix("bad space").is_err());
        assert!(cfg.validate_prefix("bad!char").is_err());
    }
}
