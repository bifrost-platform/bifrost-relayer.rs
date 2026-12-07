use super::*;
use miniscript::bitcoin::psbt::SigningKeysMap;

#[derive(Clone)]
/// A keystore for password-based keypairs.
pub struct PasswordKeypairStorage {
	/// The keystore container.
	pub inner: KeystoreContainer,
	/// The secret for encryption/decryption.
	pub secret: Option<SecretString>,
}

impl PasswordKeypairStorage {
	pub fn new(path: String, network: Network, secret: Option<SecretString>) -> Arc<RwLock<Self>> {
		if secret.is_none() {
			log::warn!(
				target: LOG_TARGET,
				"-[{}] ⚠️  No keystore password or KMS key is configured: Bitcoin vault private keys \
				 in {} are stored and read as plain hex. Set keystore_config.password or \
				 keystore_config.kms_key_id.",
				sub_display_format(SUB_LOG_TARGET),
				path,
			);
		}
		Arc::new(RwLock::new(Self { inner: KeystoreContainer::new(path, network), secret }))
	}
}

#[async_trait::async_trait]
impl KeypairStorageT for PasswordKeypairStorage {
	async fn load(&mut self, round: u32) {
		self.inner.load(round);
	}

	async fn load_v1(&mut self, round: u32, secret: Option<SecretString>) {
		self.inner.load_v1(round, secret);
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
		match &self.secret {
			Some(secret) => {
				// Generate a random nonce for AES-GCM
				let nonce = rand::rng().random::<[u8; 12]>();

				// Encrypt the private key
				let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(
					keccak256(secret.expose_secret().as_bytes()).as_slice(),
				));
				let ciphertext = cipher
					.encrypt(Nonce::from_slice(&nonce), key.as_ref())
					.map_err(|_| eyre!(KEYSTORE_INTERNAL_ERROR))?;

				// Combine nonce + ciphertext for storage
				let mut encrypted_key = Vec::with_capacity(nonce.len() + ciphertext.len());
				encrypted_key.extend_from_slice(&nonce);
				encrypted_key.extend_from_slice(&ciphertext);

				Ok(encrypted_key)
			},
			_ => {
				log::warn!(
					target: LOG_TARGET,
					"-[{}] ⚠️  Storing a Bitcoin vault private key unencrypted (no keystore credential)",
					sub_display_format(SUB_LOG_TARGET),
				);
				Ok(key.to_vec())
			},
		}
	}

	async fn decrypt_key(&self, key: &[u8]) -> Result<Vec<u8>> {
		match &self.secret {
			Some(secret) => {
				if key.len() < 12 {
					return Err(eyre!(KEYSTORE_DECRYPTION_ERROR));
				}
				let (nonce, ciphertext) = key.split_at(12);

				// Decrypt the private key
				let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(
					keccak256(secret.expose_secret().as_bytes()).as_slice(),
				));
				cipher
					.decrypt(Nonce::from_slice(nonce), ciphertext)
					.map_err(|_| eyre!(KEYSTORE_DECRYPTION_ERROR))
			},
			_ => Ok(key.to_vec()),
		}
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

impl GetKey for PasswordKeypairStorage {
	type Error = KeystoreError;

	fn get_key<C: Signing>(
		&self,
		key_request: KeyRequest,
		secp: &Secp256k1<C>,
	) -> Result<Option<PrivateKey>, Self::Error> {
		match key_request {
			KeyRequest::Pubkey(pk) => read_private_key(&self.inner, pk, secp, |stored| {
				if self.secret.is_none() {
					return Ok(stored);
				}
				tokio::task::block_in_place(|| {
					tokio::runtime::Handle::current().block_on(self.decrypt_key(&stored))
				})
			}),
			_ => Err(KeystoreError::NotSupported),
		}
	}
}
