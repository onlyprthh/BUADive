//! Microphone sound on Windows without the driver's own clean-up.
//!
//! Some laptops remove noise so hard that everything around the speech becomes digital silence and
//! words lose their first consonants. Windows lets an app ask for the sound before those effects.
//!
//! The format validator is platform-independent (and unit-tested on
//! every platform); only the WASAPI capture itself is Windows-only.

#[cfg_attr(not(windows), allow(dead_code))]
const WAVE_FORMAT_PCM: u16 = 1;
#[cfg_attr(not(windows), allow(dead_code))]
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
#[cfg_attr(not(windows), allow(dead_code))]
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT as stored in a WAVEFORMATEXTENSIBLE
/// SubFormat GUID (little-endian fields):
/// {00000003-0000-0010-8000-00aa00389b71}.
#[cfg_attr(not(windows), allow(dead_code))]
const SUBTYPE_IEEE_FLOAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];
/// KSDATAFORMAT_SUBTYPE_PCM: {00000001-0000-0010-8000-00aa00389b71}.
#[cfg(test)]
const SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

/// Fields of a WASAPI mix format relevant to reading packets as
/// interleaved f32. `valid_bits`/`sub_format` come from the
/// WAVEFORMATEXTENSIBLE extension and are `None` when the format is
/// too short to contain them (cbSize < 22) — reading them anyway
/// would be out of bounds.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct MixFormat {
    pub tag: u16,
    pub bits_per_sample: u16,
    pub valid_bits: Option<u16>,
    pub channels: u16,
    pub sample_rate: u32,
    pub block_align: u16,
    pub avg_bytes_per_sec: u32,
    pub sub_format: Option<[u8; 16]>,
}

/// Validate that packets can be read as interleaved f32 exactly as
/// `run` does. The old check accepted WAVE_FORMAT_EXTENSIBLE on
/// tag+bits alone: an extensible format whose SubFormat is PCM
/// (32-bit integer) was read as f32, turning speech into garbage
/// magnitudes. Block-align/avg-bytes consistency is part of the
/// same contract — packet frame counts are in block-align units,
/// so a padded stride would interleave wrongly even for float.
/// Rejection is safe: the caller falls back to the plain cpal mic.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn validate_mix_format(fmt: &MixFormat) -> Result<(), String> {
    let channels = u32::from(fmt.channels);
    if channels == 0 || channels > 64 {
        return Err(format!("unexpected microphone channel count {channels}"));
    }
    if !(8_000..=384_000).contains(&fmt.sample_rate) {
        // Below 8 kHz the resampler clamp would silently re-time
        // the audio; rejection falls back to the plain cpal mic.
        return Err(format!(
            "unexpected microphone sample rate {}",
            fmt.sample_rate
        ));
    }
    if fmt.bits_per_sample != 32 {
        return Err(format!(
            "unexpected microphone format {} with {} bits",
            fmt.tag, fmt.bits_per_sample
        ));
    }
    if let Some(valid) = fmt.valid_bits {
        if valid != 0 && valid != 32 {
            return Err(format!("microphone float samples have {valid} valid bits"));
        }
    }
    match fmt.tag {
        WAVE_FORMAT_IEEE_FLOAT => {}
        WAVE_FORMAT_EXTENSIBLE => match fmt.sub_format {
            Some(guid) if guid == SUBTYPE_IEEE_FLOAT => {}
            Some(_) => {
                return Err(
                    "extensible microphone format is not IEEE float (SubFormat GUID)"
                        .to_string(),
                )
            }
            None => {
                return Err(
                    "extensible microphone format without a SubFormat GUID".to_string(),
                )
            }
        },
        WAVE_FORMAT_PCM => {
            return Err("microphone format is integer PCM, not float".to_string());
        }
        tag => return Err(format!("unexpected microphone format tag {tag}")),
    }
    let expected_block = channels * 4;
    if u32::from(fmt.block_align) != expected_block {
        return Err(format!(
            "microphone block align {} does not match {channels} float channels",
            fmt.block_align
        ));
    }
    if fmt.avg_bytes_per_sec != fmt.sample_rate.saturating_mul(expected_block) {
        return Err(format!(
            "microphone byte rate {} inconsistent with {} Hz x {expected_block} bytes",
            fmt.avg_bytes_per_sec, fmt.sample_rate
        ));
    }
    Ok(())
}

