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

use std::sync::Arc;

use crate::impl_thread_safety;

#[cxx::bridge(namespace = "livekit_ffi")]
pub mod ffi {

    #[derive(Debug)]
    pub struct KeyProviderOptions {
        pub shared_key: bool,
        pub ratchet_window_size: i32,
        pub ratchet_salt: Vec<u8>,
        pub failure_tolerance: i32,
        pub key_ring_size: i32,
        pub key_derivation_algorithm: KeyDerivationAlgorithm,
    }

    #[derive(Debug)]
    #[repr(i32)]
    pub enum KeyDerivationAlgorithm {
        PBKDF2 = 0,
        HKDF,
    }

    #[derive(Debug)]
    #[repr(i32)]
    pub enum Algorithm {
        AesGcm = 0,
        AesCbc,
    }

    #[derive(Debug)]
    #[repr(i32)]
    pub enum FrameCryptionState {
        New = 0,
        Ok,
        EncryptionFailed,
        DecryptionFailed,
        MissingKey,
        KeyRatcheted,
        InternalError,
    }

    #[derive(Debug)]
    pub struct EncryptedPacket {
        pub data: Vec<u8>,
        pub iv: Vec<u8>,
        pub key_index: u32,
    }

    unsafe extern "C++" {
        include!("livekit/frame_cryptor.h");

        pub type KeyProvider;

        pub fn new_key_provider(options: KeyProviderOptions) -> SharedPtr<KeyProvider>;

        pub fn set_shared_key(self: &KeyProvider, key_index: i32, key: Vec<u8>) -> bool;

        pub fn ratchet_shared_key(self: &KeyProvider, key_index: i32) -> Result<Vec<u8>>;

        pub fn get_shared_key(self: &KeyProvider, key_index: i32) -> Result<Vec<u8>>;

        pub fn set_sif_trailer(&self, trailer: Vec<u8>);

        pub fn add_receiver(self: &KeyProvider, id: String);

        pub fn bind_receiver(self: &KeyProvider, id: String, participant_id: String);

        pub fn remove_receiver(self: &KeyProvider, id: String);

        pub fn set_key(
            self: &KeyProvider,
            participant_id: String,
            key_index: i32,
            key: Vec<u8>,
        ) -> bool;

        pub fn ratchet_key(
            self: &KeyProvider,
            participant_id: String,
            key_index: i32,
        ) -> Result<Vec<u8>>;

        pub fn get_key(
            self: &KeyProvider,
            participant_id: String,
            key_index: i32,
        ) -> Result<Vec<u8>>;

        pub fn key_ring_size(self: &KeyProvider) -> i32;
    }

    unsafe extern "C++" {
        include!("livekit/frame_cryptor.h");
        include!("livekit/rtp_sender.h");
        include!("livekit/rtp_receiver.h");
        include!("livekit/peer_connection_factory.h");
        include!("livekit/packet_trailer.h");

        type RtpSender = crate::rtp_sender::ffi::RtpSender;
        type RtpReceiver = crate::rtp_receiver::ffi::RtpReceiver;
        type PeerConnectionFactory = crate::peer_connection_factory::ffi::PeerConnectionFactory;
        type PacketTrailerHandler = crate::packet_trailer::ffi::PacketTrailerHandler;

        pub type FrameCryptor;

        pub fn new_frame_cryptor_for_rtp_sender(
            peer_factory: SharedPtr<PeerConnectionFactory>,
            participant_id: String,
            algorithm: Algorithm,
            key_provider: SharedPtr<KeyProvider>,
            sender: SharedPtr<RtpSender>,
        ) -> SharedPtr<FrameCryptor>;

        pub fn new_frame_cryptor_for_rtp_receiver(
            peer_factory: SharedPtr<PeerConnectionFactory>,
            participant_id: String,
            algorithm: Algorithm,
            key_provider: SharedPtr<KeyProvider>,
            receiver: SharedPtr<RtpReceiver>,
        ) -> SharedPtr<FrameCryptor>;

        pub fn set_enabled(self: &FrameCryptor, enabled: bool);

        pub fn enabled(self: &FrameCryptor) -> bool;

        pub fn set_key_index(self: &FrameCryptor, index: i32);

        pub fn key_index(self: &FrameCryptor) -> i32;

        pub fn participant_id(self: &FrameCryptor) -> String;

        pub fn register_observer(
            self: &FrameCryptor,
            observer: Box<RtcFrameCryptorObserverWrapper>,
        );

        pub fn unregister_observer(self: &FrameCryptor);

        pub fn set_packet_trailer_handler(
            self: &FrameCryptor,
            handler: SharedPtr<PacketTrailerHandler>,
        );
    }

