//! The live tools' connection to IB, opened on the first call that needs it.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

use crate::config::IbkrConfig;
use crate::live::{Batch, Feed, FeedInfo, LiveSymbol, Quote, Source};
use crate::mcp::dto::optional_integer_schema;

const DEFAULT_EVENTS: usize = 200;
const MAX_EVENTS: usize = 2_000;
/// Below the time MCP clients usually give a tool call.
const MAX_WAIT: Duration = Duration::from_secs(50);

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct QuoteParams {
    /// Symbols: `AAPL`, `EUR.USD` (forex), `ES.202703` (future), `AAPL270115C00200000` (option).
    pub symbols: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct FeedParams {
    /// Symbols, spelled as for `mdfwob_quote`.
    pub symbols: Vec<String>,
    /// `trades`, `quotes` or `bars` (5 seconds). Forex has only `quotes`.
    pub feed: Feed,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ReadParams {
    /// Return events after this number: the `next` of the last call. Omit for only new events.
    #[schemars(schema_with = "optional_integer_schema")]
    pub after: Option<u64>,
    /// Only these symbols. Omit for all.
    #[serde(default)]
    pub symbols: Vec<String>,
    /// Maximum events (default 200, max 2000).
    #[schemars(schema_with = "optional_integer_schema")]
    pub limit: Option<usize>,
    /// Seconds to wait for an event if there is none yet (default 0, max 50).
    #[schemars(schema_with = "optional_integer_schema")]
    pub wait_secs: Option<u64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct Quotes {
    pub quotes: Vec<Quote>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct Feeds {
    /// Every feed now running.
    pub feeds: Vec<FeedInfo>,
    /// Pass to `mdfwob_read` as `after` to get everything from here on.
    pub next: u64,
}

#[derive(Clone)]
pub(crate) struct Live {
    config: IbkrConfig,
    source: Arc<Mutex<Option<Arc<Source>>>>,
}

impl std::fmt::Debug for Live {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Live").finish_non_exhaustive()
    }
}

fn parse(symbols: &[String]) -> Result<Vec<LiveSymbol>> {
    symbols.iter().map(|s| s.parse()).collect()
}

impl Live {
    pub(crate) fn new(config: IbkrConfig) -> Self {
        Self {
            config,
            source: Arc::default(),
        }
    }

    /// The source in use, if it still answers; else a new one. Moves to a `serve` started since,
    /// once no feed of our own would be lost by it.
    fn source(&self) -> Result<Arc<Source>> {
        let mut slot = self.source.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(source) = slot.as_ref()
            && source.is_alive()
        {
            if source.is_remote() || !source.feeds()?.is_empty() {
                return Ok(source.clone());
            }
            if let Some(remote) = Source::shared(&self.config) {
                return Ok(slot.insert(Arc::new(remote)).clone());
            }
            return Ok(source.clone());
        }
        *slot = None;
        let source = Source::open(&self.config).context("live data needs IB Gateway/TWS")?;
        Ok(slot.insert(Arc::new(source)).clone())
    }

    pub(crate) fn quote(&self, params: &QuoteParams) -> Result<Quotes> {
        Ok(Quotes {
            quotes: self.source()?.quote(&parse(&params.symbols)?)?,
        })
    }

    pub(crate) fn subscribe(&self, params: &FeedParams) -> Result<Feeds> {
        let symbols = parse(&params.symbols)?;
        let source = self.source()?;
        let next = source.read(None, &[], 1, Duration::ZERO)?.next;
        let running = source.feeds()?;
        for symbol in &symbols {
            let name = symbol.to_string();
            // Asking twice must not need stopping twice. (`serve` sees to that itself.)
            let ours = !source.is_remote()
                && running
                    .iter()
                    .any(|f| f.symbol == name && f.feed == params.feed);
            if !ours {
                source.subscribe(symbol, params.feed)?;
            }
        }
        Ok(Feeds {
            feeds: source.feeds()?,
            next,
        })
    }

    pub(crate) fn unsubscribe(&self, params: &FeedParams) -> Result<Feeds> {
        let source = self.source()?;
        for symbol in parse(&params.symbols)? {
            source.unsubscribe(&symbol, params.feed)?;
        }
        Ok(Feeds {
            feeds: source.feeds()?,
            next: source.read(None, &[], 1, Duration::ZERO)?.next,
        })
    }

    pub(crate) fn read(&self, params: &ReadParams) -> Result<Batch> {
        self.source()?.read(
            params.after,
            &params.symbols,
            params.limit.unwrap_or(DEFAULT_EVENTS).clamp(1, MAX_EVENTS),
            Duration::from_secs(params.wait_secs.unwrap_or(0)).min(MAX_WAIT),
        )
    }
}
