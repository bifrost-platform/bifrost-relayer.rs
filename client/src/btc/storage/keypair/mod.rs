mod kms;
mod password;

pub use kms::KmsKeypairStorage;
pub use password::PasswordKeypairStorage;

use crate::btc::LOG_TARGET;
use aes_gcm::{
	Aes256Gcm, Key, Nonce,
	aead::{Aead, KeyInit},
};
use alloy::primitives::keccak256;
use aws_sdk_kms::{Client as KmsClient, primitives::Blob};
use bitcoincore_rpc::bitcoin::{
	PrivateKey, PublicKey,
	key::Secp256k1,
	psbt::{GetKey, KeyRequest},
	secp256k1::Signing,
};
use br_primitives::{
	constants::errors::{
		INVALID_KEYSTORE_PASSWORD, INVALID_KEYSTORE_PATH, KEYSTORE_DECRYPTION_ERROR,
		KEYSTORE_INTERNAL_ERROR,
	},
	utils::sub_display_format,
};
use eyre::{Result, eyre};
use miniscript::bitcoin::{
	Network, Psbt,
	psbt::{SigningErrors, SigningKeysMap},
};
use rand::RngExt;
use sc_keystore::{Keystore, LocalKeystore};
use sp_application_crypto::{
	Pair,
	ecdsa::{AppPair, AppPublic},
};
use sp_core::{
	ByteArray,
	crypto::{ExposeSecret, SecretString, Zeroize},
	testing::ECDSA,
};
use std::{cell::Cell, sync::Arc};
use tokio::sync::RwLock;

const SUB_LOG_TARGET: &str = "keystore";

/// Load the keystore from the given path.
fn load_keystore(path: String, secret: Option<SecretString>, version: u32) -> Arc<LocalKeystore> {
	let keystore = Arc::new(if version == 1 {
		LocalKeystore::open(&path, secret).expect(INVALID_KEYSTORE_PASSWORD)
	} else {
		LocalKeystore::open(&path, None).expect(INVALID_KEYSTORE_PASSWORD)
	});

	let keys = keystore.keys(ECDSA).expect(INVALID_KEYSTORE_PATH);
	log::info!(
		target: LOG_TARGET,
		"-[{}] 🔐 Keystore loaded (path: {}): {:?} keypairs",
		sub_display_format(SUB_LOG_TARGET),
		&path,
		keys.len()
	);

	keystore
}

#[derive(Clone)]
/// A container for a keystore.
pub struct KeystoreContainer {
	/// The keystore database.
	db: Option<Arc<LocalKeystore>>,
	/// The path to the keystore.
	path: String,
	/// The network of the keystore.
	network: Network,
}

impl KeystoreContainer {
	pub fn new(path: String, network: Network) -> Self {
		Self { db: None, path, network }
	}

	pub fn db(&self) -> Arc<LocalKeystore> {
		self.db.clone().expect("Keystore not loaded")
	}

	/// The keystore database, or an error while `KeypairMigrator` has not loaded it yet.
	pub fn try_db(&self) -> Result<Arc<LocalKeystore>> {
		self.db.clone().ok_or_else(|| eyre!("keystore not loaded"))
	}

	pub fn load(&mut self, round: u32) {
		self.db = Some(load_keystore(format!("{}/{}", self.path, round), None, 2));
	}

	pub fn load_v1(&mut self, round: u32, secret: Option<SecretString>) {
		self.db = Some(load_keystore(format!("{}/{}", self.path, round), secret, 1));
	}
}

/// Why a vault key could not be returned for signing.
#[derive(Debug)]
pub enum KeystoreError {
	/// Only public-key lookups are supported.
	NotSupported,
	/// The key could not be read: keystore not loaded, I/O, KMS or decryption failure.
	Unreadable(String),
}

/// Reads the private key stored for `pk`. `decrypt` turns the stored bytes into the seed.
fn read_private_key<C: Signing>(
	container: &KeystoreContainer,
	pk: PublicKey,
	secp: &Secp256k1<C>,
	decrypt: impl FnOnce(Vec<u8>) -> Result<Vec<u8>>,
) -> Result<Option<PrivateKey>, KeystoreError> {
	let unreadable = |reason: String| KeystoreError::Unreadable(reason);
	let db = container.try_db().map_err(|e| unreadable(e.to_string()))?;
	let public =
		AppPublic::from_slice(pk.inner.serialize().as_slice()).expect(KEYSTORE_INTERNAL_ERROR);
	let Some(value) = db
		.raw_keystore_value::<AppPair>(&public)
		.map_err(|e| unreadable(format!("{e:?}")))?
	else {
		return Ok(None);
	};
	let stored = hex::decode(value.as_bytes()).map_err(|e| unreadable(e.to_string()))?;
	let mut seed = decrypt(stored).map_err(|e| unreadable(e.to_string()))?;
	let private_key = PrivateKey::from_slice(&seed, container.network);
	seed.zeroize();
	let private_key = private_key.map_err(|e| unreadable(e.to_string()))?;
	if private_key.public_key(secp) != pk {
		return Err(unreadable(KEYSTORE_DECRYPTION_ERROR.into()));
	}
	Ok(Some(private_key))
}

