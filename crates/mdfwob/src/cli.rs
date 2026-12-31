use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use fwob::Reader;
use fwob::formatting::FrameFormat;
use fwob::toml::TomlWriter;

use std::collections::BTreeMap;

use crate::{
    analysis::{
        adjust::{ActionTable, Adjuster, AdjustmentMode, load_actions},
        calc::{StreamingIndicator, parse_spec, parse_streaming_spec},
        config::{AnalysisConfig, DEFAULT_EXTENDED_HOURS, DEFAULT_RTH_HOURS},
        feed::{BarStream, session_row_filter, stream_symbol_bars},
        inspect::{field_semantic_label, field_type_label, inspect_file},
        interval::{Granularity, Interval},
        ls::{LsFormat, ls_file, write_ls},
        model::Bar,
        output::{
            AnalysisFormat, FrameStream, FrameWriter, comma_u64, format_epoch_tz,
            guard_symbol_count, write_stat,
        },
        plot::{Canvas, PlotOptions, layout_series, render},
        read::{InputKind, TickQuery, detect_kind, discover_inputs, file_symbol, input_kind},
        resample::BarClock,
        schema::{bar_schema, calc_schema, encode_bar, encode_calc_row, with_symbol_column},
        session::Session,
        sidecar::sidecar_path,
        stat::{stat_file, stat_file_adjusted},
        summary::{SummaryCollector, SummaryColumn},
    },
    config::{Config, StockContractConfig},
    downloader::{DownloadPlan, Downloader, parse_epoch_seconds},
    fwob_options::{parse_tokens, validate_zstd_level},
};

#[derive(Debug, Parser)]
#[command(name = "mdfwob")]
#[command(version)]
#[command(about = "Download market data into FWOB files")]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

impl Cli {
    pub fn run(self) -> Result<()> {
        match self.command {
            Command::Download(args) => args.run(),
            Command::Ls(args) => args.run(),
            Command::Inspect(args) => args.run(),
            Command::Verify(args) => args.run(),
            Command::Stat(args) => args.run(),
            Command::Bars(args) => args.run(),
            Command::Sync(args) => args.run(),
            Command::Unsync(args) => args.run(),
            Command::Calc(args) => args.run(),
            Command::Plot(args) => args.run(),
            Command::Quote(args) => args.run(),
            Command::Stream(args) => args.run(),
            Command::Serve(args) => args.run(),
            #[cfg(feature = "mcp")]
            Command::Mcp(args) => args.run(),
        }
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Download configured or ad hoc historical market data.
    Download(DownloadArgs),
    /// List tick/bar files: one tz-aware row per file (table/md/csv/jsonl; no full scan).
    Ls(LsArgs),
    /// Quick metadata overview of a tick or bar file (colored, tz-aware TOML; no full scan).
    Inspect(InspectArgs),
    /// Verify a tick or bar file's integrity and schema, with a scanned market summary.
    Verify(VerifyArgs),
    /// Summarize tick or bar files: one row per file with price/volume stats.
    Stat(StatArgs),
    /// Resample ticks (or re-resample bars) into OHLCV bars (table/csv/md/jsonl/raw/hex/fwob).
    Bars(BarsArgs),
    /// Build or incrementally update `<SYMBOL>.<INTERVAL>.<rth|ext>.bars.fwob` sidecars.
    Sync(SyncArgs),
    /// Remove the bar sidecars `sync` builds.
    Unsync(UnsyncArgs),
    /// Compute per-bar indicator series (sma/ema/rsi/ret/vol) over bars or ticks.
    Calc(CalcArgs),
    /// Render OHLC bars as a candlestick chart (Sixel to the console, or a PNG file).
    Plot(PlotArgs),
    /// Live quote snapshots from IBKR: stocks, options, futures and forex.
    Quote(crate::live::QuoteArgs),
    /// Print live trades, quotes or 5-second bars from IBKR until Ctrl+C.
    Stream(crate::live::StreamArgs),
    /// Hold one IBKR connection that `quote`, `stream` and `mcp --live` share.
    Serve(crate::live::ServeArgs),
    /// Serve the read-only analysis commands to an LLM agent over MCP (JSON-RPC on stdio).
    #[cfg(feature = "mcp")]
    Mcp(crate::mcp::McpArgs),
}

/// Shared help text describing every built-in indicator spec (what it is good for and how it is
/// computed). Appended to both the `calc` and `plot` usage via `concat!` so they stay in sync.
macro_rules! indicator_guide {
    () => {
        "\n\nIndicators (N = number of bars; computed on close unless noted):
  sma:N       Simple moving average: the mean of the last N closes. A smoothed
              trend baseline; lags price by ~N/2 bars. Warms up over N-1 bars.
  ema:N       Exponential moving average: alpha = 2/(N+1), seeded with the N-bar
              SMA. Weights recent closes more, so it turns faster than sma:N.
  dema:N      Double exponential moving average, 2*EMA - EMA(EMA). Cancels most of
              the EMA's lag, hugging price more tightly (at the cost of some noise).
  vsma:N      Simple moving average of volume over N bars (drawn on the volume
              panel). Smooths volume to reveal participation trends.
  vema:N      Exponential moving average of volume (alpha = 2/(N+1)); reacts to a
              volume spike faster than vsma:N.
  vdema:N     Double exponential moving average of volume; low-lag volume trend.
  rsi:N       Wilder's Relative Strength Index (0-100): 100 - 100/(1+RS), where
              RS = Wilder-smoothed avg gain / avg loss over N bars. A momentum
              oscillator; >70 is often overbought, <30 oversold.
  vol:N       Rolling realized volatility: the sample stdev of the last N log
              returns. Gauges how much price is swinging (risk); rises when choppy.
  ret:log     Per-bar log return, ln(close/prev_close). Time-additive, the right
              input for volatility and multi-period return math.
  ret:simple  Per-bar simple return, (close-prev_close)/prev_close: the plain
              percentage change between bars."
    };
}

#[derive(Debug, Args)]
#[command(override_usage = "mdfwob download [OPTIONS] [CONFIG.toml] [SYMBOLS...] [FWOB_TOKENS...]")]
#[command(after_help = "FWOB tokens:
  providers: ibkr, databento, polygon, thetadata
  formats: v1, v2
  codecs: zstd, lz4, smallest, none
  encodings: row-raw, columnar-basic, columnar-delta, smallest
  page packing: estimate-shrink, tight-fit
  page size: INTEGER{B|KB|KiB|MB|MiB} (1KiB..16MiB)
  switches: compress-partial-page

Tokens are case-sensitive. Defaults follow the fwob conversion defaults:
v2 512KiB columnar-basic zstd.")]
struct DownloadArgs {
    /// Output directory. Defaults to config value or current directory.
    #[arg(long)]
    output: Option<PathBuf>,

    /// IB Gateway/TWS host. Defaults to 127.0.0.1.
    #[arg(long)]
    host: Option<String>,

    /// IB Gateway/TWS port. Defaults to 4002.
    #[arg(long)]
    port: Option<u16>,

    /// IB API client id. Defaults to 20.
    #[arg(long)]
    client_id: Option<i32>,

    /// Seconds to retry IBKR reconnects. -1 retries forever; 0 disables retries.
    #[arg(long, allow_hyphen_values = true)]
    reconnect_timeout_seconds: Option<i64>,

    /// Seconds a request may stall with no data before it is aborted and retried. 0 disables
    /// stall detection. Defaults to 60.
    #[arg(long)]
    stall_timeout_seconds: Option<u64>,

    /// Default primary exchange for ad hoc stock symbols.
    #[arg(long)]
    primary_exchange: Option<String>,

    /// Start date/time. Accepts YYYY-MM-DD or RFC3339.
    #[arg(long)]
    start: Option<String>,

    /// End date/time. Accepts YYYY-MM-DD or RFC3339. Defaults to now.
    #[arg(long)]
    end: Option<String>,

    /// Exchange timezone (IANA name) for day-advance alignment and the download-progress
    /// timestamps shown in log fields (the log-line prefix uses the machine's local time).
    /// Defaults to the config value (America/New_York).
    #[arg(long)]
    timezone: Option<String>,

    /// Download regular trading hours only.
    #[arg(long)]
    rth: bool,

    /// Include extended-hours data. This is the default.
    #[arg(long)]
    all_hours: bool,

    /// zstd compression level for zstd pages.
    #[arg(long)]
    zstd_level: Option<i32>,

    /// Maximum symbols processed concurrently. Defaults to 4.
    #[arg(long)]
    parallelism: Option<usize>,

    /// Minimum interval between provider requests in milliseconds. Defaults to 1000.
    #[arg(long)]
    request_interval_ms: Option<u64>,

    /// Minimum interval between retry attempts after a recoverable error, in milliseconds.
    /// Independent of --request-interval-ms. Defaults to 10000.
    #[arg(long)]
    retry_interval_ms: Option<u64>,

    /// How often (seconds) to commit an in-progress download to disk. -1 commits only at the end;
    /// 0 commits after every batch; positive commits at most that often. Defaults to 60.
    #[arg(long, allow_hyphen_values = true)]
    commit_interval_seconds: Option<i64>,

