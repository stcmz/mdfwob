//! The live feeds of one IB connection: snapshots, and subscriptions that write numbered events
//! into one bounded buffer.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use ibapi::client::blocking::Client;
use ibapi::contracts::Contract;
use ibapi::market_data::MarketDataType;
use ibapi::market_data::realtime::{Quote as IbQuote, TickTypes};
use ibapi::subscriptions::SubscriptionItem;
use serde::{Deserialize, Serialize};

use super::symbol::LiveSymbol;

/// Events kept for readers. The oldest go first; a reader that falls behind is told how many it
/// missed instead of holding the feed up.
const CAPACITY: usize = 50_000;
/// How long a feed thread waits before it looks at its stop flag.
const TICK: Duration = Duration::from_millis(250);
/// IB keeps a snapshot open for up to about 11 seconds.
const SNAPSHOT: Duration = Duration::from_secs(12);
/// Wait before a feed that was cut off is asked for again.
const RETRY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum Feed {
    /// Every trade.
    Trades,
    /// Best bid and ask, whenever either changes.
    Quotes,
    /// One OHLCV bar every 5 seconds.
    Bars,
}

impl Feed {
    pub fn parse(token: &str) -> Option<Self> {
        Some(match token {
            "trades" => Self::Trades,
            "quotes" => Self::Quotes,
            "bars" | "bars:5s" => Self::Bars,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct Quote {
    pub symbol: String,
    /// When it was taken, RFC 3339 UTC.
    pub time: String,
    pub bid: Option<f64>,
    pub bid_size: Option<f64>,
    pub ask: Option<f64>,
    pub ask_size: Option<f64>,
    pub last: Option<f64>,
    pub last_size: Option<f64>,
    pub volume: Option<f64>,
    /// The previous session's close.
    pub close: Option<f64>,
    /// The data is delayed (usually 15 minutes) or frozen at the last close, not live.
    pub delayed: bool,
    /// Why there is no quote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Data {
    Trade {
        price: f64,
        size: f64,
        exchange: String,
    },
    Quote {
        bid: Option<f64>,
        bid_size: Option<f64>,
        ask: Option<f64>,
        ask_size: Option<f64>,
    },
    Bar {
        open: f64,
        high: f64,
        low: f64,
        close: f64,
        volume: Option<f64>,
    },
    /// The feed was interrupted and is back, or is being retried: events may be missing.
    Gap { message: String },
    /// The feed ended for good.
    Ended { message: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct Event {
    /// Grows by one per event, across every feed.
    pub seq: u64,
    /// RFC 3339 UTC. A trade's own time or a bar's start; otherwise when it arrived.
    pub time: String,
    pub symbol: String,
    #[serde(flatten)]
    pub data: Data,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct Batch {
    pub events: Vec<Event>,
    /// Pass as `after` to continue from here.
    pub next: u64,
    /// Events dropped before they were read, because the reader fell behind.
    pub missed: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct FeedInfo {
    pub symbol: String,
    pub feed: Feed,
}

#[derive(Default)]
struct Buffer {
    events: VecDeque<Event>,
    /// The last number given out; 0 before the first event.
    last: u64,
}

#[derive(Default)]
struct Shared {
    buffer: Mutex<Buffer>,
    arrived: Condvar,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A feed thread that panicked leaves nothing half-written worth refusing to read.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn now() -> String {
    jiff::Timestamp::now().to_string()
}

impl Shared {
    fn push(&self, symbol: &str, time: Option<String>, data: Data) {
        let mut buffer = locked(&self.buffer);
        buffer.last += 1;
        let event = Event {
            seq: buffer.last,
            time: time.unwrap_or_else(now),
            symbol: symbol.to_string(),
            data,
        };
        buffer.events.push_back(event);
        if buffer.events.len() > CAPACITY {
            buffer.events.pop_front();
        }
        self.arrived.notify_all();
    }

    fn read(&self, after: Option<u64>, symbols: &[String], limit: usize, wait: Duration) -> Batch {
        let deadline = Instant::now() + wait;
        let mut buffer = locked(&self.buffer);
        let after = after.unwrap_or(buffer.last).min(buffer.last);
        loop {
            let first = buffer.events.front().map_or(buffer.last + 1, |e| e.seq);
            let wanted =
                |e: &&Event| e.seq > after && (symbols.is_empty() || symbols.contains(&e.symbol));
            let events: Vec<Event> = buffer
                .events
                .iter()
                .filter(wanted)
                .take(limit)
                .cloned()
                .collect();
            let left = deadline.saturating_duration_since(Instant::now());
            if !events.is_empty() || left.is_zero() {
                let next = match events.last() {
                    Some(last) if events.len() == limit => last.seq,
                    _ => buffer.last,
                };
                return Batch {
                    missed: first.saturating_sub(after + 1),
                    events,
                    next,
                };
            }
            buffer = self
                .arrived
                .wait_timeout(buffer, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

struct Running {
    stop: Arc<AtomicBool>,
    holders: usize,
}

/// One IB connection and the feeds on it.
pub struct Hub {
    client: Arc<Client>,
    shared: Arc<Shared>,
    feeds: Mutex<BTreeMap<(String, Feed), Running>>,
}

impl Hub {
    pub fn connect(address: &str, client_id: i32) -> Result<Self> {
        let client = Client::builder()
            .address(address)
            .client_id(client_id)
            .reconnect_forever()
            .connect()
            .with_context(|| {
                format!("cannot reach IB Gateway/TWS at {address} (client id {client_id})")
            })?;
        Ok(Self {
            client: Arc::new(client),
            shared: Arc::default(),
            feeds: Mutex::default(),
        })
    }

    /// One snapshot per symbol, asked for together. A symbol that has none says why.
    pub fn quote(&self, symbols: &[LiveSymbol]) -> Vec<Quote> {
        std::thread::scope(|scope| {
            let asked: Vec<_> = symbols
                .iter()
                .map(|symbol| scope.spawn(move || self.snapshot(symbol)))
                .collect();
            asked
                .into_iter()
                .zip(symbols)
                .map(|(thread, symbol)| {
                    let failed = |message: String| Quote {
                        symbol: symbol.to_string(),
                        time: now(),
                        error: Some(message),
                        ..Quote::default()
                    };
                    match thread.join() {
                        Ok(Ok(quote)) => quote,
                        Ok(Err(error)) => failed(format!("{error:#}")),
                        Err(_) => failed("the request failed unexpectedly".into()),
                    }
                })
                .collect()
        })
    }

    fn snapshot(&self, symbol: &LiveSymbol) -> Result<Quote> {
        let contract = symbol.resolve(&self.client)?;
        let subscription = self.client.market_data(&contract).snapshot().subscribe()?;
        let complete = |ticks: &[TickTypes]| {
            let q = IbQuote::from_ticks(ticks);
            q.bid.is_some()
                && q.ask.is_some()
                && (!symbol.has_trades() || (q.last.is_some() && q.volume.is_some()))
        };
        let ticks = match subscription.collect_until(SNAPSHOT, complete) {
            Ok(ticks) => ticks,
            // Whatever came before the refusal may still make a quote.
            Err(partial) if !partial.rows.is_empty() => partial.rows,
            Err(partial) => return Err(partial.error.into()),
        };
        let q = IbQuote::from_ticks(&ticks);
        if q.bid.is_none() && q.ask.is_none() && q.last.is_none() && q.close.is_none() {
            bail!("IB sent no prices (market closed, or no market-data subscription)");
        }
        Ok(Quote {
            symbol: symbol.to_string(),
            time: now(),
            bid: q.bid,
            bid_size: q.bid_size,
            ask: q.ask,
            ask_size: q.ask_size,
            last: q.last,
            last_size: q.last_size,
            volume: q.volume,
            close: q.close,
            delayed: matches!(
                q.market_data_type,
                Some(
                    MarketDataType::Delayed
                        | MarketDataType::DelayedFrozen
                        | MarketDataType::Frozen
                )
            ),
            error: None,
        })
    }

    /// Starts a feed, or joins one already running. Each call is undone by one `unsubscribe`.
    pub fn subscribe(&self, symbol: &LiveSymbol, feed: Feed) -> Result<()> {
        if feed != Feed::Quotes && !symbol.has_trades() {
            bail!("{symbol} is a currency pair: IB reports quotes for it, not trades or bars");
        }
        let key = (symbol.to_string(), feed);
        // Held across the lookup, so two callers cannot start the same feed twice.
        let mut feeds = locked(&self.feeds);
        if let Some(running) = feeds.get_mut(&key)
            && !running.stop.load(Ordering::SeqCst)
        {
            running.holders += 1;
            return Ok(());
        }
        let contract = symbol.resolve(&self.client)?;
        let stop = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            client: self.client.clone(),
            shared: self.shared.clone(),
            stop: stop.clone(),
            symbol: key.0.clone(),
            contract,
        };
        std::thread::Builder::new()
            .name(format!("live-{}", key.0))
            .spawn(move || worker.run(feed))
            .context("starting the feed")?;
        feeds.insert(key, Running { stop, holders: 1 });
        Ok(())
    }

    /// Undoes one `subscribe`; the feed stops with its last holder. `false` if none was running.
    pub fn unsubscribe(&self, symbol: &str, feed: Feed) -> bool {
        let mut feeds = locked(&self.feeds);
        let key = (symbol.to_string(), feed);
        let Some(running) = feeds.get_mut(&key) else {
            return false;
        };
        running.holders -= 1;
        if running.holders == 0 {
            running.stop.store(true, Ordering::SeqCst);
            feeds.remove(&key);
        }
        true
    }

    pub fn feeds(&self) -> Vec<FeedInfo> {
        locked(&self.feeds)
            .iter()
            .filter(|(_, running)| !running.stop.load(Ordering::SeqCst))
            .map(|((symbol, feed), _)| FeedInfo {
                symbol: symbol.clone(),
                feed: *feed,
            })
            .collect()
    }

    /// Events after `after` (`None`: only new ones), waiting up to `wait` for the first.
    pub fn read(
        &self,
        after: Option<u64>,
        symbols: &[String],
        limit: usize,
        wait: Duration,
    ) -> Batch {
        self.shared.read(after, symbols, limit.max(1), wait)
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_connected()
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        for running in locked(&self.feeds).values() {
            running.stop.store(true, Ordering::SeqCst);
        }
    }
}

struct Worker {
    client: Arc<Client>,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    symbol: String,
    contract: Contract,
}

/// Why a feed's subscription stopped delivering.
enum Cut {
    /// Told to stop.
    Stopped,
    /// IB refused it: asking again would get the same answer.
    Refused(String),
    /// The connection: worth asking again.
    Lost(String),
}

impl Worker {
    fn run(self, feed: Feed) {
        loop {
            let cut = match feed {
                Feed::Trades => self.trades(),
                Feed::Quotes => self.quotes(),
                Feed::Bars => self.bars(),
            };
            match cut {
                Cut::Stopped => return,
                Cut::Refused(message) => {
                    self.push(None, Data::Ended { message });
                    self.stop.store(true, Ordering::SeqCst);
                    return;
                }
                Cut::Lost(message) => {
                    self.push(None, Data::Gap { message });
                    let until = Instant::now() + RETRY;
                    while Instant::now() < until {
                        if self.stopped() {
                            return;
                        }
                        std::thread::sleep(TICK);
                    }
                }
            }
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn push(&self, time: Option<String>, data: Data) {
        self.shared.push(&self.symbol, time, data);
    }

    fn trades(&self) -> Cut {
        let feed = match self.client.tick_by_tick(&self.contract).all_last() {
            Ok(feed) => feed,
            Err(error) => return cut(&error),
        };
        self.follow(
            |wait| feed.next_timeout(wait),
            |t| {
                Some((
                    stamp(t.time),
                    Data::Trade {
                        price: t.price,
                        size: t.size,
                        exchange: t.exchange,
                    },
                ))
            },
        )
    }

    fn bars(&self) -> Cut {
        let feed = match self.client.realtime_bars(&self.contract).subscribe() {
            Ok(feed) => feed,
            Err(error) => return cut(&error),
        };
        self.follow(
            |wait| feed.next_timeout(wait),
            |b| {
                Some((
                    stamp(b.date),
                    Data::Bar {
                        open: b.open,
                        high: b.high,
                        low: b.low,
                        close: b.close,
                        volume: b.volume,
                    },
                ))
            },
        )
    }

    /// From the top-of-book stream rather than tick-by-tick quotes, which IB allows for only a
    /// few symbols at once.
    fn quotes(&self) -> Cut {
        let feed = match self
            .client
            .market_data(&self.contract)
            .streaming()
            .subscribe()
        {
            Ok(feed) => feed,
            Err(error) => return cut(&error),
        };
        let mut quote = IbQuote::default();
        let mut sent = None;
        self.follow(
            |wait| feed.next_timeout(wait),
            move |tick| {
                quote.apply(&tick);
                let data = Data::Quote {
                    bid: quote.bid,
                    bid_size: quote.bid_size,
                    ask: quote.ask,
                    ask_size: quote.ask_size,
                };
                if (quote.bid.is_none() && quote.ask.is_none()) || sent.as_ref() == Some(&data) {
                    return None;
                }
                sent = Some(data.clone());
                Some((None, data))
            },
        )
    }

    fn follow<T>(
        &self,
        mut next: impl FnMut(Duration) -> Option<Result<SubscriptionItem<T>, ibapi::Error>>,
        mut event: impl FnMut(T) -> Option<(Option<String>, Data)>,
    ) -> Cut {
        while !self.stopped() {
            let asked = Instant::now();
            match next(TICK) {
                Some(Ok(SubscriptionItem::Data(item))) => {
                    if let Some((time, data)) = event(item) {
                        self.push(time, data);
                    }
                }
                Some(Ok(SubscriptionItem::Gap(gap))) => self.push(
                    None,
                    Data::Gap {
                        message: format!("{gap}"),
                    },
                ),
                Some(Ok(SubscriptionItem::Notice(notice))) => {
                    tracing::debug!(
                        symbol = self.symbol,
                        code = notice.code,
                        "{}",
                        notice.message
                    );
                }
                Some(Err(error)) => return cut(&error),
                // An ended subscription answers at once; a quiet one takes the whole wait.
                None if asked.elapsed() < TICK / 2 => {
                    return Cut::Lost("the feed ended; asking again".into());
                }
                None => {}
            }
        }
        Cut::Stopped
    }
}

fn cut(error: &ibapi::Error) -> Cut {
    match error {
        ibapi::Error::Notice(notice) => {
            Cut::Refused(format!("{} ({})", notice.message, notice.code))
        }
        other => Cut::Lost(other.to_string()),
    }
}

fn stamp(time: time::OffsetDateTime) -> Option<String> {
    jiff::Timestamp::from_second(time.unix_timestamp())
        .ok()
        .map(|t| t.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gap(n: usize) -> Data {
        Data::Gap {
            message: n.to_string(),
        }
    }

    #[test]
    fn a_reader_continues_where_it_stopped() {
        let shared = Shared::default();
        for n in 0..5 {
            shared.push(if n % 2 == 0 { "A" } else { "B" }, None, gap(n));
        }
        let first = shared.read(Some(0), &[], 2, Duration::ZERO);
        assert_eq!(first.events.len(), 2);
        assert_eq!((first.next, first.missed), (2, 0));
        let rest = shared.read(Some(first.next), &[], 10, Duration::ZERO);
        assert_eq!(rest.events.len(), 3);
        assert_eq!(rest.next, 5);
        // A filter skips the others but still moves past them.
        let only = shared.read(Some(0), &["B".into()], 10, Duration::ZERO);
        assert_eq!(only.events.len(), 2);
        assert_eq!(only.next, 5);
        // Without a place to start, only what comes next.
        assert!(shared.read(None, &[], 10, Duration::ZERO).events.is_empty());
    }

    #[test]
    fn a_slow_reader_is_told_what_it_missed() {
        let shared = Shared::default();
        for n in 0..CAPACITY + 7 {
            shared.push("A", None, gap(n));
        }
        let batch = shared.read(Some(0), &[], 1, Duration::ZERO);
        assert_eq!(batch.missed, 7);
        assert_eq!(batch.events[0].seq, 8);
    }

    #[test]
    fn a_read_waits_for_the_next_event() {
        let shared = Arc::new(Shared::default());
        let writer = shared.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            writer.push("A", None, gap(1));
        });
        let asked = Instant::now();
        let batch = shared.read(None, &[], 10, Duration::from_secs(10));
        assert_eq!(batch.events.len(), 1);
        assert!(asked.elapsed() < Duration::from_secs(5));
        thread.join().unwrap();
    }

    #[test]
    fn events_are_flat_json() {
        let event = Event {
            seq: 1,
            time: "t".into(),
            symbol: "A".into(),
            data: Data::Trade {
                price: 1.5,
                size: 2.0,
                exchange: "X".into(),
            },
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains(r#""type":"trade","price":1.5"#), "{json}");
        assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event);
    }
}