/// Signs `psbt` with `keys`, all or nothing.
///
/// rust-bitcoin treats a `get_key` error as "key not found" and signs the remaining inputs, so a
/// transient KMS or keystore failure would yield a partially signed PSBT that is never signed
/// again once submitted. If any key could not be read, the PSBT is left unsigned instead and is
/// retried on the next tick.
fn sign_all_or_nothing<K: GetKey<Error = KeystoreError>>(
	keys: &K,
	psbt: &mut Psbt,
) -> Result<SigningKeysMap, (SigningKeysMap, SigningErrors)> {
	struct Tracking<'a, K> {
		keys: &'a K,
		unreadable: Cell<bool>,
	}
	impl<K: GetKey<Error = KeystoreError>> GetKey for Tracking<'_, K> {
		type Error = KeystoreError;

		fn get_key<C: Signing>(
			&self,
			key_request: KeyRequest,
			secp: &Secp256k1<C>,
		) -> Result<Option<PrivateKey>, Self::Error> {
			// the PSBT is left unsigned anyway; avoid further KMS calls (e.g. while throttled)
			if self.unreadable.get() {
				return Ok(None);
			}
			let result = self.keys.get_key(key_request, secp);
			if let Err(KeystoreError::Unreadable(reason)) = &result {
				log::error!(
					target: LOG_TARGET,
					"-[{}] ❗️ Vault key unreadable, PSBT left unsigned: {}",
					sub_display_format(SUB_LOG_TARGET),
					reason
				);
				self.unreadable.set(true);
			}
			result
		}
	}

	let tracking = Tracking { keys, unreadable: Cell::new(false) };
	let unsigned = psbt.clone();
	let result = psbt.sign(&tracking, &Secp256k1::new());
	if tracking.unreadable.get() {
		*psbt = unsigned;
		return Ok(SigningKeysMap::new());
	}
	result
}

#[async_trait::async_trait]
/// A trait for managing keypairs.
pub trait KeypairStorageT: Send + Sync {
	/// Load the keystore for the given round.
	async fn load(&mut self, round: u32);

	/// Load the keystore for the given round (version 1).
	async fn load_v1(&mut self, round: u32, secret: Option<SecretString>);

	/// Get the database of the keystore.
	async fn db(&self) -> Arc<LocalKeystore>;

	/// Sign the given PSBT.
	async fn sign_psbt(&self, psbt: &mut Psbt) -> bool {
		let before_sign = psbt.clone();
		let result = self.sign_psbt_inner(psbt).await;
		let signed = psbt.inputs != before_sign.inputs;
		match result {
			// nothing signed: no key of this relayer, or a key could not be read (logged). Told
			// by the PSBT, as rust-bitcoin maps every input even when it holds no key for it.
			Ok(_) if !signed => {},
			Ok(keys) => {
				log::info!(
					target: LOG_TARGET,
					"-[{}] 🔐 Successfully signed psbt. Succeeded({:?})",
					sub_display_format(SUB_LOG_TARGET),
					keys.len()
				);
			},
			Err((keys, errors)) => {
				log::info!(
					target: LOG_TARGET,
					"-[{}] 🔐 Partially signed psbt. Succeeded({:?}) / Failed({:?})",
					sub_display_format(SUB_LOG_TARGET),
					keys.len(),
					errors.len()
				);
			},
		}
		signed
	}

	async fn sign_psbt_inner(
		&self,
		psbt: &mut Psbt,
	) -> Result<SigningKeysMap, (SigningKeysMap, SigningErrors)>;

	/// Create and store a new keypair.
	async fn create_new_keypair(&self) -> Result<PublicKey> {
		let pair = sp_application_crypto::ecdsa::Pair::generate();
		let public_key = pair.0.public().0;
		self.insert_key(&public_key, &self.encrypt_key(&pair.1).await?).await?;
		Ok(PublicKey::from_slice(&public_key).expect(KEYSTORE_INTERNAL_ERROR))
	}

