use std::collections::BTreeMap;

use eyre::Result;
use reqwest::{Client, Url};
use serde::Deserialize;

use br_primitives::periodic::PriceResponse;

use crate::{price_source::parse_unsigned_ether, traits::PriceFetcher};

#[allow(non_snake_case)]
#[derive(Clone, Debug, Deserialize)]
pub struct BinanceResponse {
	/// The token symbol.
	pub symbol: String,
	/// The current price of the token.
	pub lastPrice: String,
	/// Base currency trade volume in the last 24h.
	pub volume: String,
}

#[derive(Clone)]
pub struct BinancePriceFetcher {
	base_url: Url,
	symbols: Vec<String>,
	client: Client,
}

#[async_trait::async_trait]
impl PriceFetcher for BinancePriceFetcher {
	async fn get_ticker_with_symbol(&self, symbol: String) -> Result<PriceResponse> {
		let mut url = self.base_url.join("ticker/24hr").unwrap();
		url.query_pairs_mut().append_pair("symbol", (symbol + "USDT").as_str());

		let res = self._send_request(url).await?;

		Ok(PriceResponse {
			price: parse_unsigned_ether(&res.lastPrice)?,
			volume: parse_unsigned_ether(&res.volume)?,
		})
	}

	async fn get_tickers(&self) -> Result<BTreeMap<String, PriceResponse>> {
		let mut url = self.base_url.join("ticker/24hr").unwrap();
		url.query_pairs_mut()
			.append_pair("symbols", serde_json::to_string(&self.symbols)?.as_str());

		let response = self.client.get(url).send().await?.json::<Vec<BinanceResponse>>().await?;

		let mut ret = BTreeMap::new();
		for ticker in self.requested(&response) {
			let (Ok(price), Ok(volume)) =
				(parse_unsigned_ether(&ticker.lastPrice), parse_unsigned_ether(&ticker.volume))
			else {
				continue;
			};

			if ticker.symbol == "BTCUSDT" {
				// BTC ticker from binance is BTCB & BTC ticker
				ret.insert("BTCB".into(), PriceResponse { price, volume });
				ret.insert("BTC".into(), PriceResponse { price, volume });
			} else {
				ret.insert(
					ticker.symbol.clone().replace("USDT", ""),
					PriceResponse { price, volume },
				);
			}
		}

		Ok(ret)
	}
}

impl BinancePriceFetcher {
	pub fn new(client: Client) -> Self {
		let mut symbols: Vec<String> =
			vec!["ETH".into(), "BNB".into(), "POL".into(), "BTC".into(), "WBTC".into()];
		symbols.iter_mut().for_each(|symbol| symbol.push_str("USDT"));

		Self { base_url: Url::parse("https://api.binance.com/api/v3/").unwrap(), symbols, client }
	}

	/// Keeps only the symbols this fetcher asked for. The result key is taken from the response,
	/// so an unrequested symbol would otherwise be priced as if it were asked for.
	fn requested<'a>(
		&'a self,
		tickers: &'a [BinanceResponse],
	) -> impl Iterator<Item = &'a BinanceResponse> {
		tickers.iter().filter(|ticker| self.symbols.contains(&ticker.symbol))
	}

	async fn _send_request(&self, url: Url) -> Result<BinanceResponse> {
		Ok(self.client.get(url).send().await?.json::<BinanceResponse>().await?)
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::*;

	fn test_client() -> Client {
		Client::builder().timeout(Duration::from_secs(10)).build().unwrap()
	}

	#[tokio::test]
	async fn fetch_price() {
		let binance_fetcher = BinancePriceFetcher::new(test_client());
		let res = binance_fetcher.get_ticker_with_symbol("BTC".to_string()).await;

		println!("{:?}", res);
	}

	#[tokio::test]
	async fn fetch_prices() {
		let binance_fetcher = BinancePriceFetcher::new(test_client());
		let res = binance_fetcher.get_tickers().await;

		println!("{:#?}", res);
	}

	#[test]
	fn unrequested_symbols_are_dropped() {
		let fetcher = BinancePriceFetcher::new(test_client());
		let tickers: Vec<BinanceResponse> = serde_json::from_value(serde_json::json!([
			{ "symbol": "ETHUSDT", "lastPrice": "3000", "volume": "10" },
			{ "symbol": "USDCUSDT", "lastPrice": "0.5", "volume": "10" },
			{ "symbol": "XRPUSDT", "lastPrice": "1", "volume": "10" },
		]))
		.unwrap();

		let kept: Vec<_> = fetcher.requested(&tickers).map(|t| t.symbol.as_str()).collect();
		assert_eq!(kept, ["ETHUSDT"]);
	}
}
