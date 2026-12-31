//! One spelling per instrument, for the live commands: `AAPL`, `EUR.USD`, `ES.202703`,
//! `AAPL270115C00200000`.

use std::fmt;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use ibapi::contracts::{Contract, Currency, Exchange, OptionRight, SecurityType, Symbol};

/// Codes that make `AAA.BBB` a currency pair rather than a share class (`BRK.B`).
const CURRENCIES: &[&str] = &[
    "AUD", "CAD", "CHF", "CNH", "CZK", "DKK", "EUR", "GBP", "HKD", "HUF", "ILS", "JPY", "KRW",
    "MXN", "NOK", "NZD", "PLN", "SEK", "SGD", "TRY", "USD", "ZAR",
];

#[derive(Debug, Clone, PartialEq)]
pub enum LiveSymbol {
    Stock(String),
    Forex {
        base: String,
        quote: String,
    },
    Future {
        root: String,
        /// `YYYYMM`, or `YYYYMMDD` for a contract that shares its month with others.
        expiry: String,
        exchange: Option<String>,
    },
    Option {
        root: String,
        /// `YYYYMMDD`.
        expiry: String,
        call: bool,
        strike: f64,
    },
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn ticker(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_uppercase())
        && text.len() <= 12
        && text
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '.' || c == '-')
}

/// Splits an OCC symbol: root, YYMMDD, C or P, and the strike in thousandths over 8 digits.
fn occ(text: &str) -> Option<LiveSymbol> {
    if !text.is_ascii() || text.len() < 16 || text.len() > 21 {
        return None;
    }
    let (root, tail) = text.split_at(text.len() - 15);
    let (date, rest) = tail.split_at(6);
    let (right, strike) = rest.split_at(1);
    if !ticker(root) || !digits(date) || !digits(strike) || !matches!(right, "C" | "P") {
        return None;
    }
    Some(LiveSymbol::Option {
        root: root.into(),
        expiry: format!("20{date}"),
        call: right == "C",
        strike: strike.parse::<f64>().ok()? / 1000.0,
    })
}

impl FromStr for LiveSymbol {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        if let Some(option) = occ(text) {
            return Ok(option);
        }
        let (body, exchange) = match text.split_once('@') {
            Some((body, exchange)) if !exchange.is_empty() => (body, Some(exchange.to_string())),
            Some(_) => bail!("{text:?}: nothing after `@`"),
            None => (text, None),
        };
        if let Some((left, right)) = body.rsplit_once('.') {
            if digits(right) && matches!(right.len(), 6 | 8) && ticker(left) {
                return Ok(Self::Future {
                    root: left.into(),
                    expiry: right.into(),
                    exchange,
                });
            }
            if exchange.is_none() && CURRENCIES.contains(&left) && CURRENCIES.contains(&right) {
                return Ok(Self::Forex {
                    base: left.into(),
                    quote: right.into(),
                });
            }
        }
        if exchange.is_some() || !ticker(body) {
            bail!(
                "{text:?} is not a symbol: use AAPL, EUR.USD (forex), ES.202703 or \
                 ES.202703@CME (future), or AAPL270115C00200000 (option)"
            );
        }
        Ok(Self::Stock(body.into()))
    }
}

impl fmt::Display for LiveSymbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stock(symbol) => f.write_str(symbol),
            Self::Forex { base, quote } => write!(f, "{base}.{quote}"),
            Self::Future {
                root,
                expiry,
                exchange,
            } => match exchange {
                Some(exchange) => write!(f, "{root}.{expiry}@{exchange}"),
                None => write!(f, "{root}.{expiry}"),
            },
            Self::Option {
                root,
                expiry,
                call,
                strike,
            } => write!(
                f,
                "{root}{}{}{:08.0}",
                &expiry[2..],
                if *call { "C" } else { "P" },
                strike * 1000.0
            ),
        }
    }
}