	/// List public keys.
	async fn keys(&self) -> Vec<Vec<u8>>;

	/// Get the raw keystore value for the given key.
	async fn raw_keystore_value(&self, key: &[u8]) -> Option<String>;

	/// Encrypt the given key using the secret.
	async fn encrypt_key(&self, key: &[u8]) -> Result<Vec<u8>>;

	/// Decrypt the given key using the secret.
	async fn decrypt_key(&self, key: &[u8]) -> Result<Vec<u8>>;

	/// Insert the given key into the keystore.
	async fn insert_key(&self, public_key: &[u8], private_key: &[u8]) -> Result<()>;

	#[cfg(test)]
	async fn test_get_key(
		&self,
		key_request: KeyRequest,
	) -> Result<Option<PrivateKey>, KeystoreError>;
}

#[derive(Clone)]
/// A wrapper for a keypair manager.
pub struct KeypairStorage(Arc<RwLock<dyn KeypairStorageT>>, Arc<RwLock<u32>>);

impl KeypairStorage {
	pub fn new(inner: Arc<RwLock<dyn KeypairStorageT>>) -> Self {
		Self(inner, Arc::new(RwLock::new(0)))
	}

	pub async fn loaded_round(&self) -> u32 {
		*self.1.read().await
	}
}

#[async_trait::async_trait]
impl KeypairStorageT for KeypairStorage {
	async fn load(&mut self, round: u32) {
		self.0.write().await.load(round).await;
		*self.1.write().await = round;
	}

	async fn load_v1(&mut self, round: u32, secret: Option<SecretString>) {
		self.0.write().await.load_v1(round, secret).await;
		*self.1.write().await = round;
	}

	async fn db(&self) -> Arc<LocalKeystore> {
		self.0.read().await.db().await
	}

	async fn sign_psbt_inner(
		&self,
		psbt: &mut Psbt,
	) -> Result<SigningKeysMap, (SigningKeysMap, SigningErrors)> {
		self.0.read().await.sign_psbt_inner(psbt).await
	}

	async fn keys(&self) -> Vec<Vec<u8>> {
		self.0.read().await.keys().await
	}

	async fn raw_keystore_value(&self, key: &[u8]) -> Option<String> {
		self.0.read().await.raw_keystore_value(key).await
	}

	async fn encrypt_key(&self, key: &[u8]) -> Result<Vec<u8>> {
		self.0.read().await.encrypt_key(key).await
	}

	async fn decrypt_key(&self, key: &[u8]) -> Result<Vec<u8>> {
		self.0.read().await.decrypt_key(key).await
	}

	async fn insert_key(&self, public_key: &[u8], private_key: &[u8]) -> Result<()> {
		self.0.write().await.insert_key(public_key, private_key).await
	}

