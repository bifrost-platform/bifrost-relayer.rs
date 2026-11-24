use std::{collections::BTreeMap, sync::Arc};

use crate::{price_source::FetchMode, traits::PriceFetcher};
use alloy::{
	network::Network,
	primitives::{I256, U256},
	providers::{Provider, WalletProvider, fillers::TxFiller},
};
use br_client::eth::EthClient;
use br_primitives::{
	constants::config::{
		CHAINLINK_STALENESS_THRESHOLD_STABLE, CHAINLINK_STALENESS_THRESHOLD_VOLATILE,
	},
	periodic::PriceResponse,
	utils::sub_display_format,
};
use eyre::{Result, eyre};

const SUB_LOG_TARGET: &str = "chainlink";

fn get_chainlink_volume_weight(symbol: &str) -> Result<U256> {
	match symbol {
		"USDC" | "USDT" | "DAI" | "JPYC" => Ok(U256::from(1)),
		"BTC" | "WBTC" | "CBBTC" => Ok(U256::from(10_000) * U256::from(10u128.pow(18))),
		_ => Err(eyre!("Invalid symbol: {}", symbol)),
	}
}

fn get_staleness_threshold(symbol: &str) -> u64 {
	match symbol {
		"USDC" | "USDT" | "DAI" | "JPYC" => CHAINLINK_STALENESS_THRESHOLD_STABLE,
		_ => CHAINLINK_STALENESS_THRESHOLD_VOLATILE,
	}
}

#[derive(Clone)]
pub struct ChainlinkPriceFetcher<F, P, N: Network>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	client: Option<Arc<EthClient<F, P, N>>>,
	pub mode: FetchMode,
}

#[async_trait::async_trait]
impl<F, P, N: Network> PriceFetcher for ChainlinkPriceFetcher<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// Get the price of a symbol from Chainlink aggregator.
	/// Available symbols: USDC, USDT, DAI, BTC, WBTC, CBBTC, JPYC
	async fn get_ticker_with_symbol(&self, symbol: String) -> Result<PriceResponse> {
		match &self.client {
			Some(client) => {
				let symbol_str = symbol.as_str();

				match symbol_str {
					"USDC" | "USDT" | "DAI" | "BTC" | "WBTC" | "CBBTC" | "JPYC" => {
						if let Some(contract) = match symbol_str {
							"USDC" => &client.aggregator_contracts.chainlink_usdc_usd,
							"USDT" => &client.aggregator_contracts.chainlink_usdt_usd,
							"DAI" => &client.aggregator_contracts.chainlink_dai_usd,
							"BTC" => &client.aggregator_contracts.chainlink_btc_usd,
							"WBTC" => &client.aggregator_contracts.chainlink_wbtc_usd,
							"CBBTC" => &client.aggregator_contracts.chainlink_cbbtc_usd,
							"JPYC" => &client.aggregator_contracts.chainlink_jpy_usd,
							_ => return Err(eyre!("Invalid symbol")),
						} {
							let (_, price, _, updated_at, _) =
								contract.latestRoundData().call().await?.into();

							let now = std::time::SystemTime::now()
								.duration_since(std::time::UNIX_EPOCH)?
								.as_secs();
							let updated_at_secs: u64 = updated_at.try_into().unwrap_or(0);
							let staleness = now.saturating_sub(updated_at_secs);

							let threshold = get_staleness_threshold(symbol_str);
							if staleness > threshold {
								log::warn!(
									target: "price-fetcher",
									"-[{}] ⚠️  Chainlink {} price is stale \
									(last updated {}s ago, threshold: {}s). Skipping.",
									sub_display_format(SUB_LOG_TARGET),
									symbol_str,
									staleness,
									threshold,
								);
								return Err(eyre!(
									"Chainlink {} price is stale ({}s > {}s)",
									symbol_str,
									staleness,
									threshold,
								));
							}

							// into_raw() would turn a negative answer into a huge U256
							if price <= I256::ZERO {
								return Err(eyre!(
									"Chainlink {} answer is not positive",
									symbol_str
								));
							}
							let price = price.into_raw();
							let decimals = contract.decimals().call().await?;

							let scale = 18u8.checked_sub(decimals).ok_or_else(|| {
								eyre!("Chainlink {} has {} decimals, over 18", symbol_str, decimals)
							})?;
							let price = price * U256::from(10u128.pow(scale.into()));
							let volume = get_chainlink_volume_weight(symbol_str)?;

							Ok(PriceResponse { price, volume })
						} else {
							Err(eyre!("Invalid symbol"))
						}
					},
					_ => Err(eyre!("Invalid symbol")),
				}
			},
			_ => Err(eyre!("Client not found")),
		}
	}

	async fn get_tickers(&self) -> Result<BTreeMap<String, PriceResponse>> {
		let mut ret = BTreeMap::new();

		match &self.mode {
			// We don't fetch dedicated symbols in standard mode. (e.g. JPYC)
			FetchMode::Standard => {
				for symbol in [
					"USDC".to_string(),
					"USDT".to_string(),
					"DAI".to_string(),
					"BTC".to_string(),
					"WBTC".to_string(),
					"CBBTC".to_string(),
				] {
					match self.get_ticker_with_symbol(symbol.clone()).await {
						Ok(ticker) => ret.insert(symbol, ticker),
						Err(_) => continue,
					};
				}
			},
			FetchMode::Dedicated(symbol) => {
				match self.get_ticker_with_symbol(symbol.clone()).await {
					Ok(ticker) => ret.insert(symbol.clone(), ticker),
					Err(_) => return Err(eyre!("Failed to fetch ticker for symbol: {}", symbol)),
				};
			},
		}

		if ret.is_empty() { Err(eyre!("No tickers found")) } else { Ok(ret) }
	}
}

impl<F, P, N: Network> ChainlinkPriceFetcher<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	pub async fn new(client: Option<Arc<EthClient<F, P, N>>>, mode: FetchMode) -> Self {
		ChainlinkPriceFetcher { client, mode }
	}
}