    /// Optional CONFIG.toml, symbols, and FWOB tokens.
    #[arg(value_name = "ITEM", num_args = 0..)]
    items: Vec<String>,
}

impl DownloadArgs {
    fn run(self) -> Result<()> {
        let (config_path, items) = split_config_target(self.items)?;
        let parsed = parse_tokens(&items)?;
        let mut config = match &config_path {
            Some(path) => Config::read(path)
                .with_context(|| format!("failed to read config {}", path.display()))?,
            None => Config::default(),
        };

        if let Some(output) = self.output {
            config.download.output_dir = output;
        }
        if let Some(provider) = parsed.provider {
            config.download.provider = provider;
        }
        if let Some(host) = self.host {
            config.ibkr.host = host;
        }
        if let Some(port) = self.port {
            config.ibkr.port = port;
        }
        if let Some(client_id) = self.client_id {
            config.ibkr.client_id = client_id;
        }
        if let Some(reconnect_timeout_seconds) = self.reconnect_timeout_seconds {
            config.ibkr.reconnect_timeout_seconds = reconnect_timeout_seconds;
        }
        if let Some(stall_timeout_seconds) = self.stall_timeout_seconds {
            config.ibkr.stall_timeout_seconds = stall_timeout_seconds;
        }
        if let Some(start) = self.start {
            config.download.start = Some(start);
        }
        if let Some(end) = self.end {
            config.download.end = Some(end);
        }
        if self.rth && self.all_hours {
            bail!("--rth and --all-hours are mutually exclusive");
        }
        if self.rth {
            config.download.use_rth = true;
        }
        if self.all_hours {
            config.download.use_rth = false;
        }
        if let Some(parallelism) = self.parallelism {
            if parallelism == 0 {
                bail!("--parallelism must be at least 1");
            }
            config.download.parallelism = parallelism;
        }
        if let Some(request_interval_ms) = self.request_interval_ms {
            config.download.request_interval_ms = request_interval_ms;
        }
        if let Some(retry_interval_ms) = self.retry_interval_ms {
            config.download.retry_interval_ms = retry_interval_ms;
        }
        if let Some(commit_interval_seconds) = self.commit_interval_seconds {
            config.download.commit_interval_seconds = commit_interval_seconds;
        }
        if let Some(timezone) = self.timezone {
            config.download.timezone = timezone;
        }

        let mut fwob = parsed.options;
        if let Some(level) = self.zstd_level {
            validate_zstd_level(level)?;
            fwob.zstd_level = level;
            fwob.explicit_v2_options = true;
        }

        let symbols = parsed.symbols;
        if config_path.is_none() && symbols.is_empty() {
            bail!("symbols are required when no config file is supplied");
        }

        if config_path.is_none() {
            config.stocks.push(StockContractConfig {
                symbols,
                currency: "USD".into(),
                exchange: "SMART".into(),
                primary_exchange: self.primary_exchange,
            });
        } else if !symbols.is_empty() {
            config.filter_symbols(&symbols);
        }

        let plan = DownloadPlan::new(config, fwob)?;
        Downloader::new(plan).run()
    }
}

pub(crate) fn split_config_target(items: Vec<String>) -> Result<(Option<PathBuf>, Vec<String>)> {
    let Some((first, rest)) = items.split_first() else {
        return Ok((None, Vec::new()));
    };
    if first.to_ascii_lowercase().ends_with(".toml") {
        return Ok((Some(PathBuf::from(first)), rest.to_vec()));
    }
    if items
        .iter()
        .skip(1)
        .any(|item| item.to_ascii_lowercase().ends_with(".toml"))
    {
        bail!("config file must be the first positional argument");
    }
    Ok((None, items))
}

/// Whether colored TOML should be emitted: a terminal, and `NO_COLOR` unset (matching `fwob`).
fn color_enabled() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

pub(crate) fn kind_label(kind: InputKind) -> &'static str {
    match kind {
        InputKind::Tick => "tick",
        InputKind::Bar => "bar",
    }
}

/// Frames sampled per end by `inspect` for granularity/hours detection and the head/tail preview.
pub(crate) const INSPECT_SAMPLE: u64 = 1_024;

/// Bar width for the commands that *display* data, where a day is the readable unit.
const DEFAULT_INTERVAL: &str = "1d";
/// Bar width for `sync` / `unsync`, which *materialize* data rather than display it.
///
/// A minute is the finest width worth storing for research and the coarsest that still answers a
/// question about intraday behaviour, so it is the sensible thing to keep on disk by default.
const DEFAULT_SIDECAR_INTERVAL: &str = "1m";

/// Corporate-action options shared by the price-producing commands.
///
/// Supplying a table *is* the request to adjust — a separate mode flag would only ever restate it,
/// since the CLI's streaming pass supports splits and nothing else. Without `--actions`, prices are
/// exactly what is stored: this is the data layer, and no command should rewrite prices because a
/// config file happened to carry an `[actions]` section.
#[derive(Debug, Clone, Args)]
struct ActionArgs {
    /// Adjust prices using the `[actions]` table in this TOML file. Other sections are ignored, so
    /// a shared config file works here too. Omit for raw stored prices.
    #[arg(long)]
    actions: Option<PathBuf>,
}

impl ActionArgs {
    /// Resolves the mode and the action table.
    fn resolve(&self) -> Result<(AdjustmentMode, ActionTable)> {
        let Some(path) = &self.actions else {
            return Ok((AdjustmentMode::Raw, ActionTable::default()));
        };
        let table = load_actions(path)?;
        if table.is_empty() {
            // Adjusting against an empty table is indistinguishable from not adjusting, which is
            // the kind of silence that hides a typo'd path.
            bail!(
                "{} has no [actions] entries; nothing would be adjusted",
                path.display()
            );
        }
        Ok((AdjustmentMode::SplitOnly, table))
    }

    /// A streaming adjuster for one symbol.
    fn adjuster(
        mode: AdjustmentMode,
        table: &ActionTable,
        symbol: &str,
        tz: &jiff::tz::TimeZone,
    ) -> Result<Adjuster> {
        Adjuster::streaming(&table.resolve(symbol, tz)?, mode)
    }
}

#[derive(Debug, Args)]
#[command(
    override_usage = "mdfwob ls [CONFIG.toml] [PATHS_OR_SYMBOLS...] [KIND] [FORMAT] [OPTIONS]"
)]
#[command(
    after_help = "Tokens (any order): tick/bar FILE.fwob, a DIR (its immediate *.fwob), or a \
bare SYMBOL (resolved under output_dir); one output format: table (default), md, csv, jsonl; and \
optionally a kind filter, `tick` or `bar`. With no path, lists the current directory's *.fwob \
files.

  mdfwob ls           # everything
  mdfwob ls tick      # only tick files -- the download sources
  mdfwob ls bar       # only bar files, including materialized sidecars"
)]
struct LsArgs {
    /// Override the session window (HH:MM-HH:MM) used to classify regular vs extended hours.
    #[arg(long)]
    session: Option<String>,
    /// Timezone (IANA name) for rendered timestamps and hours classification. Default
    /// America/New_York.
    #[arg(long)]
    tz: Option<String>,
    /// Optional CONFIG.toml, then files/dirs/symbols and an optional format token.
    #[arg(value_name = "ITEM", num_args = 0..)]
    items: Vec<String>,
}

impl LsArgs {
    fn run(self) -> Result<()> {
        let (config_path, tokens) = split_config_target(self.items)?;
        let acfg = load_analysis_config(config_path.as_deref())?;
        let mut format = None;
        let mut kind: Option<InputKind> = None;
        let mut paths = Vec::new();
        for token in &tokens {
            if let Some(parsed) = LsFormat::parse(token) {
                if format.replace(parsed).is_some() {
                    bail!("multiple output format tokens given");
                }
            } else if let Some(parsed) = InputKind::from_token(token) {
                if kind.replace(parsed).is_some() {
                    bail!("multiple kind tokens given");
                }
            } else {
                paths.push(token.clone());
            }
        }
        let format = format.unwrap_or_default();
        let display = resolve_session(&acfg, false, self.session.as_deref(), self.tz.as_deref())?;
        let rth = resolve_session(&acfg, true, self.session.as_deref(), self.tz.as_deref())?;
        let tz = display.time_zone();

        // Default to the current directory when no path/symbol is given (like `fwob ls`).
        let files = if paths.is_empty() && acfg.symbols.is_empty() {
            resolve_files(&[".".to_string()], &acfg)?
        } else {
            resolve_files(&paths, &acfg)?
        };

        let mut rows = Vec::new();
        let mut failures = 0u32;
        for path in &files {
            match ls_file(path.display().to_string(), path, &rth, INSPECT_SAMPLE) {
                // A kind token filters the listing rather than erroring on the others, so
                // `ls tick` over a mixed directory reads as a narrowed `ls`.
                Ok(row) if kind.is_none_or(|want| row.kind == want.label()) => rows.push(row),
                Ok(_) => {}
                Err(error) => {
                    failures += 1;
                    tracing::error!(path = %path.display(), error = %format!("{error:#}"), "failed to read");
                }
            }
        }
        if rows.is_empty() && failures > 0 {
            bail!("all {failures} input(s) failed to read");
        }

        let stdout = std::io::stdout();
        let mut out = std::io::BufWriter::new(stdout.lock());
        write_ls(&rows, format, &tz, &mut out)?;
        out.flush()?;
        Ok(())
    }
}

#[derive(Debug, Args)]
struct InspectArgs {
    /// A tick or bar FILE.fwob.
    path: PathBuf,
    /// Override the session window (HH:MM-HH:MM) used to classify regular vs extended hours.
    #[arg(long)]
    session: Option<String>,
    /// Timezone (IANA name) for rendered timestamps and hours classification. Default
    /// America/New_York.
    #[arg(long)]
    tz: Option<String>,
}

impl InspectArgs {
    fn run(self) -> Result<()> {
        let acfg = AnalysisConfig::default();
        let display = resolve_session(&acfg, false, self.session.as_deref(), self.tz.as_deref())?;
        let rth = resolve_session(&acfg, true, self.session.as_deref(), self.tz.as_deref())?;
        let tz = display.time_zone();

        // The whole overview is assembled in core, so this command and the MCP server report
        // identical facts; all that differs is the rendering below.
        let report = inspect_file(&self.path, &rth, &tz, INSPECT_SAMPLE)?;
        let schema = &report.schema;

        let stdout = std::io::stdout();
        let mut out = std::io::BufWriter::new(stdout.lock());
        let mut w = TomlWriter::new(&mut out, color_enabled());

        w.section("file")?;
        w.kv_str("format", report.format_label())?;
        w.kv_str("title", &report.title)?;
        w.kv_str("kind", report.kind_label())?;
        w.kv_str("frame_type", &schema.frame_type)?;
        w.kv_num("key_field_index", schema.key_field_index)?;

        w.blank()?;
        w.section("storage")?;
        w.kv_num("physical_bytes", report.physical_bytes)?;
        w.kv_num("frame_count", report.frame_count)?;

        w.blank()?;
        w.section("range")?;
        w.kv_str("timezone", tz.iana_name().unwrap_or("UTC"))?;
        if let Some(first) = report.first {
            w.kv_str("first", &format_epoch_tz(first, &tz))?;
        }
        if let Some(last) = report.last {
            w.kv_str("last", &format_epoch_tz(last, &tz))?;
        }
        if let Some(granularity) = &report.granularity {
            w.kv_str("granularity", granularity)?;
        }
        if let Some(hours) = report.hours {
            w.kv_str("hours", hours)?;
        }

        w.blank()?;
        w.section("schema")?;
        w.kv_num("field_count", schema.fields.len())?;
        for field in &schema.fields {
            w.blank()?;
            w.array_section("schema.fields")?;
            w.kv_str("name", &field.name)?;
            w.kv_str("type", field_type_label(field.field_type))?;
            w.kv_num("length", field.length)?;
            w.kv_num("offset", field.offset)?;
            if field.semantic != fwob_core::FieldSemantic::None {
                w.kv_str("semantic", &field_semantic_label(field.semantic))?;
            }
        }

        if !report.preview.is_empty() {
            w.blank()?;
            w.section("frames")?;
            w.kv_multiline("preview", &report.preview)?;
        }
        out.flush()?;
        Ok(())
    }
}

