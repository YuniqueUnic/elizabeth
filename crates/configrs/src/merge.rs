//! Field-wise merges for callers combining two already-deserialized configurations.
//! The server layers files, environment variables and CLI flags before startup.
use ::merge::Merge;

use crate::Config;
use crate::configs::*;

fn replace<T>(left: &mut T, right: T) {
    *left = right;
}

fn replace_nonempty(left: &mut String, right: String) {
    if !right.is_empty() {
        *left = right;
    }
}

// Destructure without `..` so that adding a field requires choosing its merge behavior.
macro_rules! impl_config_merge {
    ($($config:ident { $($strategy:path => [$($field:ident),+]),+ $(,)? })+) => {
        $(impl Merge for $config {
            fn merge(&mut self, other: Self) {
                let Self { $($($field,)+)+ } = other;
                $($($strategy(&mut self.$field, $field);)+)+
            }
        })+
    };
}

impl_config_merge! {
    Config { Merge::merge => [app] }
    AppConfig {
        Merge::merge => [server, logging, database, storage, jwt, room, upload, gc, middleware],
    }
    ServerConfig {
        replace_nonempty => [addr],
        replace => [port],
    }
    LoggingConfig { replace_nonempty => [level] }
    DatabaseConfig {
        replace_nonempty => [url, journal_mode],
        replace => [max_connections, min_connections],
    }
    JwtConfig {
        replace_nonempty => [secret],
        replace => [
            ttl_seconds, leeway_seconds, refresh_ttl_seconds, cleanup_interval_seconds,
            enable_refresh_token_rotation
        ],
    }
    S3StorageConfig {
        replace_nonempty => [endpoint, bucket, access_key_id, secret_access_key],
        replace => [region],
    }
    StorageConfig {
        replace_nonempty => [root],
        replace => [backend, s3, transfer, presign_base_url, presign_ttl_seconds, global_dedup],
    }
    RoomConfig {
        Merge::merge => [defaults, expiry],
        replace => [share_disabled_lock_duration],
    }
    DefaultRoomConfig { replace => [password, max_times_entered, max_size, role] }
    RoomExpiryConfig { replace => [allowed_ages, default_age] }
    UploadConfig { replace => [reservation_ttl_seconds] }
    GcConfig { replace => [interval_seconds, batch_limit] }
    MiddlewareConfig {
        Merge::merge => [tracing, request_id, compression, cors, security, rate_limit],
    }
    TracingConfig { replace => [enabled, level, include_headers, include_body] }
    RequestIdConfig {
        replace => [enabled, generate_if_missing],
        replace_nonempty => [header_name],
    }
    CompressionConfig { replace => [enabled, min_content_length] }
    CorsConfig {
        replace => [
            enabled, allowed_origins, allowed_methods, allowed_headers, allow_credentials,
            max_age, expose_headers
        ],
    }
    SecurityConfig {
        replace => [enabled, content_type_options, disallow_search_indexing],
        replace_nonempty => [
            frame_options, xss_protection, strict_transport_security, referrer_policy
        ],
    }
    RateLimitConfig { replace => [enabled, per_second, burst_size, cleanup_interval_seconds] }
}