	#[cfg(test)]
	async fn test_get_key(
		&self,
		key_request: KeyRequest,
	) -> Result<Option<PrivateKey>, KeystoreError> {
		self.0.read().await.test_get_key(key_request).await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use array_bytes::Hexify;
	use miniscript::bitcoin::{Network, PublicKey, psbt::KeyRequest};
	use sc_keystore::Keystore;
	use sp_application_crypto::Pair;
	use sp_core::{ByteArray, crypto::SecretString, testing::ECDSA};
	use std::{str::FromStr as _, sync::Arc};

	#[tokio::test]
	async fn test_encrypt_decrypt() {
		let mut keypair_storage = KeypairStorage::new(PasswordKeypairStorage::new(
			"../keys".into(),
			Network::Regtest,
			Some(SecretString::from_str("test").unwrap()),
		));
		keypair_storage.load(1).await;

		let pair = sp_application_crypto::ecdsa::Pair::generate();
		let public = pair.0.public();
		let private = pair.0.to_raw_vec();

		println!("public -> {:?}", public);
		println!("private -> {:?}", hex::encode(private.clone()));

		let encrypted = keypair_storage.encrypt_key(private.as_slice()).await.unwrap();
		println!("encrypted -> {:?}", hex::encode(encrypted.clone()));

		let decrypted = keypair_storage.decrypt_key(&encrypted).await.unwrap();
		println!("decrypted -> {:?}", hex::encode(decrypted));
	}

	#[tokio::test]
	async fn test_decrypt_pw() {
		let mut keypair_storage = KeypairStorage::new(PasswordKeypairStorage::new(
			"../keys".into(),
			Network::Regtest,
			Some(SecretString::from_str("test").unwrap()),
		));
		keypair_storage.load(1).await;

		let keys = keypair_storage.keys().await;
		println!("keys -> {:?}", keys);

		let raw_key = keypair_storage.raw_keystore_value(&keys[0]).await.unwrap();

		println!("public key -> {:?}", hex::encode(keys[0].clone()));

		let decrypted_key = keypair_storage
			.decrypt_key(&hex::decode(raw_key.as_bytes()).unwrap())
			.await
			.unwrap();
		println!("private key -> {:?}", hex::encode(decrypted_key));
	}

	#[tokio::test]
	async fn test_decrypt_kms() {
		let aws_client = Arc::new(aws_sdk_kms::Client::new(
			&aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await,
		));
		let mut keypair_storage = KeypairStorage::new(KmsKeypairStorage::new(
			"../keys".into(),
			Network::Regtest,
			"".into(),
			aws_client,
		));
		keypair_storage.load(1).await;

		let keys = keypair_storage.keys().await;
		println!("keys -> {:?}", keys);

		let raw_key = keypair_storage.raw_keystore_value(&keys[0]).await.unwrap();

		println!("public key -> {:?}", hex::encode(&keys[0]));

		let decrypted_key = keypair_storage
			.decrypt_key(&hex::decode(raw_key.as_bytes()).unwrap())
			.await
			.unwrap();
		println!("private key -> {:?}", hex::encode(decrypted_key));
	}

	#[tokio::test]
	async fn test_create_new_keypair_v1() {
		let secret = SecretString::from_str("test").unwrap();
		let mut keypair_storage = KeypairStorage::new(PasswordKeypairStorage::new(
			"../keys".into(),
			Network::Regtest,
			Some(secret.clone()),
		));

		keypair_storage.load_v1(1, Some(secret)).await;
		let key = keypair_storage.db().await.ecdsa_generate_new(ECDSA, None).unwrap();
		println!("key -> {:?}", key);
	}

	#[tokio::test]
	async fn test_create_new_keypair_pw() {
		let mut keypair_storage = KeypairStorage::new(PasswordKeypairStorage::new(
			"../keys".into(),
			Network::Regtest,
			Some(SecretString::from_str("test").unwrap()),
		));
		keypair_storage.load(1).await;
		keypair_storage.create_new_keypair().await.unwrap();

		let keys = keypair_storage.keys().await;
		println!("keys -> {:?}", keys);

		let raw_key = keypair_storage.raw_keystore_value(&keys[0]).await.unwrap();
		println!("raw_key -> {:?}", raw_key);

		println!("public key -> {:?}", hex::encode(&keys[0]));

		let decrypted_key = keypair_storage
			.decrypt_key(&hex::decode(raw_key.as_bytes()).unwrap())
			.await
			.unwrap();
		println!("private key -> {:?}", hex::encode(decrypted_key));
	}

	#[tokio::test]
	async fn test_create_new_keypair_kms() {
		let aws_client = Arc::new(aws_sdk_kms::Client::new(
			&aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await,
		));
		let mut keypair_storage = KeypairStorage::new(KmsKeypairStorage::new(
			"../keys".into(),
			Network::Regtest,
			"".into(),
			aws_client,
		));
		keypair_storage.load(1).await;
		keypair_storage.create_new_keypair().await.unwrap();

		let keys = keypair_storage.keys().await;
		println!("keys -> {:?}", keys);

		let raw_key = keypair_storage.raw_keystore_value(&keys[0]).await.unwrap();
		println!("raw_key -> {:?}", raw_key);

		println!("public key -> {:?}", hex::encode(&keys[0]));

		let decrypted_key = keypair_storage
			.decrypt_key(&hex::decode(raw_key.as_bytes()).unwrap())
			.await
			.unwrap();
		println!("private key -> {:?}", hex::encode(decrypted_key));
	}

	#[tokio::test]
	async fn test_load_sc_keystore() {
		let keystore =
			sc_keystore::LocalKeystore::open("../keys/1", Some(SecretString::new("test".into())))
				.unwrap();

		let mut keys = vec![];
		for i in 0..3 {
			let key = keystore.ecdsa_generate_new(ECDSA, None).unwrap();
			println!("key{i} -> {:?}", PublicKey::from_slice(key.as_ref()));
			keys.push(key);
		}

		let mut keypair_storage = KeypairStorage::new(PasswordKeypairStorage::new(
			"../keys".into(),
			Network::Regtest,
			Some(SecretString::from_str("test").unwrap()),
		));
		keypair_storage.load(1).await;
		for key in keys {
			let pk = PublicKey::from_slice(key.as_slice()).unwrap();
			println!(
				"loaded -> {:?}:{:?}",
				pk,
				keypair_storage.test_get_key(KeyRequest::Pubkey(pk)).await.unwrap()
			);
		}
	}

	#[test]
	fn test_array_bytes_to_hex() {
		let a = [
			145, 25, 69, 113, 185, 112, 97, 20, 82, 14, 62, 68, 237, 185, 221, 252, 184, 230, 7,
			128, 53, 132, 90, 165, 110, 159, 153, 213, 245, 90, 181, 155,
		];
		println!("a.len -> {:?}", a.len());
		println!("b -> {:?}", a.hexify_prefixed());
	}

	mod all_or_nothing {
		use super::super::*;
		use miniscript::bitcoin::{
			Amount, ScriptBuf, Transaction, TxIn, TxOut,
			absolute::LockTime,
			bip32::{DerivationPath, Fingerprint},
			secp256k1::SecretKey,
			transaction::Version,
		};

		/// Returns `readable` keys and fails on `unreadable` like a throttled KMS call.
		struct Keys {
			readable: Vec<PrivateKey>,
			unreadable: Option<PublicKey>,
			/// public-key lookups that reached the keystore (each one a KMS call in production)
			lookups: Cell<usize>,
		}

		impl Keys {
			fn new(readable: Vec<PrivateKey>, unreadable: Option<&PrivateKey>) -> Self {
				let unreadable = unreadable.map(|sk| sk.public_key(&Secp256k1::new()));
				Self { readable, unreadable, lookups: Cell::new(0) }
			}
		}

		impl GetKey for Keys {
			type Error = KeystoreError;

			fn get_key<C: Signing>(
				&self,
				key_request: KeyRequest,
				secp: &Secp256k1<C>,
			) -> Result<Option<PrivateKey>, Self::Error> {
				let KeyRequest::Pubkey(pk) = key_request else {
					return Err(KeystoreError::NotSupported);
				};
				self.lookups.set(self.lookups.get() + 1);
				if Some(pk) == self.unreadable {
					return Err(KeystoreError::Unreadable("KMS throttled".into()));
				}
				Ok(self.readable.iter().find(|sk| sk.public_key(secp) == pk).copied())
			}
		}

		fn key(byte: u8) -> PrivateKey {
			PrivateKey::new(SecretKey::from_slice(&[byte; 32]).unwrap(), Network::Regtest)
		}

		/// A PSBT with one P2WPKH input per key.
		fn psbt(keys: &[PrivateKey]) -> Psbt {
			let secp = Secp256k1::new();
			let tx = Transaction {
				version: Version::TWO,
				lock_time: LockTime::ZERO,
				input: vec![TxIn::default(); keys.len()],
				output: vec![],
			};
			let mut psbt = Psbt::from_unsigned_tx(tx).unwrap();
			for (input, sk) in psbt.inputs.iter_mut().zip(keys) {
				let pk = sk.public_key(&secp);
				input.witness_utxo = Some(TxOut {
					value: Amount::from_sat(10_000),
					script_pubkey: ScriptBuf::new_p2wpkh(&pk.wpubkey_hash().unwrap()),
				});
				input
					.bip32_derivation
					.insert(pk.inner, (Fingerprint::default(), DerivationPath::default()));
			}
			psbt
		}

		#[test]
		fn every_input_is_signed_when_every_key_is_readable() {
			let (a, b) = (key(1), key(2));
			let mut psbt = psbt(&[a, b]);
			let signed = sign_all_or_nothing(&Keys::new(vec![a, b], None), &mut psbt).unwrap();
			assert_eq!(signed.len(), 2);
			assert!(psbt.inputs.iter().all(|input| input.partial_sigs.len() == 1));
		}

		#[test]
		fn one_unreadable_key_leaves_the_whole_psbt_unsigned() {
			let (a, b) = (key(1), key(2));
			let unsigned = psbt(&[a, b]);
			let mut psbt = unsigned.clone();
			let keys = Keys::new(vec![a], Some(&b));

			let signed = sign_all_or_nothing(&keys, &mut psbt).unwrap();
			assert!(signed.is_empty());
			// rust-bitcoin alone would have signed input 0 and skipped input 1
			assert_eq!(psbt, unsigned);
		}

		#[test]
		fn keys_are_not_looked_up_after_the_first_unreadable_one() {
			let (a, b, c) = (key(1), key(2), key(3));
			let mut psbt = psbt(&[a, b, c]);
			let keys = Keys::new(vec![b, c], Some(&a));

			sign_all_or_nothing(&keys, &mut psbt).unwrap();
			// input 0 fails; inputs 1 and 2 must not trigger more KMS calls
			assert_eq!(keys.lookups.get(), 1);
		}
	}
}
