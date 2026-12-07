use super::*;
use Socket_Struct::*;

pub fn get_asset_oids() -> BTreeMap<&'static str, B256> {
	<BTreeMap<&str, B256>>::from([
		("BFC", b256!("0100010000000000000000000000000000000000000000000000000000000001")),
		("BIFI", b256!("0100010000000000000000000000000000000000000000000000000000000002")),
		("BTC", b256!("0100010000000000000000000000000000000000000000000000000000000003")),
		("ETH", b256!("0100010000000000000000000000000000000000000000000000000000000004")),
		("BNB", b256!("0100010000000000000000000000000000000000000000000000000000000005")),
		("POL", b256!("0100010000000000000000000000000000000000000000000000000000000006")),
		("USDC", b256!("0100010000000000000000000000000000000000000000000000000000000008")),
		("USDT", b256!("010001000000000000000000000000000000000000000000000000000000000a")),
		("DAI", b256!("010001000000000000000000000000000000000000000000000000000000000b")),
		("BTCB", b256!("010001000000000000000000000000000000000000000000000000000000000c")),
		("WBTC", b256!("010001000000000000000000000000000000000000000000000000000000000d")),
		("CBBTC", b256!("010001000000000000000000000000000000000000000000000000000000000e")),
		("JPYC", b256!("010001000000000000000000000000000000000000000000000000000000000f")),
	])
}

sol!(
	#[allow(missing_docs)]
	#[derive(Debug, PartialEq, Eq, Default)]
	#[sol(rpc)]
	SocketContract,
	"../abi/abi.socket.merged.json"
);

sol!(
	#[derive(serde::Serialize, serde::Deserialize, Debug)]
	/// Variants structure for socket message parameters.
	/// Follows Solidity ABI encoding: (address sender, address receiver, address refund, uint256 max_tx_fee, bytes message)
	struct Variants {
		address sender;
		address receiver;
		address refund;
		uint256 max_tx_fee;
		bytes message;
	}
);

impl From<Signature> for Signatures {
	fn from(signature: Signature) -> Self {
		let r = signature.r().into();
		let s = signature.s().into();
		let v = signature.v() as u8 + 27;

		Signatures { r: vec![r], s: vec![s], v: Bytes::from([v]) }
	}
}

impl From<Vec<Signature>> for Signatures {
	fn from(signatures: Vec<Signature>) -> Self {
		let mut r = Vec::with_capacity(signatures.len());
		let mut s = Vec::with_capacity(signatures.len());
		let mut v = Vec::with_capacity(signatures.len());

		for sig in signatures.iter() {
			r.push(sig.r().into());
			s.push(sig.s().into());
			v.push(sig.v() as u8 + 27);
		}

		Signatures { r, s, v: Bytes::from(v) }
	}
}

/// `Signatures` from an RPC answer whose `r`, `s` and `v` lengths differ or whose `v` is not 27/28.
#[derive(Debug, thiserror::Error)]
#[error("malformed signatures: {0}")]
pub struct MalformedSignatures(&'static str);

impl TryFrom<Signatures> for Vec<Signature> {
	type Error = MalformedSignatures;

	fn try_from(signatures: Signatures) -> Result<Self, Self::Error> {
		let Signatures { r, s, v } = signatures;
		if s.len() != r.len() || v.len() != r.len() {
			return Err(MalformedSignatures("r, s and v lengths differ"));
		}
		r.iter()
			.zip(&s)
			.zip(v.iter())
			.map(|((r, s), v)| match v {
				27 | 28 => Ok(Signature::new((*r).into(), (*s).into(), *v == 28)),
				_ => Err(MalformedSignatures("v is not 27 or 28")),
			})
			.collect()
	}
}

impl From<RequestID> for FixedBytes<32> {
	fn from(req_id: RequestID) -> Self {
		let mut bytes = [0u8; 32];
		bytes[0..4].copy_from_slice(&req_id.ChainIndex.0);
		bytes[4..12].copy_from_slice(&req_id.round_id.to_be_bytes());
		bytes[12..28].copy_from_slice(&req_id.sequence.to_be_bytes());
		Self::from(bytes)
	}
}

impl From<Socket_Message> for Vec<u8> {
	fn from(msg: Socket_Message) -> Self {
		let req_id = DynSolValue::Tuple(vec![
			DynSolValue::FixedBytes(
				FixedBytes::<32>::right_padding_from(msg.req_id.ChainIndex.as_slice()),
				4,
			),
			DynSolValue::Uint(U256::from(msg.req_id.round_id), 64),
			DynSolValue::Uint(U256::from(msg.req_id.sequence), 128),
		]);
		let status = DynSolValue::Uint(U256::from(msg.status), 8);
		let ins_code = DynSolValue::Tuple(vec![
			DynSolValue::FixedBytes(
				FixedBytes::<32>::right_padding_from(msg.ins_code.ChainIndex.as_slice()),
				4,
			),
			DynSolValue::FixedBytes(
				FixedBytes::<32>::right_padding_from(msg.ins_code.RBCmethod.as_slice()),
				16,
			),
		]);
		let params = DynSolValue::Tuple(vec![
			DynSolValue::FixedBytes(msg.params.tokenIDX0, 32),
			DynSolValue::FixedBytes(msg.params.tokenIDX1, 32),
			DynSolValue::Address(msg.params.refund),
			DynSolValue::Address(msg.params.to),
			DynSolValue::Uint(msg.params.amount, 256),
			DynSolValue::Bytes(msg.params.variants.to_vec()),
		]);

		DynSolValue::Tuple(vec![req_id, status, ins_code, params]).abi_encode()
	}
}

use SocketContract::SocketContractInstance;
use alloy::{
	dyn_abi::DynSolValue,
	primitives::{FixedBytes, U256},
};

pub type SocketInstance<F, P, N> = SocketContractInstance<Arc<FillProvider<F, P, N>>, N>;

#[cfg(test)]
mod tests {
	use super::*;

	fn signatures(r: usize, s: usize, v: &[u8]) -> Signatures {
		Signatures { r: vec![B256::ZERO; r], s: vec![B256::ZERO; s], v: Bytes::from(v.to_vec()) }
	}

	#[test]
	fn malformed_signatures_are_errors_not_panics() {
		assert_eq!(Vec::<Signature>::try_from(signatures(2, 2, &[27, 28])).unwrap().len(), 2);
		// lengths differ: used to index past the end of `s` or `v`
		assert!(Vec::<Signature>::try_from(signatures(2, 1, &[27, 28])).is_err());
		assert!(Vec::<Signature>::try_from(signatures(2, 2, &[27])).is_err());
		// v below 27 used to underflow
		assert!(Vec::<Signature>::try_from(signatures(1, 1, &[1])).is_err());
	}
}
