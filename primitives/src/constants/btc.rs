/// Mempool.space endpoint. (=block height)
pub const MEMPOOL_SPACE_BLOCK_HEIGHT_ENDPOINT: &str = "https://mempool.space/api/blocks/tip/height";

/// Mempool.space testnet endpoint. (=block height)
pub const MEMPOOL_SPACE_TESTNET_BLOCK_HEIGHT_ENDPOINT: &str =
	"https://mempool.space/testnet4/api/blocks/tip/height";

/// Timeout (seconds) of a whole Mempool.space request. A source that keeps the connection open
/// without answering would otherwise hold the caller forever, never reaching its fallback.
pub const MEMPOOL_SPACE_REQUEST_TIMEOUT: u64 = 30;

/// Mempool.space fee rate multiplier.
pub const MEMPOOL_SPACE_FEE_RATE_MULTIPLIER: f64 = 1.2;

/// Mempool.space endpoint. (=fee rate)
pub const MEMPOOL_SPACE_FEE_RATE_ENDPOINT: &str = "https://mempool.space/api/v1/fees/recommended";

/// Mempool.space testnet endpoint. (=fee rate)
pub const MEMPOOL_SPACE_TESTNET_FEE_RATE_ENDPOINT: &str =
	"https://mempool.space/testnet4/api/v1/fees/recommended";
