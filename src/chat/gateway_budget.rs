//! The session-start budget the chat service reports before a connection opens.
//!
//! The service answers the bot-gateway request with how many identifies are
//! left in the current window and when the window resets. That answer is asked
//! for once, before the library starts the connection, because a connection
//! that cannot identify is worse than one that never opened: sessions left
//! running unattended would have nobody watching them.
//!
//! The budget is not on the library's Ready event, so it cannot be read there.
//! A failed read is a warning and nothing more. The service may be briefly
//! unavailable, and treating an unknown budget as an empty one would stop the
//! daemon on a mere outage.

use std::future::Future;
use std::sync::Arc;

use serenity::model::gateway::BotGateway;

use crate::log::{LogValue, Logger, fields};

/// One gateway answer, reduced to the session-start budget it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// How many session starts are left in the current window.
    pub remaining: u64,
    /// How long until the window resets, in milliseconds.
    pub reset_after: u64,
    /// How many session starts a full window allows.
    pub total: u64,
    /// How many identifies the service accepts per five seconds.
    pub max_concurrency: u64,
}

impl From<&BotGateway> for Budget {
    fn from(gateway: &BotGateway) -> Self {
        let limit = &gateway.session_start_limit;
        Self {
            remaining: limit.remaining,
            reset_after: limit.reset_after,
            total: limit.total,
            max_concurrency: limit.max_concurrency,
        }
    }
}

/// Asks the chat service for the bot gateway, or says why it could not.
///
/// Injected so a test supplies a fixed answer without a network. The daemon
/// hands over an `Arc<serenity::http::Http>`, which is the connection's own
/// client.
pub trait GatewayFetch: Send + Sync + 'static {
    /// Performs the request and returns the gateway answer.
    fn fetch(&self) -> impl Future<Output = Result<BotGateway, serenity::Error>> + Send;
}

/// A fetch over the connection's HTTP client.
pub struct HttpGatewayFetch(pub Arc<serenity::http::Http>);

impl GatewayFetch for HttpGatewayFetch {
    async fn fetch(&self) -> Result<BotGateway, serenity::Error> {
        self.0.get_bot_gateway().await
    }
}

/// Reads the budget once and logs it, or warns when the read failed.
///
/// Returns the budget when the service answered, so a caller can decide what
/// to do with it. A failed read returns nothing and carries on: an unknown
/// budget is not an empty one. `total` and `max_concurrency` are part of the
/// answer but only `remaining` and `reset_after` are logged, since those are
/// the two a restart decision reads.
pub async fn check(fetch: &impl GatewayFetch, log: &Logger) -> Option<Budget> {
    match fetch.fetch().await {
        Ok(gateway) => {
            let budget = Budget::from(&gateway);
            log.info(
                "the chat gateway reported its session start budget",
                &fields([
                    ("remaining", LogValue::from(budget.remaining)),
                    ("resetAfterMs", LogValue::from(budget.reset_after)),
                ]),
            );
            Some(budget)
        }
        Err(error) => {
            log.warn(
                "the chat gateway did not report its session start budget; carrying on",
                &fields([("detail", LogValue::from(error.to_string()))]),
            );
            None
        }
    }
}

#[cfg(test)]
mod tests;