#[derive(Debug, Args)]
struct VerifyArgs {
    /// A tick or bar FILE.fwob.
    path: PathBuf,
    /// Override the session window (HH:MM-HH:MM); only affects the timezone of rendered timestamps.
    #[arg(long)]
    session: Option<String>,
    /// Timezone (IANA name) for rendered timestamps. Default America/New_York.
    #[arg(long)]
    tz: Option<String>,
}

impl VerifyArgs {
    fn run(self) -> Result<()> {
        let acfg = AnalysisConfig::default();
        let tz =
            resolve_session(&acfg, false, self.session.as_deref(), self.tz.as_deref())?.time_zone();

        // Structural integrity: walk every page/frame (header, ordering, string table).
        let report = fwob::Maintenance::verify(&self.path, fwob::ReaderOptions::default())
            .with_context(|| format!("failed to verify {}", self.path.display()))?;
        // Identity: confirm it is a canonical Tick/Bar file matching our structs.
        let reader = Reader::open(&self.path)
            .with_context(|| format!("failed to open {}", self.path.display()))?;
        let kind = detect_kind(&reader)
            .with_context(|| format!("failed to verify {}", self.path.display()))?;
        let title = reader.title().to_string();
        drop(reader);
        // Decoded market summary (the scan reads every frame's fields).
        let row = stat_file(&self.path, &TickQuery::default())?;

        let stdout = std::io::stdout();
        let mut out = std::io::BufWriter::new(stdout.lock());
        let mut w = TomlWriter::new(&mut out, color_enabled());

        w.section("verify")?;
        w.kv_str("status", "ok")?;
        w.kv_str("title", &title)?;
        w.kv_str("kind", kind_label(kind))?;
        w.kv_num("frame_count", report.frame_count)?;
        w.kv_num("string_count", report.string_count)?;
        w.kv_num("file_length", report.file_length)?;

        w.blank()?;
        w.section("data")?;
        w.kv_str("timezone", tz.iana_name().unwrap_or("UTC"))?;
        if let Some(first) = row.first {
            w.kv_str("first", &format_epoch_tz(first, &tz))?;
        }
        if let Some(last) = row.last {
            w.kv_str("last", &format_epoch_tz(last, &tz))?;
        }
        w.kv_num("trades", row.trades)?;
        if row.min.is_finite() {
            w.kv_float("min", row.min, 4)?;
        }
        if row.max.is_finite() {
            w.kv_float("max", row.max, 4)?;
        }
        if row.vwap.is_finite() {
            w.kv_float("vwap", row.vwap, 4)?;
        }
        w.kv_num("volume", row.volume)?;
        out.flush()?;
        Ok(())
    }
}

#[derive(Debug, Args)]
#[command(
    override_usage = "mdfwob stat [CONFIG.toml] [PATHS_OR_SYMBOLS...] [START..END] [FORMAT] [OPTIONS]"
)]
#[command(after_help = "Tokens (case-sensitive, any order):
  paths/symbols: FILE.fwob, a DIR, or a bare SYMBOL (resolved under output_dir)
  formats: table (default), csv, md, jsonl
  session: rth (keep only regular-trading-hours ticks)
  time range: START..END (either side optional), e.g. 2024-01-01..2026-01-01 or ..2026-01-01
              bare dates/times use the exchange tz; add Z or +/-HH for an absolute instant")]
struct StatArgs {
    /// Window start. Bare dates/times use the exchange tz; add Z or +/-HH for an absolute
    /// instant. Overrides the start side of a START..END token.
    #[arg(long)]
    start: Option<String>,
    /// Window end (a bare date is inclusive of the whole local day). Overrides a START..END token.
    #[arg(long)]
    end: Option<String>,
    /// Keep only regular-trading-hours ticks.
    #[arg(long = "use-rth")]
    use_rth: bool,
    /// Override the session window (HH:MM-HH:MM). Default 09:30-16:00 (rth) / 04:00-20:00.
    #[arg(long)]
    session: Option<String>,
    /// Override the session timezone (IANA name). Default America/New_York.
    #[arg(long)]
    tz: Option<String>,
    #[command(flatten)]
    actions: ActionArgs,
    /// Optional CONFIG.toml, then files/dirs/symbols and tokens (see below).
    #[arg(value_name = "ITEM", num_args = 0..)]
    items: Vec<String>,
}

impl StatArgs {
    fn run(self) -> Result<()> {
        let (config_path, tokens) = split_config_target(self.items)?;
        let acfg = load_analysis_config(config_path.as_deref())?;
        let StatTokens {
            paths,
            format,
            use_rth,
            start: range_start,
            end: range_end,
        } = classify_paths_format(&tokens)?;
        let use_rth = self.use_rth || use_rth;
        let frame = match format {
            AnalysisFormat::Fwob => bail!("stat does not support fwob output"),
            AnalysisFormat::Frame(frame) => frame,
        };
        let session = resolve_session(&acfg, use_rth, self.session.as_deref(), self.tz.as_deref())?;
        let start = self.start.clone().or(range_start);
        let end = self.end.clone().or(range_end);
        let (start, end) = parse_bounds(start.as_deref(), end.as_deref(), &session.time_zone())?;
        let files = resolve_files(&paths, &acfg)?;
        let (adjust_mode, actions) = self.actions.resolve()?;
        let tz = session.time_zone();

        let mut rows = Vec::new();
        let mut failures = 0u32;
        for path in &files {
            // Adjustment is per symbol, so each file gets its own cursor over its own actions.
            let mut adj = match file_symbol(path)
                .and_then(|symbol| ActionArgs::adjuster(adjust_mode, &actions, &symbol, &tz))
            {
                Ok(adj) => adj,
                Err(error) => {
                    failures += 1;
                    tracing::error!(path = %path.display(), error = %format!("{error:#}"), "failed to read");
                    continue;
                }
            };
            // Per file: a `stat` over a directory routinely mixes tick files and sidecars.
            let query = match scan_query(std::slice::from_ref(path), start, end, use_rth, &session)
            {
                Ok(query) => query,
                Err(error) => {
                    failures += 1;
                    tracing::error!(path = %path.display(), error = %format!("{error:#}"), "failed to read");
                    continue;
                }
            };
            match stat_file_adjusted(path, &query, &mut adj) {
                Ok(row) => rows.push(row),
                Err(error) => {
                    failures += 1;
                    tracing::error!(path = %path.display(), error = %format!("{error:#}"), "failed to read");
                }
            }
        }
        if rows.is_empty() && failures > 0 {
            bail!("all {failures} input(s) failed to read");
        }

        let stdout = std::io::stdout();
        let mut out = std::io::BufWriter::new(stdout.lock());
        write_stat(&rows, frame, &mut out)?;
        out.flush()?;
        Ok(())
    }
}

#[derive(Debug, Args)]
#[command(
    override_usage = "mdfwob bars [CONFIG.toml] [PATHS_OR_SYMBOLS...] [INTERVAL] [START..END] [FORMAT] [OPTIONS]"
)]
#[command(after_help = "Tokens (case-sensitive, any order):
  paths/symbols: a tick or bar FILE.fwob, a DIR, or a bare SYMBOL (resolved under output_dir)
  interval: e.g. 30s, 5m, 1h, 1d, 1w, 1mo, 1y (default 1d; bar files re-resample to it, e.g. 1s->1m)
  formats: table (default), csv, md, jsonl, raw, hex, fwob
  session: rth (keep only regular-trading-hours ticks)
  fill: forward-fill empty intervals within a session
  time range: START..END (either side optional), e.g. 2024-01-01..2026-01-01 or ..2026-01-01
              bare dates/times use the exchange tz; add Z or +/-HH for an absolute instant")]
struct BarsArgs {
    #[command(flatten)]
    actions: ActionArgs,
    /// Window start. Bare dates/times use the exchange tz; add Z or +/-HH for an absolute
    /// instant. Overrides the start side of a START..END token.
    #[arg(long)]
    start: Option<String>,
    /// Window end (a bare date is inclusive of the whole local day). Overrides a START..END token.
    #[arg(long)]
    end: Option<String>,
    /// Keep only regular-trading-hours ticks.
    #[arg(long = "use-rth")]
    use_rth: bool,
    /// Override the session window (HH:MM-HH:MM). Default 09:30-16:00 (rth) / 04:00-20:00.
    #[arg(long)]
    session: Option<String>,
    /// Override the session timezone (IANA name). Default America/New_York.
    #[arg(long)]
    tz: Option<String>,
    /// Output directory for `fwob` format (one `<symbol>.fwob` per symbol).
    #[arg(long)]
    output: Option<PathBuf>,
    #[arg(value_name = "ITEM", num_args = 0..)]
    items: Vec<String>,
}

#[derive(Debug, Args)]
#[command(
    override_usage = "mdfwob sync [CONFIG.toml] [PATHS_OR_SYMBOLS...] [INTERVAL] [rth] [OPTIONS]"
)]
#[command(
    after_help = "Materializes `<SYMBOL>.<INTERVAL>.<rth|ext>.bars.fwob` next to each source file,
so a research run seeks pre-built bars instead of re-resampling the tick history every time.

With no path given, every tick file in the current directory is synced; paths, directories, and bare
symbols all work, exactly as for `ls` and `bars`. Only TICK files are sources -- bar files, sidecars
included, are skipped, and the check is on the file's actual kind rather than its name.

The interval defaults to 1m, not the 1d the display commands use: this writes a file to keep, and a
minute is the finest width worth storing. A sidecar answers the interval in its NAME, so sync the
widths you actually read -- a 1m file does not serve a 1d request.

Only the missing tail is appended, and the stored final bucket is re-derived rather than trusted --
a sidecar written while a session was still open holds a partial bar, so a half day that later
completes is rebuilt correctly. Note that ONLY the final bucket is revisited: if an earlier day is
backfilled after the fact, use --force to rebuild that symbol from scratch.

Sidecars store RAW bars: corporate-action adjustment is applied when they are read, so a newly
recorded split never silently invalidates a materialized file.

  mdfwob sync                        # every tick file here, 1m extended (the default)
  mdfwob sync 1d rth                 # every tick file here, daily, regular hours
  mdfwob sync MSFT.fwob AAPL 1d rth  # a path and a bare symbol
  mdfwob sync config.toml 1d rth     # every symbol in [analysis].symbols
  mdfwob sync . 1d rth --output bars/"
)]
struct SyncArgs {
    /// Window start. Bare dates/times use the exchange tz.
    #[arg(long)]
    start: Option<String>,
    /// Window end (a bare date includes the whole local day).
    #[arg(long)]
    end: Option<String>,
    /// Keep only regular-trading-hours ticks.
    #[arg(long = "use-rth")]
    use_rth: bool,
    /// Override the session window (HH:MM-HH:MM).
    #[arg(long)]
    session: Option<String>,
    /// Override the session timezone (IANA name).
    #[arg(long)]
    tz: Option<String>,
    /// Where sidecars are written. Defaults to each source file's own directory.
    #[arg(long)]
    output: Option<PathBuf>,
    /// Rebuild from scratch instead of appending the missing tail.
    #[arg(long)]
    force: bool,
    /// Rejected: sidecars store raw bars by design; see below.
    #[arg(long)]
    actions: Option<PathBuf>,
    #[arg(value_name = "ITEM", num_args = 0..)]
    items: Vec<String>,
}