    unsafe extern "C++" {
        include!("livekit/frame_cryptor.h");

        pub type DataPacketCryptor;

        pub fn new_data_packet_cryptor(
            algorithm: Algorithm,
            key_provider: SharedPtr<KeyProvider>,
        ) -> SharedPtr<DataPacketCryptor>;

        pub fn encrypt_data_packet(
            self: &DataPacketCryptor,
            participant_id: String,
            key_index: u32,
            data: Vec<u8>,
        ) -> Result<EncryptedPacket>;

        pub fn decrypt_data_packet(
            self: &DataPacketCryptor,
            participant_id: String,
            encrypted_packet: &EncryptedPacket,
        ) -> Result<Vec<u8>>;
    }

    extern "Rust" {
        type RtcFrameCryptorObserverWrapper;

        fn on_frame_cryption_state_change(
            self: &RtcFrameCryptorObserverWrapper,
            participant_id: String,
            state: FrameCryptionState,
        );
    }
} // namespace livekit_ffi

impl_thread_safety!(ffi::FrameCryptor, Send + Sync);
impl_thread_safety!(ffi::KeyProvider, Send + Sync);
impl_thread_safety!(ffi::DataPacketCryptor, Send + Sync);

use ffi::FrameCryptionState;

// Re-export the EncryptedPacket for convenience
pub use ffi::EncryptedPacket;

pub trait RtcFrameCryptorObserver: Send + Sync {
    fn on_frame_cryption_state_change(&self, participant_id: String, state: FrameCryptionState);
}

pub struct RtcFrameCryptorObserverWrapper {
    observer: Arc<dyn RtcFrameCryptorObserver>,
}

impl RtcFrameCryptorObserverWrapper {
    pub fn new(observer: Arc<dyn RtcFrameCryptorObserver>) -> Self {
        Self { observer }
    }

    fn on_frame_cryption_state_change(
        self: &RtcFrameCryptorObserverWrapper,
        participant_id: String,
        state: FrameCryptionState,
    ) {
        self.observer.on_frame_cryption_state_change(participant_id, state);
    }
}

/// High-level Rust wrapper for data packet cryptor functionality
pub struct DataPacketCryptor {
    inner: cxx::SharedPtr<ffi::DataPacketCryptor>,
}

impl DataPacketCryptor {
    /// Create a new data packet cryptor with the specified algorithm and key provider
    pub fn new(algorithm: ffi::Algorithm, key_provider: cxx::SharedPtr<ffi::KeyProvider>) -> Self {
        Self { inner: ffi::new_data_packet_cryptor(algorithm, key_provider) }
    }

    /// Encrypt data for a specific participant
    pub fn encrypt(
        &self,
        participant_id: &str,
        key_index: u32,
        data: &[u8],
    ) -> Result<ffi::EncryptedPacket, Box<dyn std::error::Error>> {
        let data_vec: Vec<u8> = data.to_vec();
        match self.inner.encrypt_data_packet(participant_id.to_string(), key_index, data_vec) {
            Ok(packet) => Ok(packet),
            Err(e) => Err(format!("Encryption failed: {}", e).into()),
        }
    }

