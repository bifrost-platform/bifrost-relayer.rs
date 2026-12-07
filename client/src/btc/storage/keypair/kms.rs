use super::*;
use miniscript::bitcoin::psbt::SigningKeysMap;

#[derive(Clone)]
/// A keystore for KMS-based keypairs.
pub struct KmsKeypairStorage {
	/// The keystore container.
	pub inner: KeystoreContainer,
	/// The KMS key ID for encryption/decryption.
	pub key_id: String,
	/// The KMS client.
	pub client: Arc<KmsClient>,
}

impl KmsKeypairStorage {
	pub fn new(
		path: String,
		network: Network,
		key_id: String,
		client: Arc<KmsClient>,
	) -> Arc<RwLock<Self>> {
		Arc::new(RwLock::new(Self { inner: KeystoreContainer::new(path, network), key_id, client }))
	}
}

#[async_trait::async_trait]
impl KeypairStorageT for KmsKeypairStorage {
	async fn load(&mut self, round: u32) {
		self.inner.load(round);
	}

	async fn load_v1(&mut self, _: u32, _: Option<SecretString>) {
		panic!("KMS keystore is not supported for version 1")
	}

	async fn db(&self) -> Arc<LocalKeystore> {
		self.inner.db()
	}

	async fn sign_psbt_inner(
		&self,
		psbt: &mut Psbt,
	) -> Result<SigningKeysMap, (SigningKeysMap, SigningErrors)> {
		sign_all_or_nothing(self, psbt)
	}

	async fn keys(&self) -> Vec<Vec<u8>> {
		self.inner.db().keys(ECDSA).expect("Failed to load keys")
	}

	async fn raw_keystore_value(&self, key: &[u8]) -> Option<String> {
		self.inner
			.db()
			.raw_keystore_value::<AppPair>(
				&AppPublic::from_slice(key).expect(KEYSTORE_INTERNAL_ERROR),
			)
			.expect(KEYSTORE_INTERNAL_ERROR)
	}

	async fn encrypt_key(&self, key: &[u8]) -> Result<Vec<u8>> {
		let encrypted_key = self
			.client
			.encrypt()
			.key_id(self.key_id.clone())
			.plaintext(Blob::new(key))
			.send()
			.await?;
		Ok(encrypted_key
			.ciphertext_blob
			.ok_or_else(|| eyre!("KMS encrypt returned no ciphertext"))?
			.into_inner())
	}

	async fn decrypt_key(&self, key: &[u8]) -> Result<Vec<u8>> {
		let decrypt_result = self
			.client
			.decrypt()
			.key_id(self.key_id.clone())
			.ciphertext_blob(Blob::new(key))
			.send()
			.await?;
		Ok(decrypt_result
			.plaintext
			.ok_or_else(|| eyre!("KMS decrypt returned no plaintext"))?
			.into_inner())
	}

	async fn insert_key(&self, public_key: &[u8], private_key: &[u8]) -> Result<()> {
		self.inner
			.try_db()?
			.insert(ECDSA, &hex::encode(private_key), public_key)
			.map_err(|_| eyre!(KEYSTORE_INTERNAL_ERROR))
	}

	#[cfg(test)]
	async fn test_get_key(
		&self,
		key_request: KeyRequest,
	) -> Result<Option<PrivateKey>, KeystoreError> {
		self.get_key(key_request, &Secp256k1::signing_only())
	}
}

impl GetKey for KmsKeypairStorage {
	type Error = KeystoreError;

	fn get_key<C: Signing>(
		&self,
		key_request: KeyRequest,
		secp: &Secp256k1<C>,
	) -> Result<Option<PrivateKey>, Self::Error> {
		match key_request {
			KeyRequest::Pubkey(pk) => read_private_key(&self.inner, pk, secp, |stored| {
				tokio::task::block_in_place(|| {
					tokio::runtime::Handle::current().block_on(self.decrypt_key(&stored))
				})
			}),
			_ => Err(KeystoreError::NotSupported),
		}
	}
}