/// Resolves inputs to each symbol's tick sources, the way `sync` and `unsync` both need.
///
/// Only tick files qualify. Sidecars are derived from ticks, so a sidecar is never a source — and
/// filtering on the file's actual **kind** rather than its name is what makes that reliable: a
/// sidecar is a bar file, but so is any hand-made `SYMBOL.fwob` holding bars, and a name rule would
/// wave the latter through.
///
/// `unsync` sharing this is what stops it deleting an orphan: a file named like a sidecar whose
/// symbol has no tick source here never appears in this map, so nothing ever derives its path.
fn tick_sources(
    paths: &[String],
    acfg: &AnalysisConfig,
    verb: &str,
) -> Result<BTreeMap<String, Vec<PathBuf>>> {
    let mut files = Vec::new();
    for path in resolve_files(paths, acfg)? {
        match input_kind(&path) {
            Ok(InputKind::Tick) => files.push(path),
            Ok(InputKind::Bar) => {
                // Explicitly naming a bar file is worth a word; sweeping a directory is not.
                if !paths.is_empty() {
                    tracing::warn!(path = %path.display(), "skipping: {verb} works from tick files");
                }
            }
            Err(error) => {
                tracing::error!(path = %path.display(), error = %format!("{error:#}"), "failed to read")
            }
        }
    }

    let mut by_symbol: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for path in &files {
        match file_symbol(path) {
            Ok(symbol) => by_symbol.entry(symbol).or_default().push(path.clone()),
            Err(error) => {
                tracing::error!(path = %path.display(), error = %format!("{error:#}"), "failed to read")
            }
        }
    }
    if by_symbol.is_empty() {
        bail!("no input files matched");
    }
    Ok(by_symbol)
}

#[derive(Debug, Args)]
#[command(
    override_usage = "mdfwob unsync [CONFIG.toml] [PATHS_OR_SYMBOLS...] [INTERVAL] [rth] [OPTIONS]"
)]
#[command(
    after_help = "Removes the bar sidecars `sync` builds, for the same symbols `sync` would find.

Discovery and naming are shared with `sync`, which is what makes this safe: a sidecar is only ever
deleted when its symbol still has a tick source here. A leftover `OLD.1h.ext.bars.fwob` whose
`OLD.fwob` is gone is never derived, so it is never removed -- delete an orphan yourself.

Prints what would be removed and asks before doing it.

  mdfwob unsync                 # every 1m extended sidecar here (the default)
  mdfwob unsync 1d rth          # every daily RTH sidecar instead
  mdfwob unsync MSFT 1d rth     # just this symbol's
  mdfwob unsync 1d rth --yes    # no prompt"
)]
struct UnsyncArgs {
    /// Where sidecars live. Defaults to each source file's own directory.
    #[arg(long)]
    output: Option<PathBuf>,
    /// Delete without prompting.
    #[arg(long, short = 'y')]
    yes: bool,
    #[arg(value_name = "ITEM", num_args = 0..)]
    items: Vec<String>,
}

impl UnsyncArgs {
    fn run(self) -> Result<()> {
        let (config_path, tokens) = split_config_target(self.items)?;
        let acfg = load_analysis_config(config_path.as_deref())?;
        let BarsTokens {
            paths,
            interval: interval_token,
            use_rth,
            ..
        } = classify_with_interval(&tokens)?;
        let interval = resolve_interval_or(
            interval_token,
            acfg.bars.interval.as_deref(),
            DEFAULT_SIDECAR_INTERVAL,
        )?;
        let by_symbol = tick_sources(&paths, &acfg, "unsync")?;

        // Every candidate is derived from a live source, never from what happens to be on disk.
        let mut doomed: Vec<(String, PathBuf, u64)> = Vec::new();
        for (symbol, sources) in &by_symbol {
            let dir = self
                .output
                .clone()
                .or_else(|| sources[0].parent().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from("."));
            let path = sidecar_path(&dir, symbol, interval, use_rth);
            if let Ok(meta) = std::fs::metadata(&path) {
                doomed.push((symbol.clone(), path, meta.len()));
            }
        }

        let session = if use_rth { "rth" } else { "ext" };
        if doomed.is_empty() {
            println!("no {} {session} sidecars to remove", interval.label());
            return Ok(());
        }

        let total: u64 = doomed.iter().map(|(_, _, bytes)| bytes).sum();
        println!("{:<12}{:>16}  file", "symbol", "bytes");
        for (symbol, path, bytes) in &doomed {
            println!("{symbol:<12}{:>16}  {}", comma_u64(*bytes), path.display());
        }
        println!("\n{} file(s), {} bytes", doomed.len(), comma_u64(total));

        if !self.yes {
            print!("Remove them? [y/N] ");
            std::io::stdout().flush()?;
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            if !matches!(answer.trim(), "y" | "Y" | "yes" | "Yes") {
                println!("cancelled");
                return Ok(());
            }
        }

        let mut failed = 0usize;
        for (_, path, _) in &doomed {
            if let Err(error) = std::fs::remove_file(path) {
                failed += 1;
                tracing::error!(path = %path.display(), error = %error, "failed to remove");
            }
        }
        println!("removed {} file(s)", doomed.len() - failed);
        if failed > 0 {
            bail!("{failed} file(s) could not be removed");
        }
        Ok(())
    }
}

impl SyncArgs {
    fn run(self) -> Result<()> {
        // Adjustment is deliberately not available here. A sidecar is a durable artifact, so
        // baking today's action table into it means a split recorded tomorrow silently invalidates
        // every file on disk — the exact failure the raw-sidecar rule exists to prevent.
        if self.actions.is_some() {
            bail!(
                "sidecars store raw bars, so --actions does not apply here; adjust when reading \
                 them (`bars --actions`, or the engine's own flag)"
            );
        }
        let (config_path, tokens) = split_config_target(self.items)?;
        let acfg = load_analysis_config(config_path.as_deref())?;
        let BarsTokens {
            paths,
            interval: interval_token,
            use_rth,
            fill,
            start: range_start,
            end: range_end,
            ..
        } = classify_with_interval(&tokens)?;
        let use_rth = self.use_rth || use_rth;
        let interval = resolve_interval_or(
            interval_token,
            acfg.bars.interval.as_deref(),
            DEFAULT_SIDECAR_INTERVAL,
        )?;
        let fill = fill || acfg.bars.fill;
        let session = resolve_session(&acfg, use_rth, self.session.as_deref(), self.tz.as_deref())?;
        warn_uneven_interval(interval, &session, use_rth);
        let clock = BarClock::Session(session.clone());
        let start = self.start.clone().or(range_start);
        let end = self.end.clone().or(range_end);
        let (start, end) = parse_bounds(start.as_deref(), end.as_deref(), &session.time_zone())?;

        let by_symbol = tick_sources(&paths, &acfg, "sync")?;

        let stdout = std::io::stdout();
        let mut out = std::io::BufWriter::new(stdout.lock());
        writeln!(
            out,
            "{:<12}{:>12}{:>12}  last",
            "symbol", "appended", "total"
        )?;

        let tz = session.time_zone();
        let total_symbols = by_symbol.len();
        let mut failed = 0usize;
        for (index, (symbol, sources)) in by_symbol.iter().enumerate() {
            if sources.len() > 1 {
                tracing::error!(
                    symbol,
                    count = sources.len(),
                    "refresh needs a single source file per symbol; skipping"
                );
                failed += 1;
                continue;
            }
            let source = &sources[0];
            // Progress on stderr, so a long multi-symbol sweep shows which file it is on while
            // stdout stays a clean summary table that can be piped.
            eprintln!(
                "[{}/{}] {symbol} <- {}",
                index + 1,
                total_symbols,
                source.display()
            );
            let dir = self
                .output
                .clone()
                .or_else(|| source.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from("."));
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("failed to create {}", dir.display()))?;

            if self.force {
                let path = crate::analysis::sidecar::sidecar_path(&dir, symbol, interval, use_rth);
                if path.exists() {
                    std::fs::remove_file(&path)
                        .with_context(|| format!("failed to remove {}", path.display()))?;
                }
            }

            // `tick_sources` already guarantees these are ticks, so the session always filters
            // rows here — but deriving it keeps the one rule in one place rather than relying on
            // that guarantee holding forever.
            let query = scan_query(std::slice::from_ref(source), start, end, use_rth, &session)?;
            match crate::analysis::sidecar::refresh_sidecar(
                source,
                &dir,
                symbol,
                &crate::analysis::sidecar::RefreshSpec {
                    interval,
                    use_rth,
                    clock: &clock,
                    query: &query,
                    fill,
                },
            ) {
                Ok(outcome) => {
                    let last = outcome
                        .last_time
                        .map(|time| format_epoch_tz(time, &tz))
                        .unwrap_or_else(|| "-".to_string());
                    writeln!(
                        out,
                        "{:<12}{:>12}{:>12}  {last}{}",
                        symbol,
                        outcome.appended,
                        outcome.total,
                        if outcome.rebuilt { "  (built)" } else { "" }
                    )?;
                }
                Err(error) => {
                    tracing::error!(symbol, error = %format!("{error:#}"), "refresh failed");
                    failed += 1;
                }
            }
        }
        out.flush()?;
        if failed > 0 {
            bail!("{failed} symbol(s) failed to refresh");
        }
        Ok(())
    }
}

