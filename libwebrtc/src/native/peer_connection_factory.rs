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

use cxx::{SharedPtr, UniquePtr};
use lazy_static::lazy_static;
use parking_lot::Mutex;
use webrtc_sys::{peer_connection_factory as sys_pcf, rtc_error as sys_err, webrtc as sys_rtc};

use crate::{
    audio_source::native::NativeAudioSource,
    audio_track::RtcAudioTrack,
    imp::{audio_track as imp_at, peer_connection as imp_pc, video_track as imp_vt},
    peer_connection::PeerConnection,
    peer_connection_factory::RtcConfiguration,
    rtp_parameters::RtpCapabilities,
    rtp_sender::VideoEncoderBackend,
    video_source::native::NativeVideoSource,
    video_track::RtcVideoTrack,
    MediaType, RtcError,
};

lazy_static! {
    static ref LOG_SINK: Mutex<Option<UniquePtr<sys_rtc::ffi::LogSink>>> = Default::default();
}

/// Maps a libwebrtc severity onto the matching `log` level.
///
/// Warning and error move up so consumers can see them. Verbose and info both
/// move down a step -- libwebrtc logs both very heavily, and the sink is
/// installed at `LS_VERBOSE`, so mapping info to `Info` would flood every
/// binding that shows it. Keeping info at `Debug` preserves today's behaviour
/// for the noisy levels while making the two that matter visible.
fn log_level(severity: sys_rtc::ffi::LoggingSeverity) -> Option<log::Level> {
    match severity {
        sys_rtc::ffi::LoggingSeverity::Verbose => Some(log::Level::Trace),
        sys_rtc::ffi::LoggingSeverity::Info => Some(log::Level::Debug),
        sys_rtc::ffi::LoggingSeverity::Warning => Some(log::Level::Warn),
        sys_rtc::ffi::LoggingSeverity::Error => Some(log::Level::Error),
        _ => None,
    }
}

fn ensure_log_sink() {
    let mut log_sink = LOG_SINK.lock();
    if log_sink.is_none() {
        *log_sink = Some(sys_rtc::ffi::new_log_sink(|msg, severity| {
            // Every message used to arrive as Debug regardless of severity, so
            // libwebrtc warnings and errors were discarded by any consumer
            // filtering at Info -- which is every binding's default.
            let Some(level) = log_level(severity) else {
                return;
            };
            let msg = msg.strip_suffix("\r\n").or(msg.strip_suffix('\n')).unwrap_or(&msg);
            log::log!(target: "libwebrtc", level, "{}", msg);
        }));
    }
}

#[derive(Clone)]
pub struct PeerConnectionFactory {
    pub(crate) sys_handle: SharedPtr<sys_pcf::ffi::PeerConnectionFactory>,
}

impl Default for PeerConnectionFactory {
    fn default() -> Self {
        ensure_log_sink();
        let sys_handle = sys_pcf::ffi::create_peer_connection_factory();
        Self { sys_handle }
    }
}

impl PeerConnectionFactory {
    /// Creates a [`PeerConnectionFactory`] with the WebRTC-ForcePlayoutDelay field trial enabled.
    pub fn with_zero_playout_delay() -> Self {
        ensure_log_sink();
        let sys_handle = sys_pcf::ffi::create_peer_connection_factory_with_zero_playout_delay();
        Self { sys_handle }
    }

    /// Creates a [`PeerConnectionFactory`] with the given runtime options.
    /// `zero_playout_delay` enables the WebRTC-ForcePlayoutDelay field trial;
    /// `enable_warp` enables WARP (SPED via the WebRTC-IceHandshakeDtls field
    /// trial; SNAP is carried on the RtcConfiguration, not a field trial). The
    /// two are independent and may be combined.
    pub fn with_options(zero_playout_delay: bool, enable_warp: bool) -> Self {
        ensure_log_sink();
        let sys_handle = sys_pcf::ffi::create_peer_connection_factory_with_options(
            zero_playout_delay,
            enable_warp,
        );
        Self { sys_handle }
    }

    #[cfg(test)]
    pub(crate) fn zero_playout_delay_enabled(&self) -> bool {
        self.sys_handle.zero_playout_delay_enabled()
    }

