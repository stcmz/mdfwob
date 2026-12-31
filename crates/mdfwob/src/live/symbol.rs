//! One spelling per instrument, for the live commands: `AAPL`, `EUR.USD`, `ES.202703`,
//! `AAPL270115C00200000`.

use std::fmt;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use ibapi::contracts::{Contract, Currency, Exchange, SecurityType, Symbol};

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
        /// The trading class: `6E`, `SIL`.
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

/// A future's root may start with a digit (`6E`).
fn root(text: &str) -> bool {
    (1..=8).contains(&text.len())
        && text
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && text.bytes().any(|c| c.is_ascii_uppercase())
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
            let month = right.get(4..6).and_then(|m| m.parse().ok());
            if digits(right)
                && matches!(right.len(), 6 | 8)
                && matches!(month, Some(1..=12))
                && root(left)
            {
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
        // `ES.202713` is a mistyped future, not a share class.
        let dated = body
            .rsplit_once('.')
            .is_some_and(|(_, tail)| tail.len() > 4 && digits(tail));
        if exchange.is_some() || dated || !ticker(body) {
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

    /// What to ask IB in order to find the contract, most likely first.
    fn queries(&self) -> Result<Vec<Contract>> {
        Ok(match self {
            // IB writes a share class with a space.
            Self::Stock(symbol) => vec![Contract::stock(symbol.replace('.', " ")).build()],
            Self::Forex { base, quote } => vec![Contract {
                symbol: Symbol(base.clone()),
                security_type: Some(SecurityType::ForexPair),
                currency: Currency(quote.clone()),
                exchange: Exchange("IDEALPRO".into()),
                ..Contract::default()
            }],
            Self::Future {
                root,
                expiry,
                exchange,
            } => {
                let base = Contract {
                    security_type: Some(SecurityType::Future),
                    // A named exchange may list in another currency.
                    currency: Currency(if exchange.is_some() { "" } else { "USD" }.into()),
                    exchange: Exchange(exchange.clone().unwrap_or_default()),
                    ..Contract::default()
                };
                let mut out = vec![Contract {
                    symbol: Symbol(root.clone()),
                    last_trade_date_or_contract_month: Some(
                        expiry
                            .parse()
                            .with_context(|| format!("{self}: bad expiry {expiry}"))?,
                    ),
                    ..base.clone()
                }];
                // IB files some contracts under another symbol (6E under EUR, SIL under SI); their
                // local symbol starts with the root. A contract can stop trading up to two months
                // before the one it is named for.
                let ahead = if expiry.len() == 8 { 3 } else { 1 };
                let year: usize = expiry[..4].parse()?;
                let month: usize = expiry[4..6].parse()?;
                for i in 0..ahead {
                    let at = year * 12 + month - 1 + i;
                    let code = char::from(b"FGHJKMNQUVXZ"[at % 12]);
                    out.push(Contract {
                        local_symbol: format!("{root}{code}{}", at / 12 % 10),
                        ..base.clone()
                    });
                }
                out
            }
            // IB's local symbol is the OCC one with the root padded to six. It is exact where the
            // root is not the underlying (SPXW is on SPX).
            Self::Option { root, .. } => vec![Contract {
                local_symbol: format!("{root:<6}{}", &self.to_string()[root.len()..]),
                security_type: Some(SecurityType::Option),
                ..Contract::default()
            }],
        })
    }

    /// The exact contract. Only a future needs a lookup: its exchange is not in the name.
    pub fn resolve(&self, client: &ibapi::client::blocking::Client) -> Result<Contract> {
        let mut queries = self.queries()?;
        if !matches!(self, Self::Future { .. }) {
            return Ok(queries.remove(0));
        }
        let mut found = Vec::new();
        for query in queries {
            let answer = match client.contract_details(&query).fetch() {
                Ok(answer) => answer,
                // "No security definition has been found for the request."
                Err(ibapi::Error::Notice(n)) if n.code == 200 => continue,
                Err(error) => return Err(error).with_context(|| format!("looking up {self}")),
            };
            found = self.matching(answer.into_iter().map(|d| d.contract).collect());
            if !found.is_empty() {
                break;
            }
        }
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

    /// Of the futures IB found, the ones this name can mean.
    fn matching(&self, mut found: Vec<Contract>) -> Vec<Contract> {
        // IB lists its algo destination as a second exchange for the same contract.
        found.retain(|c| c.exchange.0 != "QBALGO");
        if let Self::Future { root, expiry, .. } = self {
            // SI finds both the 5,000 oz SI and the 1,000 oz SIL.
            if found.iter().any(|c| c.trading_class == *root) {
                found.retain(|c| c.trading_class == *root);
            }
            if expiry.len() == 8 {
                found.retain(|c| {
                    c.last_trade_date_or_contract_month
                        .as_ref()
                        .is_some_and(|e| e.to_string() == *expiry)
                });
            }
        }
        found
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
            ("6E.202703", "future"),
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
            symbol.queries().unwrap();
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
    fn contracts_ib_files_under_another_symbol_are_asked_for_by_local_symbol() {
        let locals = |text: &str| -> Vec<String> {
            let symbol: LiveSymbol = text.parse().unwrap();
            let queries = symbol.queries().unwrap();
            queries.into_iter().map(|q| q.local_symbol).collect()
        };
        assert_eq!(locals("SPXW270115P05800000"), ["SPXW  270115P05800000"]);
        assert_eq!(locals("6E.202703"), ["", "6EH7"]);
        // Crude for March stops trading in February.
        assert_eq!(locals("CL.20270222"), ["", "CLG7", "CLH7", "CLJ7"]);
    }

    #[test]
    fn contracts_sharing_a_symbol_are_told_apart_by_class() {
        let contract = |class: &str, exchange: &str| Contract {
            trading_class: class.into(),
            exchange: Exchange(exchange.into()),
            ..Contract::default()
        };
        let silver: LiveSymbol = "SI.202703".parse().unwrap();
        let found = silver.matching(vec![
            contract("SI", "COMEX"),
            contract("SIL", "COMEX"),
            contract("SI", "QBALGO"),
        ]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].trading_class, "SI");
    }

    #[test]
    fn what_is_not_a_symbol_is_refused() {
        for text in [
            "",
            "aapl",
            "AAPL@",
            "AAPL@SMART",
            "ES 202703",
            "$SPX",
            "ES.202713",
        ] {
            assert!(text.parse::<LiveSymbol>().is_err(), "{text}");
        }
    }
}