impl BarsArgs {
    fn run(self) -> Result<()> {
        let (config_path, tokens) = split_config_target(self.items)?;
        let acfg = load_analysis_config(config_path.as_deref())?;
        let BarsTokens {
            paths,
            interval: interval_token,
            format,
            use_rth,
            fill,
            start: range_start,
            end: range_end,
        } = classify_with_interval(&tokens)?;
        let use_rth = self.use_rth || use_rth;
        let interval = resolve_interval(interval_token, acfg.bars.interval.as_deref())?;
        let fill = fill || acfg.bars.fill;
        // Resolve the session: its timezone anchors calendar bars, its open anchors intraday
        // buckets, and its window filters ticks only when --use-rth is set.
        let session = resolve_session(&acfg, use_rth, self.session.as_deref(), self.tz.as_deref())?;
        warn_uneven_interval(interval, &session, use_rth);
        let clock = BarClock::Session(session.clone());
        let start = self.start.clone().or(range_start);
        let end = self.end.clone().or(range_end);
        let (start, end) = parse_bounds(start.as_deref(), end.as_deref(), &session.time_zone())?;
        let files = resolve_files(&paths, &acfg)?;

        // Group input files (tick or bar) by the symbol they report, preserving discovery order so
        // a symbol's files feed one resampler as a single ascending stream. Only the header of each
        // file is read here; the heavy scan happens during streaming.
        let mut by_symbol: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for path in &files {
            match file_symbol(path) {
                Ok(symbol) => by_symbol.entry(symbol).or_default().push(path.clone()),
                Err(error) => {
                    tracing::error!(path = %path.display(), error = %format!("{error:#}"), "failed to read")
                }
            }
        }

        let (adjust_mode, actions) = self.actions.resolve()?;
        let tz = session.time_zone();
        let out_dir = self.output.clone().or_else(|| acfg.output_dir.clone());
        let stdout = std::io::stdout();
        let mut out = std::io::BufWriter::new(stdout.lock());

        match format {
            AnalysisFormat::Fwob => {
                let dir = out_dir
                    .as_deref()
                    .context("bars --format fwob requires --output DIR")?;
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("failed to create {}", dir.display()))?;
                // Stream each bucket straight into the bar file so a fine-interval conversion of a
                // whole tick history (e.g. 1s over billions of ticks) keeps bounded memory instead
                // of buffering the entire bar series first.
                if adjust_mode != AdjustmentMode::Raw {
                    // Deliberate one-off export, unlike a `sync` sidecar that other tools pick up
                    // automatically. The user names the file and owns it -- but it freezes today's
                    // action table, so a later split leaves it quietly wrong.
                    tracing::warn!(
                        "writing adjusted bars: this file freezes the current action table, so \
                         regenerate it if a new corporate action is recorded"
                    );
                }
                for (symbol, paths) in &by_symbol {
                    let path = dir.join(format!("{symbol}.fwob"));
                    let mut writer = FrameWriter::create(&path, bar_schema(), symbol)?;
                    let query = scan_query(paths, start, end, use_rth, &session)?;
                    let mut adj = ActionArgs::adjuster(adjust_mode, &actions, symbol, &tz)?;
                    stream_bars(paths, interval, &clock, &query, fill, &mut adj, |bar| {
                        writer.push(|buf| encode_bar(&bar, buf))
                    })?;
                    writer.finish()?;
                }
            }
            AnalysisFormat::Frame(frame) => {
                // Each completed bucket streams a row straight to stdout, so the table fills in
                // bar by bar instead of appearing all at once after the whole file is processed.
                let include_symbol = by_symbol.len() > 1;
                guard_symbol_count(include_symbol, by_symbol.len())?;
                let base = bar_schema();
                let schema = if include_symbol {
                    with_symbol_column(&base)
                } else {
                    base
                };
                let symbols: Vec<String> = by_symbol.keys().cloned().collect();
                let strings: &[String] = if include_symbol { &symbols } else { &[] };
                // On an interactive terminal flush each row so bars appear as their buckets close;
                // when redirected, stay buffered for throughput.
                let autoflush = std::io::stdout().is_terminal();
                let mut stream = FrameStream::new(&schema, strings, frame, autoflush, &mut out)?;
                for (index, (symbol, paths)) in by_symbol.iter().enumerate() {
                    let query = scan_query(paths, start, end, use_rth, &session)?;
                    let mut adj = ActionArgs::adjuster(adjust_mode, &actions, symbol, &tz)?;
                    stream_bars(paths, interval, &clock, &query, fill, &mut adj, |bar| {
                        stream.emit(index, |buf| encode_bar(&bar, buf))
                    })?;
                }
            }
        }
        out.flush()?;
        Ok(())
    }
}

#[derive(Debug, Args)]
#[command(
    override_usage = "mdfwob plot [CONFIG.toml] [PATHS_OR_SYMBOLS...] [INTERVAL] [START..END] [OPTIONS]"
)]
#[command(after_help = concat!("Tokens (case-sensitive, any order):
  paths/symbols: a tick or bar FILE.fwob, a DIR, or a bare SYMBOL (resolved under output_dir)
  interval: e.g. 30s, 5m, 1h, 1d, 1w, 1mo, 1y (default 1d; tick files resample to it, bar files re-resample to it)
  indicator specs: sma:N ema:N dema:N (on price); vsma:N vema:N vdema:N (on volume); rsi:N ret:log ret:simple vol:N (own panel)
  volume: add a volume panel below the candles (same as --volume; implied by vsma/vema/vdema)
  session: rth (keep only regular-trading-hours ticks)
  fill: forward-fill empty intervals within a session
  time range: START..END (either side optional), e.g. 2024-01-01..2026-01-01 or ..2026-01-01
              bare dates/times use the exchange tz; add Z or +/-HH for an absolute instant",
    indicator_guide!(),
    "\n\nWith no indicator specs, a default sma:20 overlay is drawn. By default the chart is written
to the console as a Sixel image (renders inline in Windows Terminal, WezTerm, xterm, iTerm2, ...).
Pass --output to write a file instead: a .png (default) or a .six/.sixel raw Sixel dump."))]
struct PlotArgs {
    #[command(flatten)]
    actions: ActionArgs,
    /// Window start. Bare dates/times use the exchange tz; add Z or +/-HH for an absolute
    /// instant. Overrides the start side of a START..END token.
    #[arg(long)]
    start: Option<String>,
    /// Window end (a bare date is inclusive of the whole local day). Overrides a START..END token.
    #[arg(long)]
    end: Option<String>,
    /// Keep only regular-trading-hours ticks.
    #[arg(long = "use-rth")]
    use_rth: bool,
    /// Override the session window (HH:MM-HH:MM). Default 09:30-16:00 (rth) / 04:00-20:00.
    #[arg(long)]
    session: Option<String>,
    /// Override the session timezone (IANA name). Default America/New_York.
    #[arg(long)]
    tz: Option<String>,
    /// Write the chart to a file (.png, or .six/.sixel for a raw Sixel dump) instead of the
    /// console. Requires a single resolved symbol.
    #[arg(long, short = 'o')]
    output: Option<PathBuf>,
    /// Image width in pixels.
    #[arg(long, default_value_t = crate::analysis::plot::DEFAULT_WIDTH)]
    width: u32,
    /// Image height in pixels.
    #[arg(long, default_value_t = crate::analysis::plot::DEFAULT_HEIGHT)]
    height: u32,
    /// Add a volume panel below the candles (same as the positional `volume` token).
    #[arg(long)]
    volume: bool,
    #[arg(value_name = "ITEM", num_args = 0..)]
    items: Vec<String>,
}

impl PlotArgs {
    fn run(self) -> Result<()> {
        let (config_path, tokens) = split_config_target(self.items)?;
        let acfg = load_analysis_config(config_path.as_deref())?;
        // A bare `volume` token toggles the volume panel (like `rth`/`fill`); pull it out before
        // token classification so it is not mistaken for a symbol.
        let mut volume = self.volume;
        let tokens: Vec<String> = tokens
            .into_iter()
            .filter(|token| {
                if token == VOLUME_TOKEN {
                    volume = true;
                    false
                } else {
                    true
                }
            })
            .collect();
        // `plot` shares `calc`'s token grammar so it accepts the same indicator specs.
        let CalcTokens {
            paths,
            interval: interval_token,
            specs,
            format,
            use_rth,
            fill,
            start: range_start,
            end: range_end,
        } = classify_calc(&tokens)?;
        // `plot` renders an image; a table/csv/fwob format token is meaningless here.
        if format != AnalysisFormat::default() {
            bail!("plot does not take an output format token; use --output to write a file");
        }
        let use_rth = self.use_rth || use_rth;
        let interval = resolve_interval(interval_token, acfg.bars.interval.as_deref())?;
        let fill = fill || acfg.bars.fill;
        let session = resolve_session(&acfg, use_rth, self.session.as_deref(), self.tz.as_deref())?;
        warn_uneven_interval(interval, &session, use_rth);
        let clock = BarClock::Session(session.clone());
        let start = self.start.clone().or(range_start);
        let end = self.end.clone().or(range_end);
        let (start, end) = parse_bounds(start.as_deref(), end.as_deref(), &session.time_zone())?;
        let files = resolve_files(&paths, &acfg)?;
        let (adjust_mode, actions) = self.actions.resolve()?;
        let tz = session.time_zone();

        // Accept both tick files and pre-aggregated bar files: both stream through the resampler at
        // the requested interval, so a bar file honors the interval (e.g. plotting a 1s bar file at
        // 1m aggregates it into 1m candles instead of drawing degenerate one-second dots). Group the
        // resulting bars by symbol.
        let mut groups: BTreeMap<String, Vec<Bar>> = BTreeMap::new();
        for path in &files {
            let result = (|| -> Result<(String, Vec<Bar>)> {
                let symbol = file_symbol(path)?;
                let mut bars = Vec::new();
                let mut adj = ActionArgs::adjuster(adjust_mode, &actions, &symbol, &tz)?;
                let query = scan_query(std::slice::from_ref(path), start, end, use_rth, &session)?;
                stream_bars(
                    std::slice::from_ref(path),
                    interval,
                    &clock,
                    &query,
                    fill,
                    &mut adj,
                    |bar| {
                        bars.push(bar);
                        Ok(())
                    },
                )?;
                Ok((symbol, bars))
            })();
            match result {
                Ok((symbol, mut bars)) => groups.entry(symbol).or_default().append(&mut bars),
                Err(error) => {
                    tracing::error!(path = %path.display(), error = %format!("{error:#}"), "failed to read")
                }
            }
        }
        if groups.is_empty() {
            bail!("no plottable inputs resolved");
        }
        if self.output.is_some() && groups.len() > 1 {
            bail!(
                "plot --output writes a single chart, but {} symbols resolved; narrow the selection",
                groups.len()
            );
        }

        let stdout = std::io::stdout();
        for (symbol, mut bars) in groups {
            // A symbol may span several files; keep the merged bars ascending for rendering and
            // for the indicator computations that assume ordered input.
            bars.sort_by_key(|bar| bar.time);
            if bars.is_empty() {
                tracing::warn!(symbol = %symbol, "no bars in range; nothing to plot");
                continue;
            }

            // Routed in core (sma/ema overlay the price panel, vsma/vema the volume panel, the
            // rest get their own), so this chart and the MCP server's are laid out identically.
            let layout = layout_series(&bars, &specs, volume)?;
            let title = layout.title(&symbol, &interval.label());

            let opts = PlotOptions {
                width: self.width,
                height: self.height,
                title,
                // Label the axis in the same session tz the bars were anchored to.
                tz: session.time_zone(),
                overlays: layout.overlays,
                panels: layout.panels,
                volume: layout.volume,
                volume_overlays: layout.volume_overlays,
            };
            let canvas = render(&bars, &opts);
            match &self.output {
                Some(path) => {
                    write_chart_file(&canvas, path)?;
                    tracing::info!(path = %path.display(), candles = bars.len(), "wrote chart");
                }
                None => {
                    let mut lock = stdout.lock();
                    lock.write_all(canvas.to_sixel().as_bytes())?;
                    lock.flush()?;
                }
            }
        }
        Ok(())
    }
}