    pub fn create_peer_connection(
        &self,
        config: RtcConfiguration,
    ) -> Result<PeerConnection, RtcError> {
        let observer = Arc::new(imp_pc::PeerObserver::default());
        let res = self.sys_handle.create_peer_connection(
            config.into(),
            Box::new(sys_pcf::PeerConnectionObserverWrapper::new(observer.clone())),
        );

        match res {
            Ok(sys_handle) => Ok(PeerConnection {
                handle: imp_pc::PeerConnection::configure(sys_handle, observer),
            }),
            Err(e) => Err(unsafe { sys_err::ffi::RtcError::from(e.what()).into() }),
        }
    }

    pub fn create_video_track(&self, label: &str, source: NativeVideoSource) -> RtcVideoTrack {
        RtcVideoTrack {
            handle: imp_vt::RtcVideoTrack::new(
                self.sys_handle.create_video_track(label.to_string(), source.handle.sys_handle()),
            ),
        }
    }

    pub fn create_audio_track(&self, label: &str, source: NativeAudioSource) -> RtcAudioTrack {
        RtcAudioTrack {
            handle: imp_at::RtcAudioTrack {
                sys_handle: self
                    .sys_handle
                    .create_audio_track(label.to_string(), source.handle.sys_handle()),
            },
        }
    }

    /// Create an audio track that uses the Platform ADM for capture.
    ///
    /// This requires that `enable_platform_adm()` was called first.
    /// The track will capture audio from the selected recording device.
    pub fn create_device_audio_track(&self, label: &str) -> RtcAudioTrack {
        RtcAudioTrack {
            handle: imp_at::RtcAudioTrack {
                sys_handle: self.sys_handle.create_device_audio_track(label.to_string()),
            },
        }
    }

    pub fn get_rtp_sender_capabilities(&self, media_type: MediaType) -> RtpCapabilities {
        self.sys_handle.rtp_sender_capabilities(media_type.into()).into()
    }

    pub fn get_rtp_receiver_capabilities(&self, media_type: MediaType) -> RtpCapabilities {
        self.sys_handle.rtp_receiver_capabilities(media_type.into()).into()
    }

    pub fn video_encoder_codecs(&self, backend: VideoEncoderBackend) -> Vec<String> {
        self.sys_handle.video_encoder_backend_codecs(backend.into())
    }

    // ===== Device Management Methods =====

    /// Get the number of playout (output) devices
    pub fn playout_devices(&self) -> i16 {
        self.sys_handle.audio_device().playout_devices()
    }

    /// Get the number of recording (input) devices
    pub fn recording_devices(&self) -> i16 {
        self.sys_handle.audio_device().recording_devices()
    }

    /// Get the name of a playout device by index
    pub fn playout_device_name(&self, index: u16) -> String {
        self.sys_handle.audio_device().playout_device_name(index)
    }

    /// Get the name of a recording device by index
    pub fn recording_device_name(&self, index: u16) -> String {
        self.sys_handle.audio_device().recording_device_name(index)
    }

    /// Get the GUID of a playout device by index
    /// The GUID is a platform-specific unique identifier that is stable across device hot-plug events.
    pub fn playout_device_guid(&self, index: u16) -> String {
        self.sys_handle.audio_device().playout_device_guid(index)
    }

    /// Get the GUID of a recording device by index
    /// The GUID is a platform-specific unique identifier that is stable across device hot-plug events.
    pub fn recording_device_guid(&self, index: u16) -> String {
        self.sys_handle.audio_device().recording_device_guid(index)
    }

    /// Set the playout device by index
    pub fn set_playout_device(&self, index: u16) -> bool {
        self.sys_handle.audio_device().set_playout_device(index)
    }

    /// Set the recording device by index
    pub fn set_recording_device(&self, index: u16) -> bool {
        self.sys_handle.audio_device().set_recording_device(index)
    }

    /// Set the playout device by GUID
    /// This is preferred over index as GUIDs are stable across device hot-plug events.
    pub fn set_playout_device_by_guid(&self, guid: &str) -> bool {
        self.sys_handle.audio_device().set_playout_device_by_guid(guid.to_string())
    }

