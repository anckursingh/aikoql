//! EncryptedStore — transparent page/WAL encryption wrapper (MRFC-0020 §Storage Encryption).
//!
//! Wraps any `StorageEngine` and encrypts values before writing. Keys remain
//! plaintext (needed for KV lookups). The storage key is used as AAD to bind
//! ciphertext to its key, preventing key-swapping attacks.
//!
//! Write path: Compress(passthrough) → Encrypt → AEAD → inner store
//! Read path:  inner store → Verify AEAD → Decrypt → Decompress(passthrough)

use super::store::{StorageEngine, WriteBatch};
use crate::knowledge::kom::KResult;
use crate::security::crypto::Crypto;
use std::sync::Arc;

pub struct EncryptedStore {
    inner: Arc<dyn StorageEngine>,
    crypto: Arc<Crypto>,
    key: [u8; 32],
}

impl EncryptedStore {
    pub fn new(inner: Arc<dyn StorageEngine>, crypto: Arc<Crypto>, key: [u8; 32]) -> Self {
        EncryptedStore { inner, crypto, key }
    }

    pub fn inner(&self) -> &Arc<dyn StorageEngine> {
        &self.inner
    }

    pub fn crypto(&self) -> &Arc<Crypto> {
        &self.crypto
    }

    pub fn key_bytes(&self) -> [u8; 32] {
        self.key
    }

    fn decrypt_rows(&self, rows: Vec<(Vec<u8>, Vec<u8>)>) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::with_capacity(rows.len());
        for (k, v) in rows {
            let plaintext = self
                .crypto
                .decrypt(&self.key, &v, &k)
                .map_err(|e| crate::knowledge::kom::KError::Store(format!("decrypt: {}", e)))?;
            out.push((k, plaintext));
        }
        Ok(out)
    }
}

