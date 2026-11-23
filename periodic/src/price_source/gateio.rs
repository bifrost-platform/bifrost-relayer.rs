use std::{collections::BTreeMap, fmt::Error};

use eyre::{Result, eyre};
use reqwest::{Client, Url};
use serde::Deserialize;

use br_primitives::periodic::PriceResponse;

use crate::{price_source::parse_unsigned_ether, traits::PriceFetcher};

#[derive(Debug, Clone, Deserialize)]
pub struct GateioResponse {
	/// Currency pair
	pub currency_pair: String,
	/// Last trading price
	pub last: String,
	/// Base currency trade volume in the last 24h
	pub base_volume: String,
}

#[derive(Clone)]
pub struct GateioPriceFetcher {
	base_url: Url,
	symbols: Vec<String>,
	client: Client,
}

#[async_trait::async_trait]
impl PriceFetcher for GateioPriceFetcher {
	async fn get_ticker_with_symbol(&self, symbol: String) -> Result<PriceResponse> {
		let mut url = self.base_url.join("spot/tickers").unwrap();
		url.query_pairs_mut()
			.append_pair("currency_pair", (symbol.clone() + "_USDT").as_str());

		let response = self._send_request(url).await?;
		let res = response.first().ok_or_else(|| eyre!("empty Gate.io ticker response"))?;

		Ok(PriceResponse {
			price: parse_unsigned_ether(&res.last)?,
			volume: parse_unsigned_ether(&res.base_volume)?,
		})
	}

	async fn get_tickers(&self) -> Result<BTreeMap<String, PriceResponse>> {
		let response = self._send_request(self.base_url.join("spot/tickers")?).await?;

		let mut ret = BTreeMap::new();
		for ticker in &response {
			if !self.symbols.contains(&ticker.currency_pair) {
				continue;
			}
			// a malformed field drops this pair for the round instead of panicking the task
			let (Ok(price), Ok(volume)) =
				(parse_unsigned_ether(&ticker.last), parse_unsigned_ether(&ticker.base_volume))
			else {
				continue;
			};
			ret.insert(
				ticker.currency_pair.replace("BIFIF_USDT", "BIFI").replace("_USDT", ""),
				PriceResponse { price, volume },
			);
		}

		Ok(ret)
	}
}

impl GateioPriceFetcher {
	pub fn new(client: Client) -> Self {
		let mut symbols: Vec<String> =
			vec!["ETH".into(), "BFC".into(), "BNB".into(), "POL".into(), "BIFI".into()];

		symbols.iter_mut().for_each(|symbol| {
			if symbol.contains("BIFI") {
				symbol.push_str("F_USDT");
			} else {
				symbol.push_str("_USDT");
			}
		});

		Self {
			base_url: Url::parse("https://api.gateio.ws/api/v4/")
				.expect("Failed to parse GateIo URL"),
			symbols,
			client,
		}
	}

	async fn _send_request(&self, url: Url) -> Result<Vec<GateioResponse>, Error> {
		match self.client.get(url).send().await {
			Ok(response) => match response.json::<Vec<GateioResponse>>().await {
				Ok(ret) => Ok(ret),
				Err(_) => Err(Error),
			},
			Err(_) => Err(Error),
		}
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
		let gateio_fetcher = GateioPriceFetcher::new(test_client());
		let res = gateio_fetcher.get_ticker_with_symbol("BTC".to_string()).await;

		println!("{:?}", res);
	}

	#[tokio::test]
	async fn fetch_prices() {
		let gateio_fetcher = GateioPriceFetcher::new(test_client());
		let res = gateio_fetcher.get_tickers().await;

		println!("{:#?}", res);
	}
}