#[cfg(windows)]
pub use windows_impl::RawMic;

#[cfg(windows)]
mod windows_impl {
    use super::{validate_mix_format, MixFormat, WAVE_FORMAT_EXTENSIBLE};
    use anyhow::{anyhow, Context, Result};
    use std::{
        sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc},
        thread::JoinHandle,
        time::Duration,
    };
    use windows::Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Foundation::{CloseHandle, HANDLE},
        Media::Audio::{
            eCapture, eConsole, AudioCategory_Other, AudioClientProperties, IAudioCaptureClient, IAudioClient2,
            IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMOPTIONS_RAW, DEVICE_STATE_ACTIVE,
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
                STGM_READ,
            },
            Threading::{CreateEventW, WaitForSingleObject},
        },
    };

    /// 200 ms, in units of 100 ns.
    const BUFFER: i64 = 2_000_000;
    /// WAVEFORMATEXTENSIBLE extension size (cbSize) and the byte
    /// offsets of wValidBitsPerSample / SubFormat within it.
    const EXTENSIBLE_CB_SIZE: u16 = 22;
    const VALID_BITS_OFFSET: usize = 18;
    const SUB_FORMAT_OFFSET: usize = 24;

    /// Records until it is dropped.
    pub struct RawMic {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
        pub sample_rate: u32,
        pub channels: usize,
    }

    impl RawMic {
        /// Opens the microphone called `name` and hands its interleaved samples to the function that
        /// `on_format` returns. Fails when the driver has no unprocessed sound.
        pub fn open<F>(name: &str, on_format: impl FnOnce(u32, usize) -> F + Send + 'static) -> Result<Self>
        where
            F: FnMut(&[f32]) + 'static,
        {
            let stop = Arc::new(AtomicBool::new(false));
            let (ready, opened) = mpsc::channel();
            let (name, stopped) = (name.to_owned(), Arc::clone(&stop));
            let thread = std::thread::Builder::new().name("raw-mic".into()).spawn(move || {
                // SAFETY: this thread owns every COM object it makes and drops them before uninitializing.
                unsafe {
                    if let Err(e) = CoInitializeEx(None, COINIT_MULTITHREADED).ok() {
                        let _ = ready.send(Err(anyhow!(e)));
                        return;
                    }
                    match Capture::start(&name) {
                        Ok(capture) => {
                            let _ = ready.send(Ok((capture.sample_rate, capture.channels)));
                            let mut on_audio = on_format(capture.sample_rate, capture.channels);
                            if let Err(e) = capture.run(&stopped, &mut on_audio) {
                                tracing::warn!("Unprocessed microphone stopped: {e:#}");
                            }
                        }
                        Err(e) => {
                            let _ = ready.send(Err(e));
                        }
                    }
                    CoUninitialize();
                }
            })?;
            let (sample_rate, channels) = opened.recv().context("the microphone thread ended")??;
            Ok(Self { stop, thread: Some(thread), sample_rate, channels })
        }
    }

    impl Drop for RawMic {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    struct Event(HANDLE);

    impl Drop for Event {
        fn drop(&mut self) {
            // SAFETY: the handle came from CreateEventW and is closed once.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    struct Capture {
        client: IAudioClient2,
        packets: IAudioCaptureClient,
        filled: Event,
        sample_rate: u32,
        channels: usize,
    }

    impl Capture {
        unsafe fn start(name: &str) -> Result<Self> { unsafe {
            let client: IAudioClient2 = find(name)?.Activate(CLSCTX_ALL, None)?;
            client
                .SetClientProperties(&AudioClientProperties {
                    cbSize: size_of::<AudioClientProperties>() as u32,
                    bIsOffload: false.into(),
                    eCategory: AudioCategory_Other,
                    Options: AUDCLNT_STREAMOPTIONS_RAW,
                })
                .context("no unprocessed sound from this microphone")?;
            let format = client.GetMixFormat()?;
            // Extract and validate BEFORE Initialize: the extension
            // fields are read only when cbSize proves they exist,
            // and a format we cannot read as f32 never starts.
            let mix = {
                let f = &*format;
                let extensible = f.wFormatTag == WAVE_FORMAT_EXTENSIBLE
                    && f.cbSize >= EXTENSIBLE_CB_SIZE;
                let base = format.cast::<u8>();
                MixFormat {
                    tag: f.wFormatTag,
                    bits_per_sample: f.wBitsPerSample,
                    valid_bits: extensible.then(|| {
                        u16::from_le_bytes([
                            *base.add(VALID_BITS_OFFSET),
                            *base.add(VALID_BITS_OFFSET + 1),
                        ])
                    }),
                    channels: f.nChannels,
                    sample_rate: f.nSamplesPerSec,
                    block_align: f.nBlockAlign,
                    avg_bytes_per_sec: f.nAvgBytesPerSec,
                    sub_format: extensible.then(|| {
                        let mut guid = [0u8; 16];
                        std::ptr::copy_nonoverlapping(
                            base.add(SUB_FORMAT_OFFSET),
                            guid.as_mut_ptr(),
                            16,
                        );
                        guid
                    }),
                }
            };
            let validated = validate_mix_format(&mix).map_err(|e| anyhow!(e));
            let started = validated.and_then(|()| {
                client
                    .Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, BUFFER, 0, format, None)
                    .map_err(anyhow::Error::from)
            });
            CoTaskMemFree(Some(format.cast_const().cast()));
            started?;
            let (sample_rate, channels) = (mix.sample_rate, usize::from(mix.channels));
            let filled = Event(CreateEventW(None, false, false, None)?);
            client.SetEventHandle(filled.0)?;
            let packets = client.GetService()?;
            client.Start()?;
            Ok(Self { client, packets, filled, sample_rate, channels })
        }}

        unsafe fn run(&self, stop: &AtomicBool, on_audio: &mut impl FnMut(&[f32])) -> Result<()> { unsafe {
            let mut silence = Vec::new();
            while !stop.load(Ordering::Acquire) {
                let wait = WaitForSingleObject(self.filled.0, Duration::from_millis(200).as_millis() as u32);
                if wait.0 == u32::MAX {
                    // WAIT_FAILED returns immediately; ignoring it
                    // would busy-spin on a broken event handle.
                    return Err(anyhow!("microphone wait failed"));
                }
                while self.packets.GetNextPacketSize()? > 0 {
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                    self.packets.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    // A packet is at most the 200 ms buffer; a
                    // driver reporting more than a second of frames
                    // would drive an unbounded silence allocation /
                    // slice. Error out and let the retry path (and
                    // plain-mic fallback) surface it.
                    if frames > self.sample_rate {
                        let _ = self.packets.ReleaseBuffer(frames);
                        return Err(anyhow!(
                            "microphone packet of {frames} frames exceeds one second"
                        ));
                    }
                    let len = (frames as usize)
                        .checked_mul(self.channels)
                        .ok_or_else(|| anyhow!("microphone packet size overflow"))?;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        silence.resize(len, 0.0);
                        on_audio(&silence[..len]);
                    } else {
                        on_audio(std::slice::from_raw_parts(data.cast::<f32>(), len));
                    }
                    self.packets.ReleaseBuffer(frames)?;
                }
            }
            self.client.Stop()?;
            Ok(())
        }}
    }

    /// The microphone with this name. The default one is tried first because names can repeat.
    unsafe fn find(name: &str) -> Result<IMMDevice> { unsafe {
        let all: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let called = |device: &IMMDevice| -> Result<bool> {
            Ok(device.OpenPropertyStore(STGM_READ)?.GetValue(&PKEY_Device_FriendlyName)?.to_string() == name)
        };
        if let Ok(device) = all.GetDefaultAudioEndpoint(eCapture, eConsole) {
            if called(&device)? {
                return Ok(device);
            }
        }
        let devices = all.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
        for i in 0..devices.GetCount()? {
            let device = devices.Item(i)?;
            if called(&device)? {
                return Ok(device);
            }
        }
        Err(anyhow!("microphone {name:?} not found"))
    }}

    #[test]
    fn an_unknown_microphone_is_an_error() {
        let opened = RawMic::open("no such microphone 7d1f", |_, _| |_: &[f32]| {});
        assert!(opened.is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn float_format() -> MixFormat {
        MixFormat {
            tag: WAVE_FORMAT_EXTENSIBLE,
            bits_per_sample: 32,
            valid_bits: Some(32),
            channels: 2,
            sample_rate: 48_000,
            block_align: 8,
            avg_bytes_per_sec: 48_000 * 8,
            sub_format: Some(SUBTYPE_IEEE_FLOAT),
        }
    }

    #[test]
    fn extensible_pcm_subformat_is_not_read_as_float() {
        // The bug: tag EXTENSIBLE + 32 bits passed, and 32-bit
        // integer PCM was reinterpreted as f32 garbage.
        assert!(validate_mix_format(&float_format()).is_ok());
        let mut pcm = float_format();
        pcm.sub_format = Some(SUBTYPE_PCM);
        assert!(validate_mix_format(&pcm).is_err());
        let mut missing = float_format();
        missing.sub_format = None;
        missing.valid_bits = None;
        assert!(validate_mix_format(&missing).is_err(), "no GUID, no trust");
        let mut plain_float = float_format();
        plain_float.tag = WAVE_FORMAT_IEEE_FLOAT;
        plain_float.sub_format = None;
        plain_float.valid_bits = None;
        assert!(validate_mix_format(&plain_float).is_ok());
        let mut plain_pcm = plain_float;
        plain_pcm.tag = WAVE_FORMAT_PCM;
        assert!(validate_mix_format(&plain_pcm).is_err());
    }

    #[test]
    fn mix_format_stride_and_rate_must_match_float_channels() {
        let mut padded = float_format();
        padded.block_align = 16;
        padded.avg_bytes_per_sec = 48_000 * 16;
        assert!(validate_mix_format(&padded).is_err(), "padded stride interleaves wrongly");
        let mut wrong_rate = float_format();
        wrong_rate.avg_bytes_per_sec = 44_100 * 8;
        assert!(validate_mix_format(&wrong_rate).is_err());
        let mut zero_rate = float_format();
        zero_rate.sample_rate = 0;
        zero_rate.avg_bytes_per_sec = 0;
        assert!(validate_mix_format(&zero_rate).is_err());
        // A sub-8 kHz mix format would be silently re-timed by the
        // resampler clamp; rejection falls back to the plain mic.
        let mut low_rate = float_format();
        low_rate.sample_rate = 4_000;
        low_rate.avg_bytes_per_sec = 4_000 * 8;
        assert!(validate_mix_format(&low_rate).is_err());
        let mut no_channels = float_format();
        no_channels.channels = 0;
        no_channels.block_align = 0;
        no_channels.avg_bytes_per_sec = 0;
        assert!(validate_mix_format(&no_channels).is_err());
        let mut valid_24 = float_format();
        valid_24.valid_bits = Some(24);
        assert!(validate_mix_format(&valid_24).is_err());
        // Mono 16 kHz float is a legitimate device extreme.
        let mono = MixFormat {
            channels: 1,
            sample_rate: 16_000,
            block_align: 4,
            avg_bytes_per_sec: 64_000,
            ..float_format()
        };
        assert!(validate_mix_format(&mono).is_ok());
    }
}