impl StorageEngine for EncryptedStore {
    fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
        match self.inner.get(key)? {
            Some(encrypted) => {
                let plaintext = self
                    .crypto
                    .decrypt(&self.key, &encrypted, key)
                    .map_err(|e| crate::knowledge::kom::KError::Store(format!("decrypt: {}", e)))?;
                Ok(Some(plaintext))
            }
            None => Ok(None),
        }
    }

    fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.decrypt_rows(self.inner.scan(prefix)?)
    }

    fn scan_limit(&self, prefix: &[u8], limit: usize) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner
            .scan_limit(prefix, limit)?
            .into_iter()
            .map(|(k, v)| {
                let plaintext = self
                    .crypto
                    .decrypt(&self.key, &v, &k)
                    .map_err(|e| crate::knowledge::kom::KError::Store(format!("decrypt: {e}")))?;
                Ok((k, plaintext))
            })
            .collect()
    }

    /// AG-21 — forward the seek (keys are plaintext; values decrypt as in scan).
    fn scan_from(&self, prefix: &[u8], start: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.decrypt_rows(self.inner.scan_from(prefix, start)?)
    }

    fn predecessor(&self, prefix: &[u8], at: &[u8]) -> KResult<Option<(Vec<u8>, Vec<u8>)>> {
        self.inner
            .predecessor(prefix, at)?
            .map(|(key, encrypted)| {
                self.crypto
                    .decrypt(&self.key, &encrypted, &key)
                    .map(|value| (key, value))
                    .map_err(|e| crate::knowledge::kom::KError::Store(format!("decrypt: {e}")))
            })
            .transpose()
    }

    /// Forward the page: only its rows are read and decrypted.
    fn scan_page(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.decrypt_rows(self.inner.scan_page(prefix, after, limit)?)
    }

    fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
        let mut encrypted_batch = WriteBatch::new();
        for (k, v) in &batch.puts {
            let encrypted = self
                .crypto
                .encrypt(&self.key, v, k)
                .map_err(|e| crate::knowledge::kom::KError::Store(format!("encrypt: {}", e)))?;
            encrypted_batch.put(k.clone(), encrypted);
        }
        for k in &batch.dels {
            encrypted_batch.del(k.clone());
        }
        self.inner.write_batch(&encrypted_batch)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::store::MemoryEngine;
    use super::*;
    use crate::security::crypto::Aes256Gcm;

    #[test]
    fn encrypted_roundtrip() {
        let mem = Arc::new(MemoryEngine::new());
        let crypto = Arc::new(Crypto::new(Box::new(Aes256Gcm::new())));
        let key = crypto.generate_key();
        let store = EncryptedStore::new(mem.clone(), crypto, key);

        let mut batch = WriteBatch::new();
        batch.put(b"hello".to_vec(), b"world".to_vec());
        store.write_batch(&batch).unwrap();

        // Inner store has encrypted data (not plaintext).
        let raw = mem.get(b"hello").unwrap().unwrap();
        assert_ne!(raw, b"world");
        assert!(raw.len() > 30); // version + nonce + ct + tag

        // Outer store decrypts transparently.
        let val = store.get(b"hello").unwrap().unwrap();
        assert_eq!(val, b"world");

        // Missing key returns None.
        assert!(store.get(b"bogus").unwrap().is_none());
    }

    #[test]
    fn encrypted_scan() {
        let mem = Arc::new(MemoryEngine::new());
        let crypto = Arc::new(Crypto::new(Box::new(Aes256Gcm::new())));
        let key = crypto.generate_key();
        let store = EncryptedStore::new(mem, crypto, key);

        let mut batch = WriteBatch::new();
        batch.put(b"a".to_vec(), b"1".to_vec());
        batch.put(b"b".to_vec(), b"2".to_vec());
        store.write_batch(&batch).unwrap();

        let rows = store.scan(b"").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1, b"1");
        assert_eq!(rows[1].1, b"2");
    }

    #[test]
    fn encrypted_delete() {
        let mem = Arc::new(MemoryEngine::new());
        let crypto = Arc::new(Crypto::new(Box::new(Aes256Gcm::new())));
        let key = crypto.generate_key();
        let store = EncryptedStore::new(mem, crypto, key);

        let mut batch = WriteBatch::new();
        batch.put(b"x".to_vec(), b"y".to_vec());
        store.write_batch(&batch).unwrap();

        let mut del_batch = WriteBatch::new();
        del_batch.del(b"x".to_vec());
        store.write_batch(&del_batch).unwrap();

        assert!(store.get(b"x").unwrap().is_none());
    }

    #[test]
    fn encrypted_data_is_opaque_in_inner_store() {
        let mem = Arc::new(MemoryEngine::new());
        let crypto = Arc::new(Crypto::new(Box::new(Aes256Gcm::new())));
        let key = crypto.generate_key();
        let store = EncryptedStore::new(mem.clone(), crypto, key);

        store
            .write_batch(&WriteBatch {
                puts: vec![(b"secret".to_vec(), b"classified".to_vec())],
                dels: vec![],
            })
            .unwrap();

        // Verify the inner store contains NO plaintext.
        let raw = mem.get(b"secret").unwrap().unwrap();
        let raw_str = String::from_utf8_lossy(&raw);
        assert!(
            !raw_str.contains("classified"),
            "plaintext leaked to inner store: {}",
            raw_str
        );
        assert!(
            !raw_str.contains("secret"),
            "key leaked to inner store: {}",
            raw_str
        );
        // Must start with version byte 0x01.
        assert_eq!(raw[0], 0x01, "version byte missing");
    }

    /// An inner engine that counts whole-prefix reads: a page must never fall back to one.
    struct NoWholeScans {
        inner: MemoryEngine,
        whole: std::sync::atomic::AtomicUsize,
    }

    impl StorageEngine for NoWholeScans {
        fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
            self.inner.get(key)
        }
        fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.whole.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.scan(prefix)
        }
        fn scan_from(&self, prefix: &[u8], start: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.whole.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.scan_from(prefix, start)
        }
        fn predecessor(&self, prefix: &[u8], at: &[u8]) -> KResult<Option<(Vec<u8>, Vec<u8>)>> {
            self.inner.predecessor(prefix, at)
        }
        fn scan_page(
            &self,
            prefix: &[u8],
            after: Option<&[u8]>,
            limit: usize,
        ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
            self.inner.scan_page(prefix, after, limit)
        }
        fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
            self.inner.write_batch(batch)
        }
    }

    #[test]
    fn encrypted_scan_page_forwards_the_page_and_decrypts_only_it() {
        let inner = Arc::new(NoWholeScans {
            inner: MemoryEngine::new(),
            whole: Default::default(),
        });
        let crypto = Arc::new(Crypto::new(Box::new(Aes256Gcm::new())));
        let key = crypto.generate_key();
        let store = EncryptedStore::new(inner.clone(), crypto, key);
        let mut batch = WriteBatch::new();
        for i in 0..20u8 {
            batch.put(vec![b'p', i], vec![i]);
        }
        batch.put(b"q".to_vec(), b"x".to_vec());
        store.write_batch(&batch).unwrap();
        let page = store.scan_page(b"p", Some(&[b'p', 4]), 3).unwrap();
        assert_eq!(
            page,
            vec![
                (vec![b'p', 5], vec![5]),
                (vec![b'p', 6], vec![6]),
                (vec![b'p', 7], vec![7])
            ]
        );
        let walked = crate::storage::store::tests::page_all(&store, b"p", 6);
        assert_eq!(walked, (0..20u8).map(|i| vec![b'p', i]).collect::<Vec<_>>());
        assert_eq!(
            inner.whole.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a page read the whole prefix underneath"
        );
    }

    #[test]
    fn encrypted_predecessor_forwards_one_seek_without_whole_scan() {
        let inner = Arc::new(NoWholeScans {
            inner: MemoryEngine::new(),
            whole: Default::default(),
        });
        let crypto = Arc::new(Crypto::new(Box::new(Aes256Gcm::new())));
        let key = crypto.generate_key();
        let store = EncryptedStore::new(inner.clone(), crypto, key);
        let mut batch = WriteBatch::new();
        for i in 0..100u8 {
            batch.put(vec![b'h', i], vec![i]);
        }
        store.write_batch(&batch).unwrap();
        assert_eq!(
            store.predecessor(b"h", &[b'h', 90]).unwrap(),
            Some((vec![b'h', 90], vec![90]))
        );
        assert_eq!(inner.whole.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}
