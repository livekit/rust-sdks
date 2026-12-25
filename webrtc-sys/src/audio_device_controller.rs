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

pub use cxx::SharedPtr;

use crate::impl_thread_safety;

#[cxx::bridge(namespace = "livekit_ffi")]
pub mod ffi {
    unsafe extern "C++" {
        include!("livekit/audio_device_controller.h");
        include!("livekit/peer_connection_factory.h");

        type AudioDeviceController;
        type PeerConnectionFactory = crate::peer_connection_factory::ffi::PeerConnectionFactory;

        fn audio_device(self: &PeerConnectionFactory) -> SharedPtr<AudioDeviceController>;

        fn playout_devices(self: &AudioDeviceController) -> i16;
        fn recording_devices(self: &AudioDeviceController) -> i16;
        fn playout_device_name(self: &AudioDeviceController, index: u16) -> String;
        fn recording_device_name(self: &AudioDeviceController, index: u16) -> String;
        fn playout_device_guid(self: &AudioDeviceController, index: u16) -> String;
        fn recording_device_guid(self: &AudioDeviceController, index: u16) -> String;

        fn set_playout_device(self: &AudioDeviceController, index: u16) -> bool;
        fn set_recording_device(self: &AudioDeviceController, index: u16) -> bool;
        fn set_playout_device_by_guid(self: &AudioDeviceController, guid: String) -> bool;
        fn set_recording_device_by_guid(self: &AudioDeviceController, guid: String) -> bool;

        fn stop_recording(self: &AudioDeviceController) -> bool;
        fn init_recording(self: &AudioDeviceController) -> bool;
        fn start_recording(self: &AudioDeviceController) -> bool;
        fn recording_is_initialized(self: &AudioDeviceController) -> bool;

        fn stop_playout(self: &AudioDeviceController) -> bool;
        fn init_playout(self: &AudioDeviceController) -> bool;
        fn start_playout(self: &AudioDeviceController) -> bool;
        fn playout_is_initialized(self: &AudioDeviceController) -> bool;

        fn builtin_aec_is_available(self: &AudioDeviceController) -> bool;
        fn builtin_agc_is_available(self: &AudioDeviceController) -> bool;
        fn builtin_ns_is_available(self: &AudioDeviceController) -> bool;
        fn enable_builtin_aec(self: &AudioDeviceController, enable: bool) -> bool;
        fn enable_builtin_agc(self: &AudioDeviceController, enable: bool) -> bool;
        fn enable_builtin_ns(self: &AudioDeviceController, enable: bool) -> bool;

        fn set_adm_recording_enabled(self: &AudioDeviceController, enabled: bool);
        fn adm_recording_enabled(self: &AudioDeviceController) -> bool;

        fn set_adm_playout_enabled(self: &AudioDeviceController, enabled: bool);
        fn adm_playout_enabled(self: &AudioDeviceController) -> bool;

        fn acquire_platform_adm(self: &AudioDeviceController) -> bool;
        fn release_platform_adm(self: &AudioDeviceController);
        fn platform_adm_ref_count(self: &AudioDeviceController) -> i32;
        fn is_platform_adm_active(self: &AudioDeviceController) -> bool;
    }
}

impl_thread_safety!(ffi::AudioDeviceController, Send + Sync);

#[cfg(test)]
mod tests {
    use crate::peer_connection_factory::ffi::create_peer_connection_factory;
    use std::sync::Mutex;

    #[cxx::bridge(namespace = "livekit_ffi")]
    pub mod ffi_tests {
        unsafe extern "C++" {
            include!("livekit/audio_device_controller.h");

            fn adm_buffer_to_string_for_test(bytes: &[u8]) -> String;
        }
    }

    use ffi_tests::adm_buffer_to_string_for_test as convert;

    /// kAdmMaxDeviceNameSize in WebRTC.
    const NAME_SIZE: usize = 128;

    #[test]
    fn device_name_filling_the_buffer_is_not_read_past_its_end() {
        // PulseAudio's "default: <name>" entry for a long name: 128 bytes, no NUL.
        let name = format!("default: {}", "ES1371/ES1373 Analog Stereo ".repeat(8));
        let got = convert(name.as_bytes());
        assert_eq!(got, name[..NAME_SIZE]);
        assert!(!got.contains('X'), "read past the buffer into the guard bytes: {got}");
    }

    #[test]
    fn device_name_cut_in_the_middle_of_a_cyrillic_letter_is_trimmed() {
        // "Микрофон " is 17 bytes (two bytes per letter); 128 = 7 * 17 + 9, so the
        // buffer ends with the lead byte of "о" and its second byte is cut off.
        let name = "Микрофон ".repeat(20);
        assert!(!name.is_char_boundary(NAME_SIZE));
        let got = convert(name.as_bytes());
        let mut cut = NAME_SIZE;
        while !name.is_char_boundary(cut) {
            cut -= 1;
        }
        assert_eq!(got, name[..cut]);
        assert!(!got.contains('\u{FFFD}'));
    }

    #[test]
    fn device_name_cut_inside_a_four_byte_character_is_trimmed() {
        let mut name = "a".repeat(NAME_SIZE - 2);
        name.push('🎧');
        let got = convert(name.as_bytes());
        assert_eq!(got, "a".repeat(NAME_SIZE - 2));
    }

    #[test]
    fn empty_and_short_device_names_are_unchanged() {
        assert_eq!(convert(b""), "");
        assert_eq!(
            convert("Динамики (Realtek(R) Audio)".as_bytes()),
            "Динамики (Realtek(R) Audio)"
        );
    }

    #[test]
    fn invalid_utf8_inside_a_device_name_does_not_abort() {
        let got = convert(b"USB \xff\xfe Audio");
        assert_eq!(got, "USB \u{FFFD}\u{FFFD} Audio");
    }

    static TEST_MUTEX: Mutex<()> = Mutex::new(());

    #[test]
    fn test_audio_device_controller_bridge() {
        let _guard = TEST_MUTEX.lock().expect("test mutex poisoned");
        let factory = create_peer_connection_factory();
        let audio = factory.audio_device();

        let recording_count = audio.recording_devices();
        let playout_count = audio.playout_devices();
        assert!(recording_count >= 0);
        assert!(playout_count >= 0);

        if recording_count > 0 {
            let _ = audio.recording_device_name(0);
            let guid = audio.recording_device_guid(0);
            assert!(!guid.is_empty(), "recording device guid should not be empty");
            let _ = audio.set_recording_device_by_guid(guid);
        }

        if playout_count > 0 {
            let _ = audio.playout_device_name(0);
            let guid = audio.playout_device_guid(0);
            assert!(!guid.is_empty(), "playout device guid should not be empty");
            let _ = audio.set_playout_device_by_guid(guid);
        }

        let initial_recording = audio.adm_recording_enabled();
        audio.set_adm_recording_enabled(!initial_recording);
        assert_eq!(audio.adm_recording_enabled(), !initial_recording);
        audio.set_adm_recording_enabled(initial_recording);
        assert_eq!(audio.adm_recording_enabled(), initial_recording);

        let initial_playout = audio.adm_playout_enabled();
        audio.set_adm_playout_enabled(!initial_playout);
        assert_eq!(audio.adm_playout_enabled(), !initial_playout);
        audio.set_adm_playout_enabled(initial_playout);
        assert_eq!(audio.adm_playout_enabled(), initial_playout);

        assert!(audio.platform_adm_ref_count() >= 0);
        let _ = audio.is_platform_adm_active();
    }
}