    /// Set the recording device by GUID
    /// This is preferred over index as GUIDs are stable across device hot-plug events.
    pub fn set_recording_device_by_guid(&self, guid: &str) -> bool {
        self.sys_handle.audio_device().set_recording_device_by_guid(guid.to_string())
    }

    /// Stop recording (clears initialized state, allowing device switch)
    pub fn stop_recording(&self) -> bool {
        self.sys_handle.audio_device().stop_recording()
    }

    /// Initialize recording
    pub fn init_recording(&self) -> bool {
        self.sys_handle.audio_device().init_recording()
    }

    /// Start recording
    pub fn start_recording(&self) -> bool {
        self.sys_handle.audio_device().start_recording()
    }

    /// Check if recording is initialized
    pub fn recording_is_initialized(&self) -> bool {
        self.sys_handle.audio_device().recording_is_initialized()
    }

    /// Stop playout (clears initialized state, allowing device switch)
    pub fn stop_playout(&self) -> bool {
        self.sys_handle.audio_device().stop_playout()
    }

    /// Initialize playout
    pub fn init_playout(&self) -> bool {
        self.sys_handle.audio_device().init_playout()
    }

    /// Start playout
    pub fn start_playout(&self) -> bool {
        self.sys_handle.audio_device().start_playout()
    }

    /// Check if playout is initialized
    pub fn playout_is_initialized(&self) -> bool {
        self.sys_handle.audio_device().playout_is_initialized()
    }

    // ===== Built-in Audio Processing Methods =====
    // These control hardware AEC/AGC/NS on platforms that support it (iOS, some Android)

    /// Check if built-in (hardware) AEC is available on this device.
    ///
    /// Returns true on iOS (VPIO) and some Android devices.
    /// Returns false on desktop platforms (macOS, Windows, Linux).
    pub fn builtin_aec_is_available(&self) -> bool {
        self.sys_handle.audio_device().builtin_aec_is_available()
    }

    /// Check if built-in (hardware) AGC is available on this device.
    ///
    /// Returns true on iOS (VPIO) and some Android devices.
    /// Returns false on desktop platforms (macOS, Windows, Linux).
    pub fn builtin_agc_is_available(&self) -> bool {
        self.sys_handle.audio_device().builtin_agc_is_available()
    }

    /// Check if built-in (hardware) NS is available on this device.
    ///
    /// Returns true on iOS (VPIO) and some Android devices.
    /// Returns false on desktop platforms (macOS, Windows, Linux).
    pub fn builtin_ns_is_available(&self) -> bool {
        self.sys_handle.audio_device().builtin_ns_is_available()
    }

    /// Enable or disable built-in (hardware) AEC.
    ///
    /// When disabled on platforms that support it, WebRTC's software AEC
    /// will be used instead.
    pub fn enable_builtin_aec(&self, enable: bool) -> bool {
        self.sys_handle.audio_device().enable_builtin_aec(enable)
    }

    /// Enable or disable built-in (hardware) AGC.
    ///
    /// When disabled on platforms that support it, WebRTC's software AGC
    /// will be used instead.
    pub fn enable_builtin_agc(&self, enable: bool) -> bool {
        self.sys_handle.audio_device().enable_builtin_agc(enable)
    }

    /// Enable or disable built-in (hardware) NS.
    ///
    /// When disabled on platforms that support it, WebRTC's software NS
    /// will be used instead.
    pub fn enable_builtin_ns(&self, enable: bool) -> bool {
        self.sys_handle.audio_device().enable_builtin_ns(enable)
    }

    /// Control whether ADM recording (microphone) is enabled.
    ///
    /// When disabled, WebRTC's calls to InitRecording/StartRecording will be no-ops.
    /// Use this when only using NativeAudioSource (no microphone capture needed).
    /// This prevents the microphone from interfering with the audio pipeline.
    pub fn set_adm_recording_enabled(&self, enabled: bool) {
        self.sys_handle.audio_device().set_adm_recording_enabled(enabled)
    }

