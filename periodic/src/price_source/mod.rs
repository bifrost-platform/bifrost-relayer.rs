use std::{collections::BTreeMap, sync::Arc};

use alloy::{
	network::Network,
	primitives::U256,
	providers::{Provider, WalletProvider, fillers::TxFiller},
};
use async_trait::async_trait;
use eyre::{Result, bail};
use reqwest::Client;

use br_client::eth::EthClient;
use br_primitives::periodic::{PriceResponse, PriceSource};

use crate::{
	price_source::{
		binance::BinancePriceFetcher, bithumb::BithumbPriceFetcher,
		chainlink::ChainlinkPriceFetcher, coinbase::CoinbasePriceFetcher,
		exchange_rate::ExchangeRatePriceFetcher, gateio::GateioPriceFetcher, htx::HtxPriceFetcher,
		kucoin::KucoinPriceFetcher, upbit::UpbitPriceFetcher,
	},
	traits::PriceFetcher,
};

mod binance;
mod bithumb;
mod chainlink;
mod coinbase;
pub mod exchange_rate;
mod gateio;
mod htx;
mod kucoin;
mod upbit;

/// Parses a price or volume reported by an exchange into 18-decimal units.
///
/// Only plain unsigned decimals (`123`, `0.5`) are accepted; digits past the 18th decimal are
/// truncated. alloy's `parse_ether` is not used: it panics on a multi-byte character at the
/// 18-decimal cut, turns a leading `-` into two's-complement bits and wraps on a very large
/// integer part, all without an error.
pub(crate) fn parse_unsigned_ether(value: &str) -> Result<U256> {
	let (int, frac) = value.split_once('.').unwrap_or((value, ""));
	let is_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
	if (int.is_empty() && frac.is_empty()) || !is_digits(int) || !is_digits(frac) {
		bail!("not an unsigned decimal: {value:?}");
	}
	// the value in wei is the digits with the fraction padded to 18 places: no multiplication,
	// so a value too large for U256 fails to parse instead of wrapping
	let frac = &frac[..frac.len().min(18)];
	Ok(U256::from_str_radix(&format!("{int}{frac:0<18}"), 10)?)
}

/// Volume-weighted average price per symbol over every source's tickers.
///
/// A ticker whose weight would overflow is skipped, not wrapped, so one faulty source cannot
/// drop or distort a symbol that other sources report. Symbols with no volume are left out.
pub(crate) fn volume_weighted_prices<'a>(
	tickers: impl IntoIterator<Item = &'a BTreeMap<String, PriceResponse>>,
) -> BTreeMap<String, PriceResponse> {
	// (volume weighted price sum, total volume)
	let mut sums: BTreeMap<&String, (U256, U256)> = BTreeMap::new();
	for (symbol, ticker) in tickers.into_iter().flatten() {
		let (sum, volume) = sums.entry(symbol).or_default();
		if let Some((new_sum, new_volume)) = ticker
			.price
			.checked_mul(ticker.volume)
			.and_then(|weight| Some((sum.checked_add(weight)?, volume.checked_add(ticker.volume)?)))
		{
			(*sum, *volume) = (new_sum, new_volume);
		}
	}
	sums.into_iter()
		.filter_map(|(symbol, (sum, volume))| {
			Some((symbol.clone(), PriceResponse { price: sum.checked_div(volume)?, volume }))
		})
		.collect()
}

#[derive(Clone, PartialEq, Debug)]
pub enum FetchMode {
	/// Standard source for all tokens.
	Standard,
	/// Dedicated source for a specific token. (e.g. "JPYC")
	Dedicated(String),
}

#[derive(Clone)]
pub enum PriceFetchers<F, P, N: Network>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	Binance(BinancePriceFetcher),
	Bithumb(BithumbPriceFetcher),
	Chainlink(ChainlinkPriceFetcher<F, P, N>),
	Gateio(GateioPriceFetcher),
	Htx(HtxPriceFetcher),
	Kucoin(KucoinPriceFetcher),
	Upbit(UpbitPriceFetcher),
	Coinbase(CoinbasePriceFetcher),
	ExchangeRate(ExchangeRatePriceFetcher),
}