    /// Decrypt an encrypted packet for a specific participant
    pub fn decrypt(
        &self,
        participant_id: &str,
        encrypted_packet: &ffi::EncryptedPacket,
    ) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        match self.inner.decrypt_data_packet(participant_id.to_string(), encrypted_packet) {
            Ok(data) => Ok(data.into_iter().collect()),
            Err(e) => Err(format!("Decryption failed: {}", e).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_data_packet_cryptor_creation() {
        let options = ffi::KeyProviderOptions {
            shared_key: true,
            ratchet_window_size: 16,
            ratchet_salt: vec![],
            failure_tolerance: -1,
            key_ring_size: 16,
            key_derivation_algorithm: ffi::KeyDerivationAlgorithm::HKDF,
        };

        let key_provider = ffi::new_key_provider(options);
        let _cryptor = DataPacketCryptor::new(ffi::Algorithm::AesGcm, key_provider);
    }

    #[test]
    fn test_key_provider_receivers() {
        let options = ffi::KeyProviderOptions {
            shared_key: true,
            ratchet_window_size: 16,
            ratchet_salt: vec![],
            failure_tolerance: -1,
            key_ring_size: 16,
            key_derivation_algorithm: ffi::KeyDerivationAlgorithm::HKDF,
        };
        let kp = ffi::new_key_provider(options);
        assert!(kp.set_shared_key(0, b"shared".to_vec()));
        assert!(kp.set_key("alice".into(), 0, b"alice".to_vec()));
        assert!(kp.set_key("bob".into(), 0, b"bob".to_vec()));
        let key = |id: &str| kp.get_key(id.into(), 0).ok();

        let receiver = "\u{1f}receiver:1";
        kp.add_receiver(receiver.into());
        assert_eq!(key(receiver), Some(b"shared".to_vec()));
        kp.bind_receiver(receiver.into(), "alice".into());
        assert_eq!(key(receiver), Some(b"alice".to_vec()));
        kp.bind_receiver(receiver.into(), "bob".into());
        assert_eq!(key(receiver), Some(b"bob".to_vec()));
        assert_eq!(key("alice"), Some(b"alice".to_vec()));

        // Back on its own handler, which shared-key ratchets still reach.
        kp.bind_receiver(receiver.into(), String::new());
        let ratcheted = kp.ratchet_shared_key(0).unwrap();
        assert_eq!(key(receiver), Some(ratcheted));

        // Data packets look keys up as frames do.
        let cryptor = DataPacketCryptor::new(ffi::Algorithm::AesGcm, kp.clone());
        assert!(cryptor.encrypt(receiver, 0, b"probe").is_ok());
        kp.remove_receiver(receiver.into());
        assert_eq!(key(receiver), None);
        // A late lookup gets no key, and leaves none behind.
        assert!(cryptor.encrypt(receiver, 0, b"probe").is_err());
        assert_eq!(key(receiver), None);
        // A participant whose identity looks like a receiver id is unaffected.
        assert!(cryptor.encrypt("receiver:1", 0, b"probe").is_ok());
    }

    #[test]
    fn test_key_provider_participant_named_shared() {
        let options = ffi::KeyProviderOptions {
            shared_key: true,
            ratchet_window_size: 16,
            ratchet_salt: vec![],
            failure_tolerance: -1,
            key_ring_size: 16,
            key_derivation_algorithm: ffi::KeyDerivationAlgorithm::HKDF,
        };
        let kp = ffi::new_key_provider(options);
        assert!(kp.set_shared_key(0, b"room".to_vec()));
        let key = |id: &str| kp.get_key(id.into(), 0).ok();
        let cryptor = DataPacketCryptor::new(ffi::Algorithm::AesGcm, kp.clone());
        let receiver = "\u{1f}receiver:1";
        kp.add_receiver(receiver.into());
        kp.bind_receiver(receiver.into(), "shared".into());
        assert!(cryptor.encrypt("shared", 0, b"probe").is_ok());
        assert_eq!(key("shared"), Some(b"room".to_vec()));

        // Its ratchets stay its own: the room's key and later participants keep the seed.
        let ratcheted = kp.ratchet_key("shared".into(), 0).unwrap();
        assert_eq!(key(receiver), Some(ratcheted));
        assert_eq!(kp.get_shared_key(0).unwrap(), b"room".to_vec());
        assert!(cryptor.encrypt("bob", 0, b"probe").is_ok());
        assert_eq!(key("bob"), Some(b"room".to_vec()));

        // Shared-key updates still reach it.
        assert!(kp.set_shared_key(0, b"room 2".to_vec()));
        assert_eq!(key("shared"), Some(b"room 2".to_vec()));
        assert_eq!(key(receiver), Some(b"room 2".to_vec()));
    }

    #[test]
    fn test_key_provider_receivers_during_ratchets() {
        struct Provider(cxx::SharedPtr<ffi::KeyProvider>);
        // The native provider is thread-safe; the test only shares it between threads.
        unsafe impl Send for Provider {}
        unsafe impl Sync for Provider {}

        let options = ffi::KeyProviderOptions {
            shared_key: true,
            ratchet_window_size: 16,
            ratchet_salt: vec![],
            failure_tolerance: -1,
            key_ring_size: 16,
            key_derivation_algorithm: ffi::KeyDerivationAlgorithm::HKDF,
        };
        let kp = Provider(ffi::new_key_provider(options));
        assert!(kp.0.set_shared_key(0, b"shared".to_vec()));
        let id = |i| format!("\u{1f}receiver:{i}");
        let (before, rounds) = (20, 10_000);
        for i in 0..before {
            kp.0.add_receiver(id(i));
        }
        // Each round, two shared-key updates race to reach the receivers while a receiver is
        // added; then every receiver must be on the shared key. Only the last update of a run
        // shows in its end state, hence the many short rounds.
        for round in 0..rounds {
            std::thread::scope(|scope| {
                scope.spawn(|| kp.0.ratchet_shared_key(0).unwrap());
                scope.spawn(|| kp.0.set_shared_key(0, format!("key {round}").into_bytes()));
                scope.spawn(|| kp.0.add_receiver(id(before)));
            });
            let shared = kp.0.get_shared_key(0).unwrap();
            for i in 0..=before {
                assert_eq!(kp.0.get_key(id(i), 0).unwrap(), shared, "round {round}, receiver {i}");
            }
            kp.0.remove_receiver(id(before));
        }
    }

    #[test]
    fn test_key_provider_out_of_bounds() {
        let options = ffi::KeyProviderOptions {
            shared_key: true,
            ratchet_window_size: 16,
            ratchet_salt: vec![],
            failure_tolerance: -1,
            key_ring_size: 16,
            key_derivation_algorithm: ffi::KeyDerivationAlgorithm::HKDF,
        };

        let kp = ffi::new_key_provider(options);
        assert_eq!(kp.key_ring_size(), 16);

        // Out-of-bounds indices should fail gracefully instead of aborting the process
        assert!(!kp.set_shared_key(-1, vec![0u8; 32]));
        assert!(!kp.set_shared_key(16, vec![0u8; 32]));
        assert!(!kp.set_shared_key(100, vec![0u8; 32]));

        assert!(kp.get_shared_key(-1).is_err());
        assert!(kp.get_shared_key(16).is_err());
        assert!(kp.ratchet_shared_key(-1).is_err());
        assert!(kp.ratchet_shared_key(16).is_err());

        assert!(!kp.set_key("user1".into(), -1, vec![0u8; 32]));
        assert!(!kp.set_key("user1".into(), 16, vec![0u8; 32]));
        assert!(kp.get_key("user1".into(), -1).is_err());
        assert!(kp.get_key("user1".into(), 16).is_err());
        assert!(kp.ratchet_key("user1".into(), -1).is_err());
        assert!(kp.ratchet_key("user1".into(), 16).is_err());
    }

    #[test]
    fn test_key_provider_ring_size_clamping() {
        // key_ring_size > 256 should clamp to 256, which still fits key index 255
        let options_large = ffi::KeyProviderOptions {
            shared_key: false,
            ratchet_window_size: 16,
            ratchet_salt: vec![],
            failure_tolerance: -1,
            key_ring_size: 512,
            key_derivation_algorithm: ffi::KeyDerivationAlgorithm::PBKDF2,
        };
        let kp_large = ffi::new_key_provider(options_large);
        assert_eq!(kp_large.key_ring_size(), 256);
        assert!(kp_large.set_key("user1".into(), 255, vec![0u8; 32]));
        assert!(!kp_large.set_key("user1".into(), 256, vec![0u8; 32]));
        assert!(!kp_large.set_key("user1".into(), 300, vec![0u8; 32]));

        // key_ring_size <= 0 should clamp to 1
        let options_zero = ffi::KeyProviderOptions {
            shared_key: false,
            ratchet_window_size: 16,
            ratchet_salt: vec![],
            failure_tolerance: -1,
            key_ring_size: 0,
            key_derivation_algorithm: ffi::KeyDerivationAlgorithm::PBKDF2,
        };
        let kp_zero = ffi::new_key_provider(options_zero);
        assert_eq!(kp_zero.key_ring_size(), 1);
        assert!(!kp_zero.set_key("user1".into(), 1, vec![0u8; 32]));
    }
}
