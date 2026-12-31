//! Live market data from IBKR: `quote`, `stream`, and `serve`, which holds one connection for
//! every other process to share.
//!
//! Nothing here touches the archive. Live prints and IB's historical ticks are close but not
//! identical, so the archive stays what `download` wrote.

mod commands;
mod hub;
mod ipc;
mod serve;
mod symbol;

use std::time::Duration;

use anyhow::Result;

#[cfg(feature = "mcp")]
pub(crate) use commands::ConnectionArgs;
pub(crate) use commands::{QuoteArgs, StreamArgs};
pub use hub::{Batch, Data, Event, Feed, FeedInfo, Quote};
pub(crate) use serve::ServeArgs;
pub use symbol::LiveSymbol;

use crate::config::IbkrConfig;
use hub::Hub;
use serve::Remote;

/// Where live data comes from: a running `mdfwob serve`, or a connection of our own.
pub enum Source {
    Direct(Hub),
    Remote(Remote),
}

impl Source {
    /// Prefers a running `serve`, so that readers share its market-data lines.
    pub fn open(config: &IbkrConfig) -> Result<Self> {
        if let Some(shared) = Self::shared(config) {
            return Ok(shared);
        }
        let address = format!("{}:{}", config.host, config.port);
        // Reading needs no particular client id, so take one nothing else is likely to hold.
        Hub::connect(&address, random_client_id()).map(Self::Direct)
    }

    /// A running `serve`, if there is one.
    pub fn shared(config: &IbkrConfig) -> Option<Self> {
        Remote::find(config).map(Self::Remote)
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_))
    }

    /// Whether it can still answer.
    pub fn is_alive(&self) -> bool {
        match self {
            // It reconnects by itself.
            Self::Direct(_) => true,
            Self::Remote(remote) => remote.is_alive(),
        }
    }

    pub fn quote(&self, symbols: &[LiveSymbol]) -> Result<Vec<Quote>> {
        match self {
            Self::Direct(hub) => Ok(hub.quote(symbols)),
            Self::Remote(remote) => remote.quote(symbols),
        }
    }

    pub fn subscribe(&self, symbol: &LiveSymbol, feed: Feed) -> Result<()> {
        match self {
            Self::Direct(hub) => hub.subscribe(symbol, feed),
            Self::Remote(remote) => remote.subscribe(symbol, feed),
        }
    }

    pub fn unsubscribe(&self, symbol: &LiveSymbol, feed: Feed) -> Result<bool> {
        match self {
            Self::Direct(hub) => Ok(hub.unsubscribe(&symbol.to_string(), feed)),
            Self::Remote(remote) => remote.unsubscribe(symbol, feed),
        }
    }

    pub fn feeds(&self) -> Result<Vec<FeedInfo>> {
        match self {
            Self::Direct(hub) => Ok(hub.feeds()),
            Self::Remote(remote) => remote.feeds(),
        }
    }

    pub fn read(
        &self,
        after: Option<u64>,
        symbols: &[String],
        limit: usize,
        wait: Duration,
    ) -> Result<Batch> {
        match self {
            Self::Direct(hub) => Ok(hub.read(after, symbols, limit, wait)),
            Self::Remote(remote) => remote.read(after, symbols, limit, wait),
        }
    }
}

/// 1000-9999: clear of the ids that are configured, and of the low ones other tools use.
fn random_client_id() -> i32 {
    use std::hash::{BuildHasher, Hasher};
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    1000 + i32::try_from(random % 9000).unwrap_or(0)
}
