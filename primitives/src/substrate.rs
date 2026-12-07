#[subxt::subxt(
	runtime_metadata_path = "../configs/bifrost_metadata.scale",
	derive_for_all_types = "Clone",
	derive_for_type(
		path = "bounded_collections::bounded_vec::BoundedVec",
		derive = "Ord, PartialOrd, Eq, PartialEq, ::subxt::ext::codec::Encode"
	),
	derive_for_type(path = "bp_btc_relay::MigrationSequence", derive = "Eq, PartialEq"),
	derive_for_type(
		path = "fp_account::EthereumSignature",
		derive = "::subxt::ext::codec::Encode, ::subxt::ext::codec::Decode"
	)
)]
pub mod bifrost_runtime {}

use bifrost_runtime::runtime_types;

pub use runtime_types::{
	bounded_collections::bounded_vec::BoundedVec,
	bp_btc_relay::{MigrationSequence, Public, blaze::UtxoInfo},
	fp_account::EthereumSignature,
	pallet_blaze::{
		BroadcastSubmission, FeeRateSubmission, SocketMessagesSubmission, UtxoSubmission,
		pallet::pallet::Call::{
			broadcast_poll, remove_outbound_messages, submit_fee_rate, submit_outbound_requests,
			submit_utxos,
		},
	},
	pallet_btc_registration_pool::{
		SetRefundsApproval, VaultKeyPreSubmission, VaultKeySubmission,
		pallet::pallet::Call::{
			approve_set_refunds, submit_system_vault_key, submit_vault_key, vault_key_presubmission,
		},
	},
	pallet_btc_socket_queue::{
		ExecutedPsbtMessage, RollbackPollMessage, SignedPsbtMessage,
		pallet::pallet::Call::submit_unsigned_psbt,
	},
	pallet_cccp_relay_queue::{FinalizePollSubmission, OnFlightPollSubmission},
};

use super::constants::errors::INVALID_PROVIDER_URL;
use subxt::{
	OnlineClient,
	config::{Config, DefaultTransactionExtensions, SubstrateConfig},
	rpcs::{
		RpcClient,
		client::{ReconnectingRpcClient, reconnecting_rpc_client::RpcError},
	},
};
use url::Url;

/// Maximum WebSocket response body size (128 MB).
/// The default jsonrpsee limit is 10 MB, which can be exceeded by large Substrate blocks.
const MAX_WS_RESPONSE_BODY_SIZE: u32 = 128 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct CustomConfig;

impl Config for CustomConfig {
	type AccountId = <SubstrateConfig as Config>::AccountId;
	type Address = Self::AccountId;
	type Signature = EthereumSignature;
	type Hasher = <SubstrateConfig as Config>::Hasher;
	type Header = <SubstrateConfig as Config>::Header;
	type TransactionExtensions = DefaultTransactionExtensions<CustomConfig>;
	type AssetId = u32;
}

/// The Bifrost substrate client could not be set up. Worker tasks return it to their restart
/// loop instead of panicking, which would stop the whole relayer.
#[derive(Debug, thiserror::Error)]
#[error("Bifrost substrate client setup failed: {0}")]
pub struct SubClientError(String);

pub async fn initialize_sub_client(
	mut url: Url,
) -> Result<OnlineClient<CustomConfig>, SubClientError> {
	let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
	url.set_scheme(scheme)
		.map_err(|_| SubClientError(format!("cannot use {scheme}")))?;

	let rpc_client = create_rpc_client(url.as_str())
		.await
		.map_err(|e| SubClientError(e.to_string()))?;
	OnlineClient::<CustomConfig>::from_rpc_client(rpc_client)
		.await
		.map_err(|e| SubClientError(e.to_string()))
}

/// Create an `RpcClient` with an increased max WebSocket response body size.
///
/// The underlying transport is a self-reconnecting WebSocket client: if the connection to the
/// node provider drops, it automatically re-establishes the connection (with exponential
/// backoff) in the background instead of leaving every subsequent call failing with
/// "restart required".
pub async fn create_rpc_client(url: &str) -> Result<RpcClient, RpcError> {
	let reconnecting_client = ReconnectingRpcClient::builder()
		.max_response_size(MAX_WS_RESPONSE_BODY_SIZE)
		.build(url)
		.await?;
	Ok(RpcClient::new(reconnecting_client))
}

pub fn get_sub_rpc_url(mut url: Url) -> String {
	if url.scheme() == "https" {
		url.set_scheme("wss").expect(INVALID_PROVIDER_URL);
	} else {
		url.set_scheme("ws").expect(INVALID_PROVIDER_URL);
	}
	url.to_string()
}