/// Writes a rendered [`Canvas`] to `path`, choosing the encoding from the extension: `.six`/`.sixel`
/// dumps the raw Sixel escape sequence, anything else (including `.png`) writes an indexed PNG.
fn write_chart_file(canvas: &Canvas, path: &Path) -> Result<()> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("six") | Some("sixel") => std::fs::write(path, canvas.to_sixel())
            .with_context(|| format!("failed to write {}", path.display())),
        _ => canvas.write_png(path),
    }
}

/// Builds the scan query for one symbol's sources.
///
/// Built **per symbol** rather than once per invocation, because one command can span both kinds:
/// the session filters rows for ticks and must not for bars, whose timestamps are bucket starts.
/// Sharing a single query across a mixed batch silently empties the bar half of it.
fn scan_query(
    paths: &[PathBuf],
    start: Option<u32>,
    end: Option<u32>,
    use_rth: bool,
    session: &Session,
) -> Result<TickQuery> {
    Ok(TickQuery {
        start,
        end,
        session: session_row_filter(paths, use_rth, session)?,
    })
}

/// Streams a symbol's bars through [`stream_symbol_bars`], scaling each one on the way out.
///
/// The assembly itself lives in `mdfwob-core` so every consumer shares it; only the adjustment is
/// this crate's, since a consumer that materializes the series adjusts afterwards instead.
pub(crate) fn stream_bars(
    paths: &[PathBuf],
    interval: Interval,
    clock: &BarClock,
    query: &TickQuery,
    fill: bool,
    adjuster: &mut Adjuster,
    mut sink: impl FnMut(Bar) -> Result<()>,
) -> Result<()> {
    stream_symbol_bars(
        BarStream::new(paths, interval, clock, query).fill(fill),
        |mut bar| {
            adjuster.apply(&mut bar);
            sink(bar)
        },
    )
}

/// Warns when a sub-day interval does not evenly divide the active trading session (RTH or
/// extended hours). Since intraday buckets are anchored to the session open, an interval that
/// tiles the session yields equal-width bars; otherwise the session's last bar is shorter than the
/// rest. Day-and-larger intervals are calendar-anchored and never warn.
fn warn_uneven_interval(interval: Interval, session: &Session, use_rth: bool) {
    let Granularity::SubDay(width) = interval.granularity() else {
        return;
    };
    let length = session.length_seconds();
    if width == 0 || length.is_multiple_of(width) {
        return;
    }
    let kind = if use_rth { "RTH" } else { "extended-hours" };
    tracing::warn!(
        "interval {} does not evenly divide the {kind} session ({}); the last bar of each session will be shorter than the rest",
        interval.label(),
        fmt_session_len(length)
    );
}

/// Formats a session length in seconds as a compact `HhMm` label (e.g. `6h30m`, `16h`).
fn fmt_session_len(seconds: u32) -> String {
    let minutes = seconds / 60;
    let (hours, mins) = (minutes / 60, minutes % 60);
    match (hours, mins) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h{m}m"),
    }
}

#[derive(Debug, Args)]
#[command(
    override_usage = "mdfwob calc [CONFIG.toml] [PATHS_OR_SYMBOLS...] [INTERVAL] SPEC... [START..END] [FORMAT] [OPTIONS]"
)]
#[command(after_help = concat!("Tokens (case-sensitive, any order):
  paths/symbols: a tick or bar FILE.fwob, a DIR, or a bare SYMBOL (resolved under output_dir)
  indicator specs: sma:N ema:N dema:N vsma:N vema:N vdema:N rsi:N ret:log ret:simple vol:N
  interval: e.g. 5m, 1h, 1d (default 1d; tick and bar inputs both resample/re-resample to it)
  formats: table (default), csv, md, jsonl, raw, hex, fwob
  session: rth (keep only regular-trading-hours ticks)
  fill: forward-fill empty intervals within a session
  time range: START..END (either side optional), e.g. 2024-01-01..2026-01-01 or ..2026-01-01
              bare dates/times use the exchange tz; add Z or +/-HH for an absolute instant",
    indicator_guide!()))]
struct CalcArgs {
    #[command(flatten)]
    actions: ActionArgs,
    /// Window start. Bare dates/times use the exchange tz; add Z or +/-HH for an absolute
    /// instant. Overrides the start side of a START..END token.
    #[arg(long)]
    start: Option<String>,
    /// Window end (a bare date is inclusive of the whole local day). Overrides a START..END token.
    #[arg(long)]
    end: Option<String>,
    /// Keep only regular-trading-hours ticks.
    #[arg(long = "use-rth")]
    use_rth: bool,
    /// Override the session window (HH:MM-HH:MM). Default 09:30-16:00 (rth) / 04:00-20:00.
    #[arg(long)]
    session: Option<String>,
    /// Override the session timezone (IANA name). Default America/New_York.
    #[arg(long)]
    tz: Option<String>,
    #[arg(long)]
    output: Option<PathBuf>,
    /// Print a per-column summary footer as colored TOML: a `[summary.price]` block (drawdown,
    /// CAGR), `n/mean/min/max/last` per indicator, and — for a `ret:log`/`ret:simple` column — a
    /// fitted-normal block (mean, stdev, skew, excess kurtosis, quartiles, Jarque-Bera, annualized
    /// return/vol, Sharpe) plus a `[.character]` read (trend/volatility/tails/regime/...).
    #[arg(long)]
    summary: bool,
    /// Override the summary's annualization factor (periods per year). Default: derived from the
    /// data's own bar frequency (returns / calendar-years), so daily/weekly/intraday all annualize
    /// correctly without assuming 252.
    #[arg(long = "periods-per-year")]
    periods_per_year: Option<f64>,
    #[arg(value_name = "ITEM", num_args = 0..)]
    items: Vec<String>,
}

impl CalcArgs {
    fn run(self) -> Result<()> {
        let (config_path, tokens) = split_config_target(self.items)?;
        let acfg = load_analysis_config(config_path.as_deref())?;
        let CalcTokens {
            paths,
            interval: interval_token,
            specs: spec_tokens,
            format,
            use_rth,
            fill,
            start: range_start,
            end: range_end,
        } = classify_calc(&tokens)?;
        let use_rth = self.use_rth || use_rth;
        if spec_tokens.is_empty() {
            bail!("calc requires at least one indicator spec (e.g. sma:20, ret:log, vol:20)");
        }
        // Like `bars`/`plot`, default to 1d when neither a token nor a config value is given; tick
        // and bar inputs alike resample/re-resample to it.
        let interval = resolve_interval(interval_token, acfg.calc.interval.as_deref())?;
        let fill = fill || acfg.calc.fill;
        let session = resolve_session(&acfg, use_rth, self.session.as_deref(), self.tz.as_deref())?;
        warn_uneven_interval(interval, &session, use_rth);
        let clock = BarClock::Session(session.clone());
        let start = self.start.clone().or(range_start);
        let end = self.end.clone().or(range_end);
        let (start, end) = parse_bounds(start.as_deref(), end.as_deref(), &session.time_zone())?;
        let files = resolve_files(&paths, &acfg)?;

        // Group input files by the symbol they report (header only), preserving discovery order so a
        // symbol's files feed one resampler as a single ascending stream (mirrors `bars`). Each
        // symbol is then processed and emitted on its own, so rows appear as their bars close and
        // only one symbol's state is live at a time.
        let mut by_symbol: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for path in &files {
            match file_symbol(path) {
                Ok(symbol) => by_symbol.entry(symbol).or_default().push(path.clone()),
                Err(error) => {
                    tracing::error!(path = %path.display(), error = %format!("{error:#}"), "failed to read")
                }
            }
        }

        // Column names and precisions are identical across symbols (same specs), so derive the
        // shared schema once; the stateful streaming indicators are re-created per symbol.
        let meta = build_streaming_indicators(&spec_tokens)?;
        let names: Vec<String> = meta.iter().map(|i| i.name()).collect();
        let decimals: Vec<u8> = meta.iter().map(|i| i.decimals()).collect();
        drop(meta);

        let (adjust_mode, actions) = self.actions.resolve()?;
        let tz = session.time_zone();
        let out_dir = self.output.clone().or_else(|| acfg.output_dir.clone());
        match format {
            AnalysisFormat::Fwob => {
                let dir = out_dir
                    .as_deref()
                    .context("calc --format fwob requires --output DIR")?;
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("failed to create {}", dir.display()))?;
                for (symbol, paths) in &by_symbol {
                    let mut indicators = build_streaming_indicators(&spec_tokens)?;
                    let path = dir.join(format!("{symbol}.fwob"));
                    let mut writer =
                        FrameWriter::create(&path, calc_schema(&names, &decimals)?, symbol)?;
                    let mut adj = Adjuster::default();
                    let query = scan_query(paths, start, end, use_rth, &session)?;
                    stream_bars(paths, interval, &clock, &query, fill, &mut adj, |bar| {
                        let values: Vec<Option<f64>> =
                            indicators.iter_mut().map(|i| i.update(&bar)).collect();
                        writer.push(|buf| {
                            encode_calc_row(bar.time, bar.close, &values, &decimals, buf)
                        })
                    })?;
                    writer.finish()?;
                }
            }
            AnalysisFormat::Frame(frame) => {
                let include_symbol = by_symbol.len() > 1;
                guard_symbol_count(include_symbol, by_symbol.len())?;
                let base = calc_schema(&names, &decimals)?;
                let schema = if include_symbol {
                    with_symbol_column(&base)
                } else {
                    base
                };
                let symbols: Vec<String> = by_symbol.keys().cloned().collect();
                let strings: &[String] = if include_symbol { &symbols } else { &[] };
                let stdout = std::io::stdout();
                let mut out = std::io::BufWriter::new(stdout.lock());
                // On an interactive terminal flush each row so it appears the moment its bar closes;
                // when redirected, stay buffered for throughput.
                let autoflush = std::io::stdout().is_terminal();
                // The summary footer is a colored-TOML block (table/markdown only); color it only on
                // a terminal, honoring NO_COLOR — the same rule `fwob inspect` uses.
                let show_summary =
                    self.summary && matches!(frame, FrameFormat::Table | FrameFormat::Markdown);
                let color =
                    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
                let summary_columns: Vec<SummaryColumn> = names
                    .iter()
                    .zip(&decimals)
                    .map(|(name, decimals)| SummaryColumn {
                        name: name.clone(),
                        decimals: *decimals,
                    })
                    .collect();
                let mut collectors: Vec<(String, SummaryCollector)> = Vec::new();
                {
                    let mut stream =
                        FrameStream::new(&schema, strings, frame, autoflush, &mut out)?;
                    for (index, (symbol, paths)) in by_symbol.iter().enumerate() {
                        let mut indicators = build_streaming_indicators(&spec_tokens)?;
                        let mut collector =
                            show_summary.then(|| SummaryCollector::new(&summary_columns));
                        let query = scan_query(paths, start, end, use_rth, &session)?;
                        let mut adj = ActionArgs::adjuster(adjust_mode, &actions, symbol, &tz)?;
                        stream_bars(paths, interval, &clock, &query, fill, &mut adj, |bar| {
                            let values: Vec<Option<f64>> =
                                indicators.iter_mut().map(|i| i.update(&bar)).collect();
                            stream.emit(index, |buf| {
                                encode_calc_row(bar.time, bar.close, &values, &decimals, buf)
                            })?;
                            if let Some(collector) = collector.as_mut() {
                                collector.push_row(bar.time, bar.close, &values);
                            }
                            Ok(())
                        })?;
                        if let Some(collector) = collector {
                            collectors.push((symbol.clone(), collector));
                        }
                    }
                }
                // Colored-TOML summary footers after all rows, one `[summary]` block per symbol.
                for (symbol, collector) in &collectors {
                    let base = if include_symbol {
                        format!("{symbol}.summary")
                    } else {
                        "summary".to_string()
                    };
                    writeln!(out)?;
                    collector.render(&mut out, color, &base, self.periods_per_year)?;
                }
                out.flush()?;
            }
        }
        Ok(())
    }
}

