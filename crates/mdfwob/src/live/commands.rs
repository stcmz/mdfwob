//! `mdfwob quote` and `mdfwob stream`.

use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Args;

use super::{Data, Event, Feed, LiveSymbol, Quote, Source};
use crate::config::{Config, IbkrConfig};

#[derive(Debug, Args)]
pub(crate) struct ConnectionArgs {
    /// IB Gateway/TWS host. Defaults to 127.0.0.1.
    #[arg(long)]
    host: Option<String>,
    /// IB Gateway/TWS port. Defaults to 4002.
    #[arg(long)]
    port: Option<u16>,
}

impl ConnectionArgs {
    pub(crate) fn apply(&self, config: &mut IbkrConfig) {
        if let Some(host) = &self.host {
            config.host.clone_from(host);
        }
        if let Some(port) = self.port {
            config.port = port;
        }
    }
}

const SYMBOLS: &str =
    "Symbols: AAPL | BRK.B | EUR.USD (forex) | ES.202703 or ES.202703@CME (future) |
AAPL270115C00200000 (option: root, YYMMDD, C or P, strike x 1000 in 8 digits)";

#[derive(Debug, Args)]
#[command(
    override_usage = "mdfwob quote [CONFIG.toml] SYMBOL... [table|csv|md|jsonl]",
    after_help = format!("{SYMBOLS}

Goes through `mdfwob serve` when that is running, else opens its own connection to IB
Gateway/TWS. Needs IB market-data permissions for each kind of instrument.")
)]
pub(crate) struct QuoteArgs {
    /// Optional CONFIG.toml, symbols, and a format.
    #[arg(value_name = "ITEM", required = true, num_args = 1..)]
    items: Vec<String>,
    #[command(flatten)]
    connection: ConnectionArgs,
}

