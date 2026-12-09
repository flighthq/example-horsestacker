//! Native playback through Flight's media stack, the counterpart of `webHostAudioDevice` in
//! `audio/audioManager.ts`.
//!
//! `flight-host-cpal` opens the platform output device and mixes Flight channels into it;
//! `flight-host-audio-codecs` decodes the MP3s. Decoding the soundtrack takes a moment, so it runs
//! on a worker thread and a play request for a sound that has not landed yet is a no-op, exactly as
//! the web build behaves while its buffers are still being fetched.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::thread;

use flight_host_audio_codecs::{create_audio_codecs_host, decode_audio_with_audio_codecs_host};
use flight_host_cpal::{
    CpalHost, create_cpal_host, get_cpal_host_audio_capabilities, pump_cpal_host,
};
use flight_sdk::{
    AudioBuffer, AudioChannelState, AudioDeviceHandle, AudioPlayOptions, AudioResource,
    HostAudioDeviceCapability, Ref, create_audio_resource, fade_audio_channel_gain,
    play_audio_resource, set_audio_channel_gain, set_audio_channel_muted, stop_audio_channel,
};

use super::{AudioBackend, AudioChannel, PlayAudioOptions};

const DEVICE_SAMPLE_RATE: f32 = 48_000.0;
const MP3_MIME_TYPE: &str = "audio/mpeg";

pub struct FlightAudioBackend {
    // Held for its streams: dropping the host silences every channel.
    host: CpalHost,
    audio: HostAudioDeviceCapability,
    device: AudioDeviceHandle,
    decoded: Receiver<(PathBuf, Option<Ref<AudioBuffer>>)>,
    resources: HashMap<PathBuf, Ref<AudioResource>>,
    channels: HashMap<AudioChannel, Ref<flight_sdk::AudioChannel>>,
    next_channel: AudioChannel,
}

impl FlightAudioBackend {
    /// Returns `None` when the host offers no audio device capability. A machine without an output
    /// device still gets a backend: cpal reports the failure when the first sound plays, and every
    /// channel stays silent.
    pub fn new(sounds: Vec<PathBuf>) -> Option<Self> {
        let host = create_cpal_host();
        let audio = get_cpal_host_audio_capabilities(&host).device.clone()?;
        let device = (audio.create_device)(DEVICE_SAMPLE_RATE);
        let (sender, decoded) = channel();
        thread::Builder::new()
            .name("horse-stacker-audio-decode".into())
            .spawn(move || {
                let Some(codecs) = create_audio_codecs_host(None) else {
                    eprintln!("[audio] MP3 decoding is unavailable");
                    return;
                };
                for path in sounds {
                    let buffer = std::fs::read(&path).ok().and_then(|bytes| {
                        decode_audio_with_audio_codecs_host(&codecs, &bytes, MP3_MIME_TYPE, None)
                    });
                    if sender.send((path, buffer)).is_err() {
                        return;
                    }
                }
            })
            .ok()?;
        Some(Self {
            host,
            audio,
            device,
            decoded,
            resources: HashMap::new(),
            channels: HashMap::new(),
            next_channel: 0,
        })
    }

    fn receive_decoded(&mut self) {
        while let Ok((path, buffer)) = self.decoded.try_recv() {
            match buffer {
                Some(buffer) => {
                    self.resources
                        .insert(path, create_audio_resource(Some(buffer)));
                }
                None => eprintln!("[audio] {} could not be loaded", path.display()),
            }
        }
    }
}

impl AudioBackend for FlightAudioBackend {
    fn play(&mut self, resource: &Path, options: PlayAudioOptions) -> Option<AudioChannel> {
        self.receive_decoded();
        let resource = self.resources.get(resource)?;
        let channel = play_audio_resource(
            &self.audio,
            self.device,
            resource,
            Some(&AudioPlayOptions {
                // The manager counts cue offsets in seconds; Flight channels count milliseconds.
                current_time: Some((options.current_time * 1_000.0) as f32),
                gain: Some(options.gain),
                // Flight loops forever on any negative count.
                loops: Some(if options.loops.is_infinite() {
                    -1
                } else {
                    options.loops as i32
                }),
                playback_rate: None,
            }),
        )?;
        self.next_channel = self.next_channel.wrapping_add(1).max(1);
        self.channels.insert(self.next_channel, channel);
        Some(self.next_channel)
    }

    fn stop(&mut self, channel: AudioChannel) {
        if let Some(channel) = self.channels.remove(&channel) {
            stop_audio_channel(&channel);
        }
    }

    fn set_gain(&mut self, channel: AudioChannel, gain: f32) {
        if let Some(channel) = self.channels.get(&channel) {
            set_audio_channel_gain(channel, gain);
        }
    }

    fn set_muted(&mut self, channel: AudioChannel, muted: bool) {
        if let Some(channel) = self.channels.get(&channel) {
            set_audio_channel_muted(channel, muted);
        }
    }

    fn fade_gain(&mut self, channel: AudioChannel, gain: f32, duration_ms: f64) {
        if let Some(channel) = self.channels.get(&channel) {
            fade_audio_channel_gain(&self.audio, channel, gain, duration_ms as f32);
        }
    }

    fn pump(&mut self) {
        self.receive_decoded();
        pump_cpal_host(&mut self.host);
        // One-shot effects end on their own; forget them so the table does not grow all session.
        self.channels.retain(|_, channel| {
            !matches!(
                channel.read().unwrap().state,
                AudioChannelState::Complete | AudioChannelState::Stopped
            )
        });
    }
}