impl<F, P, N: Network> PriceFetchers<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	pub async fn new(
		exchange: PriceSource,
		eth_client: Option<Arc<EthClient<F, P, N>>>,
		http_client: Client,
		mode: FetchMode,
	) -> Result<Self> {
		match exchange {
			PriceSource::Binance => {
				Ok(PriceFetchers::Binance(BinancePriceFetcher::new(http_client)))
			},
			PriceSource::Bithumb => {
				Ok(PriceFetchers::Bithumb(BithumbPriceFetcher::new(http_client)))
			},
			PriceSource::Chainlink => {
				Ok(PriceFetchers::Chainlink(ChainlinkPriceFetcher::new(eth_client, mode).await))
			},
			PriceSource::Gateio => Ok(PriceFetchers::Gateio(GateioPriceFetcher::new(http_client))),
			PriceSource::Htx => Ok(PriceFetchers::Htx(HtxPriceFetcher::new(http_client))),
			PriceSource::Kucoin => Ok(PriceFetchers::Kucoin(KucoinPriceFetcher::new(http_client))),
			PriceSource::Upbit => Ok(PriceFetchers::Upbit(UpbitPriceFetcher::new(http_client))),
			PriceSource::Coinbase => {
				Ok(PriceFetchers::Coinbase(CoinbasePriceFetcher::new(http_client)))
			},
			PriceSource::ExchangeRate => {
				Ok(PriceFetchers::ExchangeRate(ExchangeRatePriceFetcher::new(http_client, mode)))
			},
		}
	}

	pub fn mode(&self) -> FetchMode {
		match self {
			PriceFetchers::Binance(_) => FetchMode::Standard,
			PriceFetchers::Bithumb(_) => FetchMode::Standard,
			PriceFetchers::Chainlink(fetcher) => fetcher.mode.clone(),
			PriceFetchers::Gateio(_) => FetchMode::Standard,
			PriceFetchers::Htx(_) => FetchMode::Standard,
			PriceFetchers::Kucoin(_) => FetchMode::Standard,
			PriceFetchers::Upbit(_) => FetchMode::Standard,
			PriceFetchers::Coinbase(_) => FetchMode::Standard,
			PriceFetchers::ExchangeRate(fetcher) => fetcher.mode.clone(),
		}
	}
}