#[derive(Debug, Args)]
#[command(
    override_usage = "mdfwob stream [CONFIG.toml] SYMBOL... [trades|quotes|bars]... [table|csv|jsonl]",
    after_help = format!("{SYMBOLS}

Feeds (default trades, or quotes for forex, which has no trades):
  trades   every trade. IB allows only a few symbols at once
  quotes   best bid and ask, on every change
  bars     a 5-second OHLCV bar

Prints until Ctrl+C, and writes nothing to the archive. Goes through `mdfwob serve` when that is
running, else opens its own connection to IB Gateway/TWS.")
)]
pub(crate) struct StreamArgs {
    /// Optional CONFIG.toml, symbols, feeds, and a format.
    #[arg(value_name = "ITEM", required = true, num_args = 1..)]
    items: Vec<String>,
    #[command(flatten)]
    connection: ConnectionArgs,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum Format {
    #[default]
    Table,
    Csv,
    Markdown,
    Jsonl,
}

#[derive(Debug, Default, PartialEq)]
struct Tokens {
    symbols: Vec<LiveSymbol>,
    feeds: Vec<Feed>,
    format: Format,
}

fn tokens(items: &[String]) -> Result<Tokens> {
    let mut tokens = Tokens::default();
    for item in items {
        match item.as_str() {
            "table" => tokens.format = Format::Table,
            "csv" => tokens.format = Format::Csv,
            "md" => tokens.format = Format::Markdown,
            "jsonl" => tokens.format = Format::Jsonl,
            other => match Feed::parse(other) {
                Some(feed) if !tokens.feeds.contains(&feed) => tokens.feeds.push(feed),
                Some(_) => {}
                None => tokens.symbols.push(other.parse()?),
            },
        }
    }
    if tokens.symbols.is_empty() {
        bail!("name at least one symbol");
    }
    Ok(tokens)
}

fn prepare(items: Vec<String>, connection: &ConnectionArgs) -> Result<(IbkrConfig, Tokens)> {
    let (path, items) = crate::cli::split_config_target(items)?;
    let mut config = match &path {
        Some(path) => Config::read(Path::new(path))
            .with_context(|| format!("failed to read config {}", path.display()))?,
        None => Config::default(),
    }
    .ibkr;
    connection.apply(&mut config);
    Ok((config, tokens(&items)?))
}

fn num(value: Option<f64>) -> String {
    value.map_or_else(String::new, |v| v.to_string())
}

impl QuoteArgs {
    pub(crate) fn run(self) -> Result<()> {
        let (config, tokens) = prepare(self.items, &self.connection)?;
        if !tokens.feeds.is_empty() {
            bail!("a feed is for `mdfwob stream`; `quote` takes symbols and a format");
        }
        let quotes = Source::open(&config)?.quote(&tokens.symbols)?;
        print_quotes(&quotes, tokens.format, &mut std::io::stdout().lock())?;
        if quotes.iter().all(|q| q.error.is_some()) {
            bail!("no quotes");
        }
        Ok(())
    }
}

const QUOTE_COLUMNS: [&str; 12] = [
    "symbol",
    "bid",
    "bid_size",
    "ask",
    "ask_size",
    "last",
    "last_size",
    "volume",
    "close",
    "delayed",
    "time",
    "error",
];

fn print_quotes(quotes: &[Quote], format: Format, out: &mut impl Write) -> Result<()> {
    let row = |q: &Quote| {
        vec![
            q.symbol.clone(),
            num(q.bid),
            num(q.bid_size),
            num(q.ask),
            num(q.ask_size),
            num(q.last),
            num(q.last_size),
            num(q.volume),
            num(q.close),
            q.delayed.to_string(),
            q.time.clone(),
            q.error.clone().unwrap_or_default(),
        ]
    };
    match format {
        Format::Jsonl => {
            for quote in quotes {
                writeln!(out, "{}", serde_json::to_string(quote)?)?;
            }
        }
        Format::Csv => {
            writeln!(out, "{}", QUOTE_COLUMNS.join(","))?;
            for quote in quotes {
                let cells: Vec<String> = row(quote).iter().map(|c| csv(c)).collect();
                writeln!(out, "{}", cells.join(","))?;
            }
        }
        Format::Markdown => {
            writeln!(out, "| {} |", QUOTE_COLUMNS.join(" | "))?;
            writeln!(out, "|{}", "---|".repeat(QUOTE_COLUMNS.len()))?;
            for quote in quotes {
                writeln!(out, "| {} |", row(quote).join(" | "))?;
            }
        }
        Format::Table => {
            let rows: Vec<Vec<String>> = std::iter::once(QUOTE_COLUMNS.map(String::from).to_vec())
                .chain(quotes.iter().map(row))
                .collect();
            let widths: Vec<usize> = (0..QUOTE_COLUMNS.len())
                .map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
                .collect();
            for row in rows {
                let line: Vec<String> = row
                    .iter()
                    .zip(&widths)
                    .map(|(cell, width)| format!("{cell:<width$}"))
                    .collect();
                writeln!(out, "{}", line.join("  ").trim_end())?;
            }
        }
    }
    Ok(())
}

fn csv(cell: &str) -> String {
    if cell.contains([',', '"', '\n']) {
        format!("\"{}\"", cell.replace('"', "\"\""))
    } else {
        cell.into()
    }
}

impl StreamArgs {
    pub(crate) fn run(self) -> Result<()> {
        let (config, tokens) = prepare(self.items, &self.connection)?;
        if tokens.format == Format::Markdown {
            bail!("`stream` prints table, csv or jsonl");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let handler = stop.clone();
        ctrlc::set_handler(move || {
            if handler.swap(true, Ordering::SeqCst) {
                std::process::exit(130);
            }
        })
        .context("failed to install the Ctrl+C handler")?;

        let source = Source::open(&config)?;
        // The place to read from, taken before the first feed can write.
        let mut after = Some(source.read(None, &[], 1, Duration::ZERO)?.next);
        for symbol in &tokens.symbols {
            let default = [if symbol.has_trades() {
                Feed::Trades
            } else {
                Feed::Quotes
            }];
            let feeds = if tokens.feeds.is_empty() {
                &default[..]
            } else {
                &tokens.feeds
            };
            for feed in feeds {
                source.subscribe(symbol, *feed)?;
            }
        }
        let names: Vec<String> = tokens.symbols.iter().map(ToString::to_string).collect();
        eprintln!(
            "streaming {}{}; Ctrl+C stops",
            names.join(", "),
            if source.is_remote() {
                " through mdfwob serve"
            } else {
                ""
            }
        );
        // `serve` carries other readers' feeds of these symbols too.
        let wanted = |event: &Event| {
            tokens.feeds.is_empty()
                || match event.data {
                    Data::Trade { .. } => tokens.feeds.contains(&Feed::Trades),
                    Data::Quote { .. } => tokens.feeds.contains(&Feed::Quotes),
                    Data::Bar { .. } => tokens.feeds.contains(&Feed::Bars),
                    Data::Gap { .. } | Data::Ended { .. } => true,
                }
        };
        let out = &mut std::io::stdout().lock();
        if tokens.format == Format::Csv {
            writeln!(out, "{EVENT_COLUMNS}")?;
        }
        while !stop.load(Ordering::SeqCst) {
            let batch = source.read(after, &names, 1000, Duration::from_millis(500))?;
            if batch.missed > 0 {
                eprintln!("fell behind: {} events were dropped", batch.missed);
            }
            after = Some(batch.next);
            for event in batch.events.iter().filter(|e| wanted(e)) {
                match print_event(event, tokens.format, out) {
                    Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(()),
                    printed => printed?,
                }
            }
            if source.feeds()?.iter().all(|f| !names.contains(&f.symbol)) {
                bail!("every feed ended");
            }
        }
        Ok(())
    }
}

const EVENT_COLUMNS: &str = "time,symbol,type,price,size,exchange,bid,bid_size,ask,ask_size,open,high,low,close,volume,message";

fn print_event(event: &Event, format: Format, out: &mut impl Write) -> std::io::Result<()> {
    let (time, symbol) = (&event.time, &event.symbol);
    match format {
        Format::Jsonl => writeln!(out, "{}", serde_json::to_string(event)?)?,
        Format::Csv => {
            let tail = match &event.data {
                Data::Trade {
                    price,
                    size,
                    exchange,
                } => format!("trade,{price},{size},{},,,,,,,,,,", csv(exchange)),
                Data::Quote {
                    bid,
                    bid_size,
                    ask,
                    ask_size,
                } => format!(
                    "quote,,,,{},{},{},{},,,,,,",
                    num(*bid),
                    num(*bid_size),
                    num(*ask),
                    num(*ask_size)
                ),
                Data::Bar {
                    open,
                    high,
                    low,
                    close,
                    volume,
                } => format!("bar,,,,,,,,{open},{high},{low},{close},{},", num(*volume)),
                Data::Gap { message } => format!("gap,,,,,,,,,,,,,{}", csv(message)),
                Data::Ended { message } => format!("ended,,,,,,,,,,,,,{}", csv(message)),
            };
            writeln!(out, "{time},{symbol},{tail}")?;
        }
        Format::Table | Format::Markdown => match &event.data {
            Data::Trade {
                price,
                size,
                exchange,
            } => writeln!(out, "{time} {symbol} trade {price} x {size} {exchange}")?,
            Data::Quote {
                bid,
                bid_size,
                ask,
                ask_size,
            } => writeln!(
                out,
                "{time} {symbol} quote {} x {} / {} x {}",
                num(*bid),
                num(*bid_size),
                num(*ask),
                num(*ask_size)
            )?,
            Data::Bar {
                open,
                high,
                low,
                close,
                volume,
            } => writeln!(
                out,
                "{time} {symbol} bar o {open} h {high} l {low} c {close} v {}",
                num(*volume)
            )?,
            Data::Gap { message } => writeln!(out, "{time} {symbol} gap: {message}")?,
            Data::Ended { message } => writeln!(out, "{time} {symbol} ended: {message}")?,
        },
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_come_in_any_order() {
        let items = ["quotes", "EUR.USD", "jsonl", "AAPL", "bars:5s"].map(String::from);
        let t = tokens(&items).unwrap();
        assert_eq!(t.symbols.len(), 2);
        assert_eq!(t.feeds, [Feed::Quotes, Feed::Bars]);
        assert_eq!(t.format, Format::Jsonl);
        assert!(tokens(&["trades".to_string()]).is_err());
    }

    #[test]
    fn every_csv_event_has_every_column() {
        let columns = EVENT_COLUMNS.split(',').count();
        for data in [
            Data::Trade {
                price: 1.0,
                size: 2.0,
                exchange: "X".into(),
            },
            Data::Quote {
                bid: None,
                bid_size: None,
                ask: Some(1.0),
                ask_size: None,
            },
            Data::Bar {
                open: 1.0,
                high: 1.0,
                low: 1.0,
                close: 1.0,
                volume: None,
            },
            Data::Gap {
                message: "m".into(),
            },
            Data::Ended {
                message: "m".into(),
            },
        ] {
            let event = Event {
                seq: 1,
                time: "t".into(),
                symbol: "A".into(),
                data,
            };
            let mut out = Vec::new();
            print_event(&event, Format::Csv, &mut out).unwrap();
            let line = String::from_utf8(out).unwrap();
            assert_eq!(line.trim_end().split(',').count(), columns, "{line}");
        }
    }
}