/// Builds a fresh set of stateful [`StreamingIndicator`]s from validated spec tokens.
fn build_streaming_indicators(specs: &[String]) -> Result<Vec<Box<dyn StreamingIndicator>>> {
    specs
        .iter()
        .map(|spec| parse_streaming_spec(spec).expect("spec token validated during parsing"))
        .collect()
}

// ---- analysis CLI helpers ----------------------------------------------------

pub(crate) fn load_analysis_config(path: Option<&Path>) -> Result<AnalysisConfig> {
    match path {
        Some(path) => Ok(Config::read(path)
            .with_context(|| format!("failed to read config {}", path.display()))?
            .analysis),
        None => Ok(AnalysisConfig::default()),
    }
}

/// The positional `rth` token enables regular-trading-hours filtering, mirroring
/// the `--use-rth` flag (either turns it on).
const RTH_TOKEN: &str = "rth";

/// The positional `fill` token forward-fills empty intervals with flat bars (`bars`/`calc`).
const FILL_TOKEN: &str = "fill";

/// The positional `volume` token toggles the volume panel (`plot`).
const VOLUME_TOKEN: &str = "volume";

struct StatTokens {
    paths: Vec<String>,
    format: AnalysisFormat,
    use_rth: bool,
    start: Option<String>,
    end: Option<String>,
}

fn classify_paths_format(tokens: &[String]) -> Result<StatTokens> {
    let mut paths = Vec::new();
    let mut format = None;
    let mut use_rth = false;
    let mut range = None;
    for token in tokens {
        if token == RTH_TOKEN {
            use_rth = true;
        } else if let Some(parsed) = parse_range_token(token) {
            if range.replace(parsed).is_some() {
                bail!("multiple time-range tokens given");
            }
        } else if let Some(parsed) = AnalysisFormat::parse(token) {
            if format.replace(parsed).is_some() {
                bail!("multiple output format tokens given");
            }
        } else {
            paths.push(token.clone());
        }
    }
    let (start, end) = range.unwrap_or((None, None));
    Ok(StatTokens {
        paths,
        format: format.unwrap_or_default(),
        use_rth,
        start,
        end,
    })
}

struct BarsTokens {
    paths: Vec<String>,
    interval: Option<Interval>,
    format: AnalysisFormat,
    use_rth: bool,
    fill: bool,
    start: Option<String>,
    end: Option<String>,
}

fn classify_with_interval(tokens: &[String]) -> Result<BarsTokens> {
    let mut paths = Vec::new();
    let mut interval = None;
    let mut format = None;
    let mut use_rth = false;
    let mut fill = false;
    let mut range = None;
    for token in tokens {
        if token == RTH_TOKEN {
            use_rth = true;
        } else if token == FILL_TOKEN {
            fill = true;
        } else if let Some(parsed) = parse_range_token(token) {
            if range.replace(parsed).is_some() {
                bail!("multiple time-range tokens given");
            }
        } else if let Some(parsed) = Interval::parse(token) {
            if interval.replace(parsed?).is_some() {
                bail!("multiple interval tokens given");
            }
        } else if let Some(parsed) = AnalysisFormat::parse(token) {
            if format.replace(parsed).is_some() {
                bail!("multiple output format tokens given");
            }
        } else {
            paths.push(token.clone());
        }
    }
    let (start, end) = range.unwrap_or((None, None));
    Ok(BarsTokens {
        paths,
        interval,
        format: format.unwrap_or_default(),
        use_rth,
        fill,
        start,
        end,
    })
}

struct CalcTokens {
    paths: Vec<String>,
    interval: Option<Interval>,
    specs: Vec<String>,
    format: AnalysisFormat,
    use_rth: bool,
    fill: bool,
    start: Option<String>,
    end: Option<String>,
}

fn classify_calc(tokens: &[String]) -> Result<CalcTokens> {
    let mut paths = Vec::new();
    let mut interval = None;
    let mut specs = Vec::new();
    let mut format = None;
    let mut use_rth = false;
    let mut fill = false;
    let mut range = None;
    for token in tokens {
        if token == RTH_TOKEN {
            use_rth = true;
        } else if token == FILL_TOKEN {
            fill = true;
        } else if let Some(parsed) = parse_range_token(token) {
            if range.replace(parsed).is_some() {
                bail!("multiple time-range tokens given");
            }
        } else if let Some(parsed) = Interval::parse(token) {
            if interval.replace(parsed?).is_some() {
                bail!("multiple interval tokens given");
            }
        } else if let Some(parsed) = parse_spec(token) {
            parsed?; // validate now; rebuilt per symbol later
            specs.push(token.clone());
        } else if let Some(parsed) = AnalysisFormat::parse(token) {
            if format.replace(parsed).is_some() {
                bail!("multiple output format tokens given");
            }
        } else {
            paths.push(token.clone());
        }
    }
    let (start, end) = range.unwrap_or((None, None));
    Ok(CalcTokens {
        paths,
        interval,
        specs,
        format: format.unwrap_or_default(),
        use_rth,
        fill,
        start,
        end,
    })
}

fn resolve_interval(token: Option<Interval>, config: Option<&str>) -> Result<Interval> {
    resolve_interval_or(token, config, DEFAULT_INTERVAL)
}

/// Interval a command reads at, falling back to `default` when neither a token nor config says.
fn resolve_interval_or(
    token: Option<Interval>,
    config: Option<&str>,
    default: &str,
) -> Result<Interval> {
    if let Some(interval) = token {
        return Ok(interval);
    }
    if let Some(text) = config {
        return Interval::parse(text)
            .with_context(|| format!("invalid interval in config: {text:?}"))?
            .with_context(|| format!("invalid interval in config: {text:?}"));
    }
    Interval::parse(default)
        .with_context(|| format!("{default:?} is interval-shaped"))?
        .with_context(|| format!("{default:?} is a valid interval"))
}

pub(crate) fn resolve_session(
    acfg: &AnalysisConfig,
    use_rth: bool,
    session_override: Option<&str>,
    tz_override: Option<&str>,
) -> Result<Session> {
    if session_override.is_none() && tz_override.is_none() {
        return acfg.session(use_rth);
    }
    let base = if use_rth { &acfg.rth } else { &acfg.extended };
    let tz = tz_override.unwrap_or(&base.tz);
    let default_hours = if use_rth {
        DEFAULT_RTH_HOURS
    } else {
        DEFAULT_EXTENDED_HOURS
    };
    let hours = match session_override {
        Some(hours) => hours,
        None if !base.hours.trim().is_empty() => base.hours.as_str(),
        None => default_hours,
    };
    Session::new(tz, hours)
}

pub(crate) fn parse_bounds(
    start: Option<&str>,
    end: Option<&str>,
    tz: &jiff::tz::TimeZone,
) -> Result<(Option<u32>, Option<u32>)> {
    let start = start.map(|s| parse_time_bound(s, false, tz)).transpose()?;
    let end = end.map(|s| parse_time_bound(s, true, tz)).transpose()?;
    Ok((start, end))
}

/// Parses a `--start`/`--end` (or range-token) bound into a UTC epoch second.
///
/// A value carrying an explicit UTC offset or `Z` is an absolute instant; a bare local date-time
/// (`2026-01-01T09:30:00`) or a bare date (`2026-01-01`) is interpreted in the exchange timezone
/// `tz`, which is far less surprising for exchange data than UTC. A bare *end* date is inclusive,
/// expanding to the very end of that local day.
pub(crate) fn parse_time_bound(value: &str, is_end: bool, tz: &jiff::tz::TimeZone) -> Result<u32> {
    use jiff::{Timestamp, civil};

    let to_u32 = |secs: i64| {
        u32::try_from(secs).map_err(|_| anyhow::anyhow!("time {value:?} is out of range"))
    };

    // Absolute instant: carries a `Z` or numeric UTC offset.
    if let Ok(ts) = value.parse::<Timestamp>() {
        return to_u32(ts.as_second());
    }
    // A bare integer (optionally comma-grouped, e.g. `1,778,078,433`) is a raw Unix epoch second /
    // FWOB key — an exact instant, so an end value is not expanded like a bare date.
    if let Some(epoch) = parse_epoch_seconds(value) {
        return to_u32(epoch);
    }
    // Bare date (no time component): exchange-tz midnight; an end date includes the whole local
    // day. Checked before DateTime because jiff's DateTime parser also accepts a bare date.
    if !value.contains(':')
        && let Ok(date) = value.parse::<civil::Date>()
    {
        let day = if is_end { date.tomorrow()? } else { date };
        let secs = day.to_zoned_datetime(tz.clone())?.timestamp().as_second() - i64::from(is_end);
        return to_u32(secs);
    }
    // Local date-time without an offset: interpret in the exchange timezone.
    if let Ok(dt) = value.parse::<civil::DateTime>() {
        return to_u32(dt.to_zoned_datetime(tz.clone())?.timestamp().as_second());
    }
    bail!(
        "invalid date/time {value:?} (use YYYY-MM-DD, a local date-time, an RFC3339 instant, or a \
         Unix epoch second like 1778078433)"
    )
}

/// True when `value` parses as some date/datetime/instant or a bare epoch second — used to tell a
/// `START..END` range token apart from a path like `..\AAPL.fwob`. Timezone-free; the actual
/// conversion is deferred.
fn looks_like_bound(value: &str) -> bool {
    parse_epoch_seconds(value).is_some()
        || value.parse::<jiff::Timestamp>().is_ok()
        || value.parse::<jiff::civil::DateTime>().is_ok()
        || value.parse::<jiff::civil::Date>().is_ok()
}