#[async_trait]
impl<F, P, N: Network> PriceFetcher for PriceFetchers<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	async fn get_ticker_with_symbol(&self, symbol: String) -> Result<PriceResponse> {
		match self {
			PriceFetchers::Binance(fetcher) => fetcher.get_ticker_with_symbol(symbol).await,
			PriceFetchers::Bithumb(fetcher) => fetcher.get_ticker_with_symbol(symbol).await,
			PriceFetchers::Chainlink(fetcher) => fetcher.get_ticker_with_symbol(symbol).await,
			PriceFetchers::Gateio(fetcher) => fetcher.get_ticker_with_symbol(symbol).await,
			PriceFetchers::Htx(fetcher) => fetcher.get_ticker_with_symbol(symbol).await,
			PriceFetchers::Kucoin(fetcher) => fetcher.get_ticker_with_symbol(symbol).await,
			PriceFetchers::Upbit(fetcher) => fetcher.get_ticker_with_symbol(symbol).await,
			PriceFetchers::Coinbase(fetcher) => fetcher.get_ticker_with_symbol(symbol).await,
			PriceFetchers::ExchangeRate(fetcher) => fetcher.get_ticker_with_symbol(symbol).await,
		}
	}

	async fn get_tickers(&self) -> Result<BTreeMap<String, PriceResponse>> {
		match self {
			PriceFetchers::Binance(fetcher) => fetcher.get_tickers().await,
			PriceFetchers::Bithumb(fetcher) => fetcher.get_tickers().await,
			PriceFetchers::Chainlink(fetcher) => fetcher.get_tickers().await,
			PriceFetchers::Gateio(fetcher) => fetcher.get_tickers().await,
			PriceFetchers::Htx(fetcher) => fetcher.get_tickers().await,
			PriceFetchers::Kucoin(fetcher) => fetcher.get_tickers().await,
			PriceFetchers::Upbit(fetcher) => fetcher.get_tickers().await,
			PriceFetchers::Coinbase(fetcher) => fetcher.get_tickers().await,
			PriceFetchers::ExchangeRate(fetcher) => fetcher.get_tickers().await,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use alloy::primitives::utils::parse_ether;

	#[test]
	fn exchange_numbers_must_be_plain_unsigned_decimals() {
		for ok in ["3000", "0.5", "1.", ".5", "0.000000000000000001", "123456789.123456789"] {
			assert_eq!(parse_unsigned_ether(ok).unwrap(), parse_ether(ok).unwrap(), "{ok:?}");
		}
		// past 18 decimals the extra digits are truncated, as parse_ether does
		assert_eq!(
			parse_unsigned_ether("1.0000000000000000019").unwrap(),
			parse_ether("1.000000000000000001").unwrap()
		);
		assert_eq!(
			parse_unsigned_ether("1.0000000000000000019").unwrap(),
			parse_ether("1.0000000000000000019").unwrap()
		);
		// Upbit/Bithumb send f64, whose Display never uses an exponent
		assert_eq!(
			parse_unsigned_ether(&1e-7f64.to_string()).unwrap(),
			U256::from(100_000_000_000u64)
		);

		// parse_ether returns a wrapped Ok for this one (1e62 * 1e18 > U256::MAX)
		let wraps_in_parse_ether = format!("1{}", "0".repeat(62));
		let too_large = format!("1{}", "0".repeat(80));
		for bad in [
			"",
			".",
			"-1",
			"-0",
			"n/a",
			"NaN",
			"inf",
			"1e-5",
			"1,234.5",
			" 1",
			"1_000",
			"1.2.3",
			// a multi-byte character at the 18-decimal cut panics inside alloy's parse_units
			"1.00000000000000000é",
			wraps_in_parse_ether.as_str(),
			too_large.as_str(),
		] {
			assert!(parse_unsigned_ether(bad).is_err(), "{bad:?} was accepted");
		}
	}

	fn ticker(price: &str, volume: &str) -> PriceResponse {
		PriceResponse { price: parse_ether(price).unwrap(), volume: parse_ether(volume).unwrap() }
	}

	#[test]
	fn vwap_weights_by_volume_and_skips_overflowing_tickers() {
		let a = BTreeMap::from([
			("ETH".to_string(), ticker("3000", "1000")),
			("BTC".to_string(), ticker("100000", "0")),
			("BFC".to_string(), ticker("0.05", "200")),
		]);
		let b = BTreeMap::from([
			("ETH".to_string(), ticker("3001", "500")),
			// a faulty source whose price * volume overflows U256
			("BFC".to_string(), PriceResponse { price: U256::MAX, volume: U256::from(2) }),
		]);
		let prices = volume_weighted_prices([&a, &b]);

		// (3000 * 1000 + 3001 * 500) / 1500
		assert_eq!(prices["ETH"].price, parse_ether("3000.333333333333333333").unwrap());
		assert_eq!(prices["ETH"].volume, parse_ether("1500").unwrap());
		// zero volume only
		assert!(!prices.contains_key("BTC"));
		// the overflowing ticker is skipped; the healthy source still sets the price
		assert_eq!(prices["BFC"].price, parse_ether("0.05").unwrap());
		assert_eq!(prices["BFC"].volume, parse_ether("200").unwrap());
	}

	/// Live check against the real exchange APIs. Run it with
	/// `cargo test -p br-periodic --lib live_exchange -- --ignored --nocapture`.
	#[tokio::test]
	#[ignore = "calls the real exchange APIs"]
	#[allow(clippy::type_complexity)]
	async fn live_exchange_tickers_parse_filter_and_aggregate() {
		use alloy::primitives::utils::format_ether;
		use br_primitives::contracts::socket::get_asset_oids;
		use std::time::Duration;

		let client = Client::builder().timeout(Duration::from_secs(20)).build().unwrap();

		// 1. every numeric string Gate.io and Binance publish (all spot markets): the new parser
		// must agree with parse_ether wherever the value is a plain decimal
		let gate: Vec<serde_json::Value> = client
			.get("https://api.gateio.ws/api/v4/spot/tickers")
			.send()
			.await
			.unwrap()
			.json()
			.await
			.unwrap();
		let binance: Vec<serde_json::Value> = client
			.get("https://api.binance.com/api/v3/ticker/24hr")
			.send()
			.await
			.unwrap()
			.json()
			.await
			.unwrap();
		let values: Vec<&str> = gate
			.iter()
			.flat_map(|t| [&t["last"], &t["base_volume"]])
			.chain(binance.iter().flat_map(|t| [&t["lastPrice"], &t["volume"]]))
			.filter_map(|v| v.as_str())
			.collect();
		let mut rejected = BTreeMap::<&str, usize>::new();
		for value in &values {
			match parse_unsigned_ether(value) {
				Ok(parsed) => assert_eq!(parsed, parse_ether(value).unwrap(), "{value:?}"),
				Err(_) => *rejected.entry(value).or_default() += 1,
			}
		}
		println!(
			"gate.io {} + binance {} markets: {} values, rejected {:?}",
			gate.len(),
			binance.len(),
			values.len(),
			rejected
		);

		// 2. the six exchange fetchers return only the symbols they ask for, and the aggregate has
		// an oracle id for every symbol (the feeder used to unwrap that lookup)
		let fetched: [(&str, Result<BTreeMap<String, PriceResponse>>, &[&str]); 6] = [
			(
				"gateio",
				GateioPriceFetcher::new(client.clone()).get_tickers().await,
				&["ETH", "BFC", "BNB", "POL", "BIFI"],
			),
			(
				"binance",
				BinancePriceFetcher::new(client.clone()).get_tickers().await,
				&["ETH", "BNB", "POL", "BTC", "BTCB", "WBTC"],
			),
			(
				"kucoin",
				KucoinPriceFetcher::new(client.clone()).get_tickers().await,
				&["ETH", "BNB", "POL"],
			),
			(
				"coinbase",
				CoinbasePriceFetcher::new(client.clone()).get_tickers().await,
				&["ETH", "BNB", "POL", "BTC", "CBBTC"],
			),
			(
				"upbit",
				UpbitPriceFetcher::new(client.clone()).get_tickers().await,
				&["ETH", "BFC", "POL", "BTC"],
			),
			(
				"bithumb",
				BithumbPriceFetcher::new(client.clone()).get_tickers().await,
				&["BFC", "BTC", "ETH", "BNB", "POL"],
			),
		];
		let mut results = vec![];
		for (name, tickers, allowed) in fetched {
			match &tickers {
				Ok(tickers) => {
					println!(
						"{name}: {:?}",
						tickers
							.iter()
							.map(|(s, t)| (s.as_str(), format_ether(t.price)))
							.collect::<Vec<_>>()
					);
					for symbol in tickers.keys() {
						assert!(allowed.contains(&symbol.as_str()), "{name} returned {symbol}");
					}
				},
				Err(err) => println!("{name}: unavailable ({err})"),
			}
			results.push(tickers);
		}

		let prices = volume_weighted_prices(results.iter().flatten());
		let oids = get_asset_oids();
		println!(
			"vwap: {:?}",
			prices
				.iter()
				.map(|(s, t)| (s.as_str(), format_ether(t.price)))
				.collect::<Vec<_>>()
		);
		for symbol in prices.keys() {
			assert!(oids.contains_key(symbol.as_str()), "no oracle id for {symbol}");
		}
		let usd = |symbol: &str| prices[symbol].price / U256::from(10).pow(U256::from(18));
		assert!((U256::from(100)..U256::from(100_000)).contains(&usd("ETH")), "ETH {}", usd("ETH"));
		assert!(
			(U256::from(1_000)..U256::from(10_000_000)).contains(&usd("BTC")),
			"BTC {}",
			usd("BTC")
		);
	}
}