    /// Check if ADM recording (microphone) is enabled.
    pub fn adm_recording_enabled(&self) -> bool {
        self.sys_handle.audio_device().adm_recording_enabled()
    }

    /// Control whether ADM playout (speakers) is enabled.
    ///
    /// When disabled (default), playout uses synthetic mode - remote audio is
    /// delivered via FFI callbacks to the application (e.g., Unity AudioSource).
    /// When enabled, remote audio plays through the platform speakers with AEC.
    pub fn set_adm_playout_enabled(&self, enabled: bool) {
        self.sys_handle.audio_device().set_adm_playout_enabled(enabled)
    }

    /// Check if ADM playout (speakers) is enabled.
    pub fn adm_playout_enabled(&self) -> bool {
        self.sys_handle.audio_device().adm_playout_enabled()
    }

    // ===== Platform ADM Lifecycle Management =====

    /// Acquires a reference to the Platform ADM.
    ///
    /// On first call, creates and initializes the Platform ADM. On subsequent
    /// calls, just increments the reference count.
    ///
    /// Returns true if Platform ADM is ready for use, false if initialization failed.
    pub fn acquire_platform_adm(&self) -> bool {
        self.sys_handle.audio_device().acquire_platform_adm()
    }

    /// Releases a reference to the Platform ADM.
    ///
    /// When the reference count reaches zero, the Platform ADM is terminated
    /// and the proxy returns to synthetic mode.
    pub fn release_platform_adm(&self) {
        self.sys_handle.audio_device().release_platform_adm()
    }

    /// Returns the current reference count for the Platform ADM.
    pub fn platform_adm_ref_count(&self) -> i32 {
        self.sys_handle.audio_device().platform_adm_ref_count()
    }