/// Parses a `START..END` range token (either side optional, e.g. `2024-01-01T12:00:00Z..2026-01-01`
/// or `..2026-01-01`) into raw bound strings. Returns `None` when the token is not range-shaped, so
/// it falls through to path/symbol handling (e.g. a relative path `..\AAPL.fwob`). Each present
/// side must look like a date/time; conversion to epochs happens later in [`parse_bounds`].
fn parse_range_token(token: &str) -> Option<(Option<String>, Option<String>)> {
    let (lhs, rhs) = token.split_once("..")?;
    if lhs.is_empty() && rhs.is_empty() {
        return None;
    }
    if !lhs.is_empty() && !looks_like_bound(lhs) {
        return None;
    }
    if !rhs.is_empty() && !looks_like_bound(rhs) {
        return None;
    }
    Some((
        (!lhs.is_empty()).then(|| lhs.to_owned()),
        (!rhs.is_empty()).then(|| rhs.to_owned()),
    ))
}

pub(crate) fn analysis_output_dir(acfg: &AnalysisConfig) -> PathBuf {
    acfg.output_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("."))
}

fn resolve_files(paths: &[String], acfg: &AnalysisConfig) -> Result<Vec<PathBuf>> {
    let tokens = if paths.is_empty() && !acfg.symbols.is_empty() {
        acfg.symbols.clone()
    } else {
        paths.to_vec()
    };
    discover_inputs(&tokens, &analysis_output_dir(acfg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderKind;

    fn ny() -> jiff::tz::TimeZone {
        jiff::tz::TimeZone::get("America/New_York").unwrap()
    }

    fn epoch(rfc3339: &str) -> u32 {
        rfc3339.parse::<jiff::Timestamp>().unwrap().as_second() as u32
    }

    #[test]
    fn bare_dates_and_times_use_the_exchange_timezone() {
        let tz = ny();
        // Bare date -> exchange-tz midnight (winter ET = UTC-5).
        assert_eq!(
            parse_time_bound("2026-01-01", false, &tz).unwrap(),
            epoch("2026-01-01T05:00:00Z")
        );
        // Bare end date is inclusive of the whole local day (next ET midnight minus one second).
        assert_eq!(
            parse_time_bound("2026-01-01", true, &tz).unwrap(),
            epoch("2026-01-02T05:00:00Z") - 1
        );
        // Bare local date-time -> interpreted in the exchange tz.
        assert_eq!(
            parse_time_bound("2026-01-01T09:30:00", false, &tz).unwrap(),
            epoch("2026-01-01T14:30:00Z")
        );
        // An explicit Z / offset is absolute, regardless of the exchange tz.
        assert_eq!(
            parse_time_bound("2026-01-01T05:00:00Z", false, &tz).unwrap(),
            epoch("2026-01-01T05:00:00Z")
        );
        assert_eq!(
            parse_time_bound("2026-01-01T00:00:00-05:00", false, &tz).unwrap(),
            epoch("2026-01-01T05:00:00Z")
        );
    }

    #[test]
    fn bare_epoch_bounds_accept_optional_commas() {
        let tz = ny();
        let plain = parse_time_bound("1778078433", false, &tz).unwrap();
        assert_eq!(plain, 1_778_078_433);
        // Thousands separators are accepted and yield the same exact key.
        assert_eq!(
            parse_time_bound("1,778,078,433", false, &tz).unwrap(),
            plain
        );
        assert_eq!(plain, epoch("2026-05-06T14:40:33Z"));
        // An epoch is exact: the `is_end` flag does not expand it like a bare date.
        assert_eq!(parse_time_bound("1778078433", true, &tz).unwrap(), plain);
    }

    #[test]
    fn range_token_parses_either_side_and_ignores_paths() {
        assert_eq!(
            parse_range_token("2024-01-01T12:00:00Z..2026-01-01"),
            Some((
                Some("2024-01-01T12:00:00Z".to_owned()),
                Some("2026-01-01".to_owned())
            ))
        );
        assert_eq!(
            parse_range_token("..2026-01-01"),
            Some((None, Some("2026-01-01".to_owned())))
        );
        assert_eq!(
            parse_range_token("2024-01-01.."),
            Some((Some("2024-01-01".to_owned()), None))
        );
        // Epoch-second ranges, with and without thousands separators.
        assert_eq!(
            parse_range_token("1778078433..1778086276"),
            Some((Some("1778078433".to_owned()), Some("1778086276".to_owned())))
        );
        assert_eq!(
            parse_range_token("1,778,078,433..1,778,086,276"),
            Some((
                Some("1,778,078,433".to_owned()),
                Some("1,778,086,276".to_owned())
            ))
        );
        assert_eq!(
            parse_range_token("1778078433.."),
            Some((Some("1778078433".to_owned()), None))
        );
        // Not range-shaped: a relative path, a plain symbol, or a bare `..`.
        assert_eq!(parse_range_token(r"..\AAPL.fwob"), None);
        assert_eq!(parse_range_token("../data/AAPL.fwob"), None);
        assert_eq!(parse_range_token("AAPL"), None);
        assert_eq!(parse_range_token(".."), None);
    }

    #[test]
    fn interval_defaults_to_one_day() {
        assert_eq!(resolve_interval(None, None).unwrap().label(), "1d");
        // `sync`/`unsync` materialize rather than display, so they keep the finer default.
        assert_eq!(
            resolve_interval_or(None, None, DEFAULT_SIDECAR_INTERVAL)
                .unwrap()
                .label(),
            "1m"
        );
        // An explicit token still wins over either default.
        let token = Interval::parse("1h").unwrap().unwrap();
        assert_eq!(
            resolve_interval_or(Some(token), None, DEFAULT_SIDECAR_INTERVAL)
                .unwrap()
                .label(),
            "1h"
        );
        // A config value still wins over the default.
        assert_eq!(resolve_interval(None, Some("5m")).unwrap().label(), "5m");
    }

    #[test]
    fn provider_override_is_a_positional_token_only() {
        assert!(Cli::try_parse_from(["mdfwob", "download", "--provider", "databento"]).is_err());

        let cli = Cli::try_parse_from(["mdfwob", "download", "databento", "AAPL"]).unwrap();
        let Command::Download(args) = cli.command else {
            panic!("expected download command");
        };
        let (_, items) = split_config_target(args.items).unwrap();
        let parsed = parse_tokens(&items).unwrap();
        assert_eq!(parsed.provider, Some(ProviderKind::Databento));
        assert_eq!(parsed.symbols, ["AAPL"]);
    }

    #[test]
    fn request_interval_is_accepted_as_an_ad_hoc_override() {
        let cli = Cli::try_parse_from([
            "mdfwob",
            "download",
            "SPCX",
            "--request-interval-ms",
            "1000",
        ])
        .unwrap();
        let Command::Download(args) = cli.command else {
            panic!("expected download command");
        };

        assert_eq!(args.request_interval_ms, Some(1_000));
        assert_eq!(args.items, ["SPCX"]);
    }

    #[test]
    fn retry_interval_is_accepted_as_an_ad_hoc_override() {
        let cli =
            Cli::try_parse_from(["mdfwob", "download", "SPCX", "--retry-interval-ms", "5000"])
                .unwrap();
        let Command::Download(args) = cli.command else {
            panic!("expected download command");
        };

        assert_eq!(args.retry_interval_ms, Some(5_000));
        assert_eq!(args.items, ["SPCX"]);
    }

    #[test]
    fn commit_interval_is_accepted_as_an_ad_hoc_override() {
        for (value, expected) in [("-1", -1), ("0", 0), ("120", 120)] {
            let cli = Cli::try_parse_from([
                "mdfwob",
                "download",
                "SPCX",
                "--commit-interval-seconds",
                value,
            ])
            .unwrap();
            let Command::Download(args) = cli.command else {
                panic!("expected download command");
            };
            assert_eq!(args.commit_interval_seconds, Some(expected));
        }
    }

    #[test]
    fn plot_defaults_to_console_hd_and_accepts_overrides() {
        // Defaults: 1920x1080, no volume, no output file (console Sixel).
        let cli = Cli::try_parse_from(["mdfwob", "plot", "AAPL"]).unwrap();
        let Command::Plot(args) = cli.command else {
            panic!("expected plot command");
        };
        assert_eq!(args.width, 1920);
        assert_eq!(args.height, 1080);
        assert!(!args.volume);
        assert!(args.output.is_none());
        assert_eq!(args.items, ["AAPL"]);

        // An explicit file, dimensions, indicator specs, and volume flag override the defaults.
        let cli = Cli::try_parse_from([
            "mdfwob",
            "plot",
            "AAPL",
            "1d",
            "sma:50",
            "rsi:14",
            "-o",
            "chart.png",
            "--width",
            "3840",
            "--height",
            "2160",
            "--volume",
        ])
        .unwrap();
        let Command::Plot(args) = cli.command else {
            panic!("expected plot command");
        };
        assert_eq!(args.width, 3840);
        assert_eq!(args.height, 2160);
        assert!(args.volume);
        assert_eq!(args.output.as_deref(), Some(Path::new("chart.png")));
        assert_eq!(args.items, ["AAPL", "1d", "sma:50", "rsi:14"]);
    }

    #[test]
    fn plot_accepts_volume_as_a_positional_token() {
        let cli = Cli::try_parse_from(["mdfwob", "plot", "AAPL", "volume"]).unwrap();
        let Command::Plot(args) = cli.command else {
            panic!("expected plot command");
        };
        // The token stays in `items`; run() strips it. The flag itself defaults off here.
        assert!(!args.volume);
        assert_eq!(args.items, ["AAPL", "volume"]);
    }

    #[test]
    fn reconnect_timeout_is_accepted_as_an_ibkr_override() {
        for (value, expected) in [("-1", -1), ("0", 0), ("1234", 1234)] {
            let cli = Cli::try_parse_from([
                "mdfwob",
                "download",
                "SPCX",
                "--reconnect-timeout-seconds",
                value,
            ])
            .unwrap();
            let Command::Download(args) = cli.command else {
                panic!("expected download command");
            };
            assert_eq!(args.reconnect_timeout_seconds, Some(expected));
        }
    }

    #[test]
    fn stall_timeout_is_accepted_as_an_ibkr_override() {
        for (value, expected) in [("0", 0u64), ("45", 45)] {
            let cli = Cli::try_parse_from([
                "mdfwob",
                "download",
                "SPCX",
                "--stall-timeout-seconds",
                value,
            ])
            .unwrap();
            let Command::Download(args) = cli.command else {
                panic!("expected download command");
            };
            assert_eq!(args.stall_timeout_seconds, Some(expected));
        }
    }
}