impl LiveSymbol {
    /// Forex has no trades to report, only quotes.
    pub fn has_trades(&self) -> bool {
        !matches!(self, Self::Forex { .. })
    }

    /// The contract to ask IB about. A future's exchange may still be missing; see `resolve`.
    fn query(&self) -> Result<Contract> {
        Ok(match self {
            // IB writes a share class with a space.
            Self::Stock(symbol) => Contract::stock(symbol.replace('.', " ")).build(),
            Self::Forex { base, quote } => Contract {
                symbol: Symbol(base.clone()),
                security_type: Some(SecurityType::ForexPair),
                currency: Currency(quote.clone()),
                exchange: Exchange("IDEALPRO".into()),
                ..Contract::default()
            },
            Self::Future {
                root,
                expiry,
                exchange,
            } => Contract {
                symbol: Symbol(root.clone()),
                security_type: Some(SecurityType::Future),
                currency: Currency("USD".into()),
                exchange: Exchange(exchange.clone().unwrap_or_default()),
                last_trade_date_or_contract_month: Some(
                    expiry
                        .parse()
                        .with_context(|| format!("{self}: bad expiry {expiry}"))?,
                ),
                ..Contract::default()
            },
            Self::Option {
                root,
                expiry,
                call,
                strike,
            } => Contract::option(
                root.as_str(),
                expiry
                    .parse()
                    .with_context(|| format!("{self}: bad expiry {expiry}"))?,
                *strike,
                if *call {
                    OptionRight::Call
                } else {
                    OptionRight::Put
                },
            ),
        })
    }

    /// The exact contract. Only a future needs a lookup: its exchange is not in the name.
    pub fn resolve(&self, client: &ibapi::client::blocking::Client) -> Result<Contract> {
        let query = self.query()?;
        if !matches!(self, Self::Future { .. }) {
            return Ok(query);
        }
        let mut found: Vec<Contract> = client
            .contract_details(&query)
            .fetch()
            .with_context(|| format!("looking up {self}"))?
            .into_iter()
            .map(|details| details.contract)
            .collect();
        // IB lists its algo destination as a second exchange for the same contract.
        found.retain(|c| c.exchange.0 != "QBALGO");
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => bail!("IB knows no contract {self}"),
            _ => {
                let names: Vec<String> = found
                    .iter()
                    .map(|c| format!("{} on {}", c.local_symbol, c.exchange.0))
                    .collect();
                bail!(
                    "{self} is ambiguous: {}. Name the exchange ({self}@EXCHANGE) or the full date",
                    names.join(", ")
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_parses_and_prints_back() {
        for (text, kind) in [
            ("AAPL", "stock"),
            ("BRK.B", "stock"),
            ("EUR.USD", "forex"),
            ("ES.202703", "future"),
            ("VX.20270120@CFE", "future"),
            ("AAPL270115C00200000", "option"),
            ("SPXW270115P05800500", "option"),
        ] {
            let symbol: LiveSymbol = text.parse().unwrap();
            let is = match &symbol {
                LiveSymbol::Stock(_) => "stock",
                LiveSymbol::Forex { .. } => "forex",
                LiveSymbol::Future { .. } => "future",
                LiveSymbol::Option { .. } => "option",
            };
            assert_eq!(is, kind, "{text}");
            assert_eq!(symbol.to_string(), text);
            symbol.query().unwrap();
        }
    }

    #[test]
    fn an_option_symbol_carries_its_terms() {
        assert_eq!(
            "AAPL270115C00202500".parse::<LiveSymbol>().unwrap(),
            LiveSymbol::Option {
                root: "AAPL".into(),
                expiry: "20270115".into(),
                call: true,
                strike: 202.5
            }
        );
    }

    #[test]
    fn what_is_not_a_symbol_is_refused() {
        for text in ["", "aapl", "AAPL@", "AAPL@SMART", "ES 202703", "$SPX"] {
            assert!(text.parse::<LiveSymbol>().is_err(), "{text}");
        }
    }
}
