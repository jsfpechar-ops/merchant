//! Valkey (Redis-protocol) implementation of [`CounterStore`].
//!
//! Each command runs under its own `tokio::time::timeout`, and a timeout or connection failure is
//! reported as a [`StoreError`] so the HTTP layer can answer `503` and let the SDK fall back to
//! its static setup. Errors are reduced to a fixed label, because the driver's messages may echo
//! the connection URL and its credentials.

use crate::caps::{ConsumeLimit, ConsumeOutcome, CounterStore, StoreError};
use crate::config::VALKEY_CONNECT_TIMEOUT;
use async_trait::async_trait;
use redis::aio::ConnectionManager;
use redis::{RedisError, RedisResult, Script};
use std::future::Future;
use std::time::Duration;

/// Returns the 1-based index of the first limit already at its cap, or `0` after incrementing
/// every counter. Keys and limits are passed as KEYS and ARGV so the script is reused by hash.
const CONSUME_SCRIPT: &str = r#"
local n = #KEYS
for i = 1, n do
  local current = tonumber(redis.call('GET', KEYS[i]) or '0')
  if current >= tonumber(ARGV[i]) then
    return i
  end
end
for i = 1, n do
  local count = redis.call('INCR', KEYS[i])
  if count == 1 then
    redis.call('EXPIRE', KEYS[i], ARGV[n + i])
  end
end
return 0
"#;

#[derive(Clone)]
pub struct ValkeyStore {
    connection: ConnectionManager,
    timeout: Duration,
    consume_script: Script,
}

impl ValkeyStore {
    pub async fn connect(url: &str, timeout: Duration) -> Result<Self, StoreError> {
        let client =
            redis::Client::open(url).map_err(|_| StoreError::Unavailable("invalid Valkey URL"))?;
        let connection =
            tokio::time::timeout(VALKEY_CONNECT_TIMEOUT, ConnectionManager::new(client))
                .await
                .map_err(|_| StoreError::Timeout)?
                .map_err(|err| StoreError::Unavailable(error_label(&err)))?;
        Ok(Self {
            connection,
            timeout,
            consume_script: Script::new(CONSUME_SCRIPT),
        })
    }

    async fn run<T>(&self, command: impl Future<Output = RedisResult<T>>) -> Result<T, StoreError> {
        match tokio::time::timeout(self.timeout, command).await {
            Err(_) => Err(StoreError::Timeout),
            Ok(Err(err)) => Err(StoreError::Unavailable(error_label(&err))),
            Ok(Ok(value)) => Ok(value),
        }
    }
}

fn error_label(err: &RedisError) -> &'static str {
    if err.is_connection_dropped() || err.is_connection_refusal() {
        "connection"
    } else if err.is_timeout() {
        "timeout"
    } else {
        "command"
    }
}

#[async_trait]
impl CounterStore for ValkeyStore {
    async fn ping(&self) -> Result<(), StoreError> {
        let mut conn = self.connection.clone();
        self.run(async move {
            redis::cmd("PING")
                .query_async::<String>(&mut conn)
                .await
                .map(|_| ())
        })
        .await
    }

    async fn get_minor(&self, key: &str) -> Result<i64, StoreError> {
        let mut conn = self.connection.clone();
        let key = key.to_owned();
        let value = self
            .run(async move {
                redis::cmd("GET")
                    .arg(&key)
                    .query_async::<Option<i64>>(&mut conn)
                    .await
            })
            .await?;
        Ok(value.unwrap_or(0))
    }

    async fn add_minor(&self, key: &str, delta_minor: i64) -> Result<i64, StoreError> {
        let mut conn = self.connection.clone();
        let key = key.to_owned();
        self.run(async move {
            redis::cmd("INCRBY")
                .arg(&key)
                .arg(delta_minor)
                .query_async::<i64>(&mut conn)
                .await
        })
        .await
    }

    async fn consume(&self, limits: &[ConsumeLimit]) -> Result<ConsumeOutcome, StoreError> {
        if limits.is_empty() {
            return Ok(ConsumeOutcome::Allowed);
        }
        let mut invocation = self.consume_script.prepare_invoke();
        for limit in limits {
            invocation.key(limit.key.as_str());
        }
        for limit in limits {
            invocation.arg(limit.limit);
        }
        for limit in limits {
            invocation.arg(limit.ttl_secs);
        }
        let mut conn = self.connection.clone();
        let rejected_index: i64 = self
            .run(async move { invocation.invoke_async(&mut conn).await })
            .await?;
        Ok(if rejected_index == 0 {
            ConsumeOutcome::Allowed
        } else {
            ConsumeOutcome::Capped
        })
    }
}