    /// Returns true if Platform ADM is currently active (ref_count > 0).
    pub fn is_platform_adm_active(&self) -> bool {
        self.sys_handle.audio_device().is_platform_adm_active()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use webrtc_sys::webrtc::ffi::LoggingSeverity;

    static TEST_MUTEX: Mutex<()> = Mutex::new(());

    #[tokio::test]
    async fn test_peer_connection_factory_and_audio_device_controller_bridge() {
        let _guard = TEST_MUTEX.lock().expect("test mutex poisoned");
        let _ = env_logger::builder().is_test(true).try_init();

        let factory = PeerConnectionFactory::default();
        let source = NativeVideoSource::default();
        let _track = factory.create_video_track("test", source);
        let recording_count = factory.recording_devices();
        let playout_count = factory.playout_devices();

        assert!(recording_count >= 0);
        assert!(playout_count >= 0);

        let initial_recording = factory.adm_recording_enabled();
        factory.set_adm_recording_enabled(!initial_recording);
        assert_eq!(factory.adm_recording_enabled(), !initial_recording);
        factory.set_adm_recording_enabled(initial_recording);
    }

    /// Warnings and errors used to arrive as `Debug` and were filtered out by
    /// default in every binding; these pin the mapping that fixed that.
    #[test]
    fn libwebrtc_warnings_and_errors_map_to_visible_levels() {
        assert_eq!(log_level(LoggingSeverity::Warning), Some(log::Level::Warn));
        assert_eq!(log_level(LoggingSeverity::Error), Some(log::Level::Error));
    }

    #[test]
    fn the_noisy_levels_stay_below_info() {
        // libwebrtc logs both heavily and the sink is installed at LS_VERBOSE,
        // so neither may reach a level a binding shows by default.
        for severity in [LoggingSeverity::Verbose, LoggingSeverity::Info] {
            let level = log_level(severity).expect("still forwarded");
            assert!(level > log::Level::Info, "{severity:?} mapped to {level:?}");
        }
    }

    #[test]
    fn severity_none_is_dropped() {
        assert_eq!(log_level(LoggingSeverity::None), None);
    }

    /// `VideoDecoderFactory::GetSupportedFormats` used to append VP8, VP9 and (when
    /// available) H264 unconditionally, after already collecting whatever the platform
    /// factory supports. On a platform whose factory already lists one of those --
    /// `RTCDefaultVideoDecoderFactory` on macOS bundles VP8 and VP9 alongside hardware
    /// H264/HEVC -- the codec was listed twice, and `webrtc_video_engine.cc` logged
    /// "Factory produced duplicate codecs, ignoring" once it noticed. The capability was
    /// never wrong, only doubled, which is why calls still worked while the log filled
    /// with noise.
    ///
    /// Needs its own process: it installs the only logger this test binary may have, so
    /// it cannot share one with `libwebrtc_warnings_and_errors_map_to_visible_levels`'s
    /// sibling tests or anything else that might call `env_logger::try_init`.
    #[test]
    fn video_decoder_factory_advertises_no_duplicate_codecs() {
        let name = "imp::peer_connection_factory::tests::\
                     child_checks_the_decoder_factory_for_duplicates";
        let Some((passed, output)) = in_child(name) else {
            panic!("the child did not finish within 20s");
        };
        assert!(passed, "{output}");
    }

    #[test]
    #[ignore = "run alone in a child process by video_decoder_factory_advertises_no_duplicate_codecs"]
    fn child_checks_the_decoder_factory_for_duplicates() {
        struct Capturing(Mutex<Vec<String>>);
        impl log::Log for Capturing {
            fn enabled(&self, _: &log::Metadata) -> bool {
                true
            }
            fn log(&self, record: &log::Record) {
                if record.target() == "libwebrtc" {
                    self.0.lock().unwrap().push(record.args().to_string());
                }
            }
            fn flush(&self) {}
        }
        let logger: &'static Capturing = Box::leak(Box::new(Capturing(Mutex::new(Vec::new()))));
        log::set_logger(logger).expect("the only logger this process installs");
        log::set_max_level(log::LevelFilter::Warn);

        // `ensure_log_sink` only registers the C++ side; messages reach whatever logger
        // is installed when they are actually emitted, which construction triggers by
        // building the media engine's codec list.
        let factory = PeerConnectionFactory::default();
        // Capabilities are requested at least once in practice (offer/answer creation),
        // so ask directly rather than relying on construction alone being eager about it.
        let _ = factory.get_rtp_receiver_capabilities(crate::MediaType::Video);

        // Capability introspection alone did not exercise whatever codepath the customer's
        // real repro (an actual call with real SDP negotiation) hits, so build a real offer:
        // a video transceiver plus CreateOffer is what actually walks the codec list this
        // bug is about.
        let config = crate::peer_connection_factory::RtcConfiguration::default();
        let pc = factory.create_peer_connection(config).expect("peer connection");
        let _ = pc.add_transceiver_for_media(
            crate::MediaType::Video,
            crate::rtp_transceiver::RtpTransceiverInit {
                direction: crate::rtp_transceiver::RtpTransceiverDirection::RecvOnly,
                stream_ids: Vec::new(),
                send_encodings: Vec::new(),
            },
        );
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let _ = rt.block_on(pc.create_offer(Default::default()));

        let lines = logger.0.lock().unwrap();
        let duplicates: Vec<_> =
            lines.iter().filter(|line| line.contains("duplicate codecs")).collect();
        assert!(duplicates.is_empty(), "duplicate codec warnings: {duplicates:?}");
        println!("CHILD ok");
    }

    /// Run the ignored test `name` alone in a child process: `None` when it did not end
    /// within 20 s (it is killed then), else whether it passed, with its output.
    fn in_child(name: &str) -> Option<(bool, String)> {
        use std::io::Read;
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", name, "--ignored", "--nocapture", "--test-threads=1"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("child");
        let mut stdout = child.stdout.take().expect("stdout");
        let mut stderr = child.stderr.take().expect("stderr");
        let (read, output) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stdout.read_to_string(&mut text);
            let mut err = String::new();
            let _ = stderr.read_to_string(&mut err);
            text.push_str(&err);
            let _ = read.send(text.clone());
            text
        });
        let ended = output.recv_timeout(std::time::Duration::from_secs(20)).is_ok();
        if !ended {
            let _ = child.kill();
        }
        let status = child.wait().expect("child status");
        let text = reader.join().expect("reader");
        ended.then_some((status.success(), text))
    }
}
