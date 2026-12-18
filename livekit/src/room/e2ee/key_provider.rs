// Copyright 2025 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use libwebrtc::native::frame_cryptor as fc;
use std::sync::{
    atomic::{AtomicI32, Ordering},
    Arc,
};

use crate::id::ParticipantIdentity;

pub use libwebrtc::native::frame_cryptor::KeyDerivationAlgorithm;

pub const DEFAULT_RATCHET_SALT: &str = "LKFrameEncryptionKey";
pub const DEFAULT_RATCHET_WINDOW_SIZE: i32 = 16;
pub const DEFAULT_FAILURE_TOLERANCE: i32 = -1; // no tolerance by default
pub const DEFAULT_KEY_RING_SIZE: i32 = 16;
pub const MAX_KEY_RING_SIZE: i32 = fc::MAX_KEY_RING_SIZE;
pub const DEFAULT_KEY_DERIVATION_ALGORITHM: KeyDerivationAlgorithm = KeyDerivationAlgorithm::PBKDF2;

#[derive(Clone)]
pub struct KeyProviderOptions {
    pub ratchet_window_size: i32,
    pub ratchet_salt: Vec<u8>,
    pub failure_tolerance: i32,
    pub key_ring_size: i32,
    pub key_derivation_algorithm: KeyDerivationAlgorithm,
}

impl Default for KeyProviderOptions {
    fn default() -> Self {
        Self {
            ratchet_window_size: DEFAULT_RATCHET_WINDOW_SIZE,
            ratchet_salt: DEFAULT_RATCHET_SALT.to_owned().into_bytes(),
            failure_tolerance: DEFAULT_FAILURE_TOLERANCE,
            key_ring_size: DEFAULT_KEY_RING_SIZE,
            key_derivation_algorithm: DEFAULT_KEY_DERIVATION_ALGORITHM,
        }
    }
}

#[derive(Clone)]
pub struct KeyProvider {
    pub(crate) handle: fc::KeyProvider,
    latest_key_index: Arc<AtomicI32>,
    /// One key for every participant, so a receiver decrypts before it is known whose
    /// track it carries.
    pub(crate) shared: bool,
}

impl KeyProvider {
    /// By default, the key provider is not shared
    pub fn new(options: KeyProviderOptions) -> Self {
        Self {
            handle: fc::KeyProvider::new(fc::KeyProviderOptions {
                shared_key: false,
                ratchet_window_size: options.ratchet_window_size,
                ratchet_salt: options.ratchet_salt,
                failure_tolerance: options.failure_tolerance,
                key_ring_size: options.key_ring_size,
                key_derivation_algorithm: options.key_derivation_algorithm,
            }),
            latest_key_index: Arc::new(AtomicI32::new(0)),
            shared: false,
        }
    }

    pub fn with_shared_key(options: KeyProviderOptions, shared_key: Vec<u8>) -> Self {
        let handle = fc::KeyProvider::new(fc::KeyProviderOptions {
            shared_key: true,
            ratchet_window_size: options.ratchet_window_size,
            ratchet_salt: options.ratchet_salt,
            failure_tolerance: options.failure_tolerance,
            key_ring_size: options.key_ring_size,
            key_derivation_algorithm: options.key_derivation_algorithm,
        });
        handle.set_shared_key(0, shared_key);
        Self { handle, latest_key_index: Arc::new(AtomicI32::new(0)), shared: true }
    }

    pub fn key_ring_size(&self) -> i32 {
        self.handle.key_ring_size()
    }

    pub fn set_shared_key(&self, shared_key: Vec<u8>, key_index: i32) -> bool {
        if self.handle.set_shared_key(key_index, shared_key) {
            self.latest_key_index.store(key_index, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn ratchet_shared_key(&self, key_index: i32) -> Option<Vec<u8>> {
        self.handle.ratchet_shared_key(key_index)
    }

    pub fn get_shared_key(&self, key_index: i32) -> Option<Vec<u8>> {
        self.handle.get_shared_key(key_index)
    }

    pub fn set_key(&self, identity: &ParticipantIdentity, key_index: i32, key: Vec<u8>) -> bool {
        if self.handle.set_key(identity.to_string(), key_index, key) {
            self.latest_key_index.store(key_index, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn ratchet_key(&self, identity: &ParticipantIdentity, key_index: i32) -> Option<Vec<u8>> {
        self.handle.ratchet_key(identity.to_string(), key_index)
    }

    pub fn get_key(&self, identity: &ParticipantIdentity, key_index: i32) -> Option<Vec<u8>> {
        self.handle.get_key(identity.to_string(), key_index)
    }

    pub fn set_sif_trailer(&self, trailer: Vec<u8>) {
        self.handle.set_sif_trailer(trailer);
    }

    pub fn get_latest_key_index(&self) -> i32 {
        self.latest_key_index.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_key_provider_options_defaults() {
        let options = KeyProviderOptions::default();
        assert_eq!(options.key_ring_size, DEFAULT_KEY_RING_SIZE);
        assert_eq!(options.ratchet_window_size, DEFAULT_RATCHET_WINDOW_SIZE);
        assert_eq!(MAX_KEY_RING_SIZE, 256);
    }

    #[test]
    fn test_key_index_boundaries() {
        let key_provider =
            KeyProvider::new(KeyProviderOptions { key_ring_size: 256, ..Default::default() });
        let identity = ParticipantIdentity::from("p".to_owned());
        assert_eq!(key_provider.key_ring_size(), 256);

        for index in [0, 255] {
            assert!(key_provider.set_key(&identity, index, vec![7u8; 32]));
            assert_eq!(key_provider.get_key(&identity, index), Some(vec![7u8; 32]));
        }
        for index in [-1, 256] {
            assert!(!key_provider.set_key(&identity, index, vec![7u8; 32]));
            assert_eq!(key_provider.get_key(&identity, index), None);
        }
    }

    #[test]
    fn test_key_ring_size_is_clamped_to_256() {
        let key_provider =
            KeyProvider::new(KeyProviderOptions { key_ring_size: 300, ..Default::default() });
        assert_eq!(key_provider.key_ring_size(), 256);
    }
}
