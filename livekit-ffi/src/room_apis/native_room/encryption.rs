// Copyright 2026 LiveKit, Inc.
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

//! The core key provider, exported as it is.
//!
//! The C++ key ring checks each index and each key itself, so this layer adds no validation.

pub use livekit::e2ee::key_provider::{KeyDerivationAlgorithm, KeyProvider, KeyProviderOptions};

// A new core variant must be added here before export: UniFFI's non-exhaustive fallback
// panics instead of preserving unknowns.
#[uniffi::remote(Enum)]
#[non_exhaustive]
pub enum KeyDerivationAlgorithm {
    #[uniffi(name = "Pbkdf2")]
    PBKDF2,
    #[uniffi(name = "Hkdf")]
    HKDF,
}

/// The core key provider options.
#[uniffi::remote(Record)]
pub struct KeyProviderOptions {
    pub ratchet_window_size: i32,
    pub ratchet_salt: Vec<u8>,
    pub failure_tolerance: i32,
    pub key_ring_size: i32,
    pub key_derivation_algorithm: KeyDerivationAlgorithm,
}
