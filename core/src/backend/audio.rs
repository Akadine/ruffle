use std::any::Any;

use crate::{
    avm1::{NativeObject, Object as Avm1Object},
    avm2::object::SoundObject,
    avm2::{Avm2, EventObject as Avm2EventObject, SoundChannelObject},
    context::UpdateContext,
    display_object::{self, DisplayObject, MovieClip, TDisplayObject},
    player_state::{
        ActiveSoundSnapshot, NodeId, SoundAssetSnapshot as StateSoundAssetSnapshot,
        SoundInfoSnapshot, SoundTransformSnapshot as StateSoundTransformSnapshot,
    },
    string::AvmString,
};
use gc_arena::Collect;
pub use ruffle_common::buffer::Substream;
use ruffle_common::duration::FloatDuration;
use slotmap::{Key, SlotMap, new_key_type};

#[cfg(feature = "audio")]
pub mod decoders;
pub mod swf {
    pub use swf::{
        AudioCompression, CharacterId, Sound, SoundEnvelope, SoundEnvelopePoint, SoundEvent,
        SoundFormat, SoundInfo, SoundStreamHead, read,
    };
}

#[cfg(feature = "audio")]
mod mixer;
#[cfg(feature = "audio")]
pub use mixer::*;

#[cfg(not(feature = "audio"))]
mod decoders {
    #[derive(Debug, thiserror::Error)]
    pub enum Error {
        #[error("Too many sounds are playing")]
        TooManySounds,
        #[error("Audio backend cannot restore a timeline stream checkpoint")]
        CheckpointUnsupported,
    }
}

use crate::swf::{CharacterId, SoundInfo};
use thiserror::Error;
use web_time::Duration;

new_key_type! {
    pub struct SoundHandle;
    pub struct SoundInstanceHandle;
}

/// Backend-independent copy of a registered, non-stream sound definition.
/// Active instances can use this to recreate a decoder in another backend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SoundAssetSnapshot {
    pub format: swf::SoundFormat,
    pub data: Vec<u8>,
    pub num_sample_frames: u32,
    pub skip_sample_frames: u16,
}

pub type DecodeError = decoders::Error;

#[derive(Eq, PartialEq, Clone, Copy, Debug)]
pub enum SoundStreamWrapping {
    /// Sound is being streamed from an SWF.
    ///
    /// MP3 chunks within SWFs are wrapped in a header that lists the number of
    /// samples in the chunk.
    Swf,

    /// Sound is being streamed from an unwrapped bitstream.
    ///
    /// Container formats that expose unwrapped bitstreams - that is, without
    /// needing additional unwrapping - may also use `Unwrapped`.
    Unwrapped,
}

#[derive(Eq, PartialEq, Clone, Debug)]
pub struct SoundStreamInfo {
    pub wrapping: SoundStreamWrapping,
    pub stream_format: swf::SoundFormat,
    pub num_samples_per_block: u16,
    pub latency_seek: i16,

    /// Codec-specific configuration data ("decoder specific info"), demuxed out
    /// of the container ahead of the audio data itself, if any.
    ///
    /// For AAC this holds the `AudioSpecificConfig` (from an FLV AAC sequence
    /// header, or an MP4 `esds` box). Codecs that don't need it leave it `None`.
    pub extra_data: Option<Box<[u8]>>,
}

impl From<swf::SoundStreamHead> for SoundStreamInfo {
    fn from(swfhead: swf::SoundStreamHead) -> SoundStreamInfo {
        SoundStreamInfo {
            wrapping: SoundStreamWrapping::Swf,
            stream_format: swfhead.stream_format,
            num_samples_per_block: swfhead.num_samples_per_block,
            latency_seek: swfhead.latency_seek,
            extra_data: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum RegisterError {
    #[error("MP3 sound is too short")]
    ShortMp3,
}

pub trait AudioBackend: Any {
    fn play(&mut self);
    fn pause(&mut self);

    /// Registers an sound embedded in an SWF.
    fn register_sound(&mut self, swf_sound: &swf::Sound) -> Result<SoundHandle, RegisterError>;

    /// Registers MP3 audio from an external source.
    fn register_mp3(&mut self, data: &[u8]) -> Result<SoundHandle, DecodeError>;

    /// Whether this backend supports portable active event-sound checkpoints.
    fn supports_event_sound_checkpoints(&self) -> bool {
        false
    }

    /// Copy a registered event-sound definition for portable runtime checkpoints.
    /// Streaming sounds do not have a registered definition and return `None`.
    fn snapshot_sound_asset(&self, _sound: SoundHandle) -> Option<SoundAssetSnapshot> {
        None
    }

    /// Re-register an event-sound definition from a portable checkpoint.
    /// Backends without snapshot support return `None` and remain fail-closed.
    fn restore_sound_asset(
        &mut self,
        _asset: &SoundAssetSnapshot,
    ) -> Result<Option<SoundHandle>, RegisterError> {
        Ok(None)
    }

    /// Plays a sound.
    fn start_sound(
        &mut self,
        sound: SoundHandle,
        settings: &swf::SoundInfo,
    ) -> Result<SoundInstanceHandle, DecodeError>;

    /// Starts playing a "stream" sound, which is an audio stream that is distributed
    /// among the frames of a Flash MovieClip.
    fn start_stream(
        &mut self,
        clip_data: crate::tag_utils::SwfSlice,
        handle: &swf::SoundStreamHead,
    ) -> Result<SoundInstanceHandle, DecodeError>;

    /// Whether this backend can resume a timeline stream at a saved decoder position.
    fn supports_timeline_stream_checkpoints(&self) -> bool {
        false
    }

    /// Starts a timeline stream after consuming audio up to its saved position.
    fn start_stream_at_position(
        &mut self,
        clip_data: crate::tag_utils::SwfSlice,
        handle: &swf::SoundStreamHead,
        position_ms: f64,
    ) -> Result<SoundInstanceHandle, DecodeError> {
        if position_ms == 0.0 {
            self.start_stream(clip_data, handle)
        } else {
            Err(DecodeError::CheckpointUnsupported)
        }
    }

    /// Starts playing a "stream" sound, which is an audio stream that is
    /// distributed among multiple chunks of a larger data stream such as a
    /// Flash MovieClip or video container format.
    ///
    /// The `handle` parameter should refer to an actual SWF `SoundStreamHead`
    /// tag for SWF-wrapped audio. Other container formats will need to have
    /// their data converted to an equivalent SWF tag.
    ///
    /// MP3 data within the substream is expected to have sample count and
    /// seek offset data at the head of each chunk (SWF19 p.184). This is used
    /// to allow MP3 data to be buffered across multiple chunks or frames as
    /// necessary for playback.
    ///
    /// The sound instance constructed by this function explicitly supports
    /// streaming additional data to it by appending chunks to the underlying
    /// `Substream`, if the sound is still playing.
    fn start_substream(
        &mut self,
        stream_data: Substream,
        stream_info: &SoundStreamInfo,
    ) -> Result<SoundInstanceHandle, DecodeError>;

    /// Whether this backend can cold-resume a decoded substream at a sample
    /// position by rebuilding its decoder from the archived compressed data.
    fn supports_substream_checkpoints(&self) -> bool {
        false
    }

    /// Starts a substream after consuming decoded output up to its saved
    /// position. Backends without portable decoder replay only support zero.
    fn start_substream_at_position(
        &mut self,
        stream_data: Substream,
        stream_info: &SoundStreamInfo,
        position_ms: f64,
    ) -> Result<SoundInstanceHandle, DecodeError> {
        if position_ms == 0.0 {
            self.start_substream(stream_data, stream_info)
        } else {
            Err(DecodeError::CheckpointUnsupported)
        }
    }

    /// Stops a playing sound instance.
    /// No-op if the sound is not playing.
    fn stop_sound(&mut self, sound: SoundInstanceHandle);

    /// Good ol' stopAllSounds() :-)
    fn stop_all_sounds(&mut self);

    /// Get the position of a sound instance in milliseconds.
    /// Returns `None` if the sound is not/no longer playing
    fn get_sound_position(&self, instance: SoundInstanceHandle) -> Option<f64>;

    /// Get the duration of a sound.
    /// Returns `None` if the sound is not registered.
    fn get_sound_duration(&self, sound: SoundHandle) -> Option<FloatDuration>;

    /// Get the size of the data stored within a given sound.
    ///
    /// This is specifically measured in compressed bytes.
    fn get_sound_size(&self, sound: SoundHandle) -> Option<u32>;

    /// Get the sound format that a given sound was added with.
    fn get_sound_format(&self, sound: SoundHandle) -> Option<&swf::SoundFormat>;

    /// Set the volume transform for a sound instance.
    fn set_sound_transform(&mut self, instance: SoundInstanceHandle, transform: SoundTransform);

    fn get_sound_peak(&mut self, instance: SoundInstanceHandle) -> Option<[f32; 2]>;

    /// Allows the audio backend to update.
    ///
    /// Runs once per event loop iteration.
    fn tick(&mut self) {}

    /// Inform the audio backend of the current stage frame rate.
    ///
    /// This is only necessary if your particular audio backend needs to know
    /// what the stage frame rate is. Otherwise, you are free to avoid
    /// implementing it.
    fn set_frame_rate(&mut self, _frame_rate: f64) {}

    /// The approximate interval that this backend updates a sound's position value. `None` if the
    /// value is unknown.
    ///
    /// This determines the time threshold for syncing embedded audio streams to the animation.
    fn position_resolution(&self) -> Option<Duration> {
        None
    }

    /// Returns the master volume of the audio backend.
    fn volume(&self) -> f32;

    /// Sets the master volume of the audio backend.
    fn set_volume(&mut self, volume: f32);

    /// Returns the last whole window of output samples.
    fn get_sample_history(&self) -> [[f32; 2]; 1024];

    /// Determine if a sound is still playing.
    fn is_sound_playing(&self, instance: SoundInstanceHandle) -> bool {
        self.get_sound_position(instance).is_some()
    }
}

/// Information about a sound provided to `NullAudioBackend`.
struct NullSound {
    /// The duration of the sound.
    duration: FloatDuration,

    /// The compressed size of the sound data, excluding MP3 latency seek data.
    size: u32,

    /// The stated format of the sound data.
    format: swf::SoundFormat,
}

/// Audio backend that ignores all audio.
pub struct NullAudioBackend {
    sounds: SlotMap<SoundHandle, NullSound>,
    volume: f32,
}

impl NullAudioBackend {
    pub fn new() -> NullAudioBackend {
        NullAudioBackend {
            sounds: SlotMap::with_key(),
            volume: 1.0,
        }
    }
}

impl AudioBackend for NullAudioBackend {
    fn play(&mut self) {}
    fn pause(&mut self) {}
    fn register_sound(&mut self, sound: &swf::Sound) -> Result<SoundHandle, RegisterError> {
        // Slice off latency seek for MP3 data.
        let data = if sound.format.compression == swf::AudioCompression::Mp3 {
            sound.data.get(2..).ok_or(RegisterError::ShortMp3)?
        } else {
            sound.data
        };

        // AS duration does not subtract `skip_sample_frames`.
        let num_sample_frames: f64 = sound.num_samples.into();
        let sample_rate: f64 = sound.format.sample_rate.into();
        let duration = FloatDuration::from_millis(num_sample_frames * 1000.0 / sample_rate);

        Ok(self.sounds.insert(NullSound {
            duration,
            size: data.len() as u32,
            format: sound.format.clone(),
        }))
    }

    fn register_mp3(&mut self, _data: &[u8]) -> Result<SoundHandle, DecodeError> {
        Ok(self.sounds.insert(NullSound {
            size: 0,
            duration: FloatDuration::ZERO,
            format: swf::SoundFormat {
                compression: swf::AudioCompression::Mp3,
                sample_rate: 44100,
                is_stereo: true,
                is_16_bit: true,
            },
        }))
    }

    fn start_sound(
        &mut self,
        _sound: SoundHandle,
        _sound_info: &swf::SoundInfo,
    ) -> Result<SoundInstanceHandle, DecodeError> {
        Ok(SoundInstanceHandle::null())
    }

    fn start_stream(
        &mut self,
        _clip_data: crate::tag_utils::SwfSlice,
        _handle: &swf::SoundStreamHead,
    ) -> Result<SoundInstanceHandle, DecodeError> {
        Ok(SoundInstanceHandle::null())
    }

    fn start_substream(
        &mut self,
        _stream_data: Substream,
        _handle: &SoundStreamInfo,
    ) -> Result<SoundInstanceHandle, DecodeError> {
        Ok(SoundInstanceHandle::null())
    }

    fn stop_sound(&mut self, _sound: SoundInstanceHandle) {}

    fn stop_all_sounds(&mut self) {}
    // A null backend does not advance playback time. Returning zero pretends
    // that an active stream is frozen and makes Player's stream-sync logic
    // stall the timeline; report that no audio clock is available instead.
    fn get_sound_position(&self, _instance: SoundInstanceHandle) -> Option<f64> {
        None
    }
    fn get_sound_duration(&self, sound: SoundHandle) -> Option<FloatDuration> {
        if let Some(sound) = self.sounds.get(sound) {
            Some(sound.duration)
        } else {
            None
        }
    }
    fn get_sound_size(&self, sound: SoundHandle) -> Option<u32> {
        if let Some(sound) = self.sounds.get(sound) {
            Some(sound.size)
        } else {
            None
        }
    }

    fn get_sound_format(&self, sound: SoundHandle) -> Option<&swf::SoundFormat> {
        self.sounds.get(sound).map(|s| &s.format)
    }

    fn set_sound_transform(&mut self, _instance: SoundInstanceHandle, _transform: SoundTransform) {}

    fn get_sound_peak(&mut self, _instance: SoundInstanceHandle) -> Option<[f32; 2]> {
        None
    }

    fn volume(&self) -> f32 {
        self.volume
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume = volume;
    }

    fn get_sample_history(&self) -> [[f32; 2]; 1024] {
        [[0.0f32; 2]; 1024]
    }
}

impl Default for NullAudioBackend {
    fn default() -> Self {
        NullAudioBackend::new()
    }
}

#[derive(Collect)]
#[collect(no_drop)]
pub struct AudioManager<'gc> {
    /// The list of actively playing sounds.
    sounds: Vec<SoundInstance<'gc>>,

    /// The global sound transform applied to all sounds.
    #[collect(require_static)]
    global_sound_transform: display_object::SoundTransform,

    /// The number of seconds that a timeline audio stream should buffer before playing.
    ///
    /// This is returned by `_soundbuftime` in AVM1 and `SoundMixer.bufferTime` in AVM2.
    /// Currently unused by Ruffle.
    /// [ActionScript 3.0: SoundMixer.bufferTime](https://help.adobe.com/en_US/FlashPlatform/reference/actionscript/3/flash/media/SoundMixer.html#bufferTime)
    stream_buffer_time: i32,

    /// Whether a sound transform has been changed.
    transforms_dirty: bool,
}

impl<'gc> AudioManager<'gc> {
    /// The maximum number of sound instances that can play at once.
    pub const MAX_SOUNDS: usize = 32;

    /// The default timeline stream buffer time in seconds.
    pub const DEFAULT_STREAM_BUFFER_TIME: i32 = 5;

    /// The threshold in seconds where an audio stream is considered too out-of-sync and will be stopped.
    pub const STREAM_RESTART_THRESHOLD: f64 = 1.0;

    /// The minimum audio syncing threshold in seconds.
    ///
    /// The player will adjust animation speed to stay within this many seconds of the audio track.
    pub const STREAM_DEFAULT_SYNC_THRESHOLD: f64 = 0.2;

    pub fn new() -> Self {
        Self {
            sounds: Vec::with_capacity(Self::MAX_SOUNDS),
            global_sound_transform: Default::default(),
            stream_buffer_time: Self::DEFAULT_STREAM_BUFFER_TIME,
            transforms_dirty: false,
        }
    }

    /// Update state of active sounds. Should be called once per frame.
    pub fn update_sounds(context: &mut UpdateContext<'gc>) {
        let mc = context.gc();

        // We can't use 'context' to construct an event inside the
        // 'retain()' closure, so we queue the events up here, and fire
        // them after running 'retain()'
        let mut event_targets = Vec::new();

        // Update the position of sounds, and remove any completed sounds.
        context.audio_manager.sounds.retain(|sound| {
            if let Some(pos) = context.audio.get_sound_position(sound.instance) {
                // Sounds still playing; update position for AVM1 sounds.
                // AVM2 sounds do not update position and instead grab the position on demand.

                if let Some(object) = sound.avm1_object
                    && let NativeObject::Sound(sound) = object.native()
                {
                    sound.set_position(pos.round() as u32);
                }
                true
            } else {
                // Sound ended.
                let duration = sound
                    .sound
                    .and_then(|sound| context.audio.get_sound_duration(sound))
                    .unwrap_or_default();
                if let Some(object) = sound.avm1_object {
                    if let NativeObject::Sound(sound) = object.native() {
                        sound.set_position(duration.as_millis().round() as u32);
                    }

                    // Fire soundComplete event.
                    if let Some(root) = context.stage.root_clip() {
                        let method_name = AvmString::new_ascii_static(mc, b"onSoundComplete");

                        context.action_queue.queue_action(
                            root,
                            crate::context::ActionType::Method {
                                object,
                                name: method_name,
                                args: vec![],
                            },
                            false,
                        );
                    }
                }

                if let Some(object) = sound.avm2_object {
                    object.set_position(duration.as_millis());

                    event_targets.push(object);
                }

                false
            }
        });

        for target in event_targets {
            let event = Avm2EventObject::bare_default_event(context, "soundComplete");
            Avm2::dispatch_event(context, event, target.into());
        }

        // Update sound transforms, if dirty.
        context.audio_manager.update_sound_transforms(context.audio);
    }

    /// Starts a sound and optionally associates it with a Display Object.
    /// Sounds associated with DOs are an AVM1/Timeline concept and should not be called from AVM2 scripts.
    pub fn start_sound(
        &mut self,
        audio: &mut dyn AudioBackend,
        sound: SoundHandle,
        settings: &swf::SoundInfo,
        transform: Option<display_object::SoundTransform>,
        display_object: Option<DisplayObject<'gc>>,
        avm1_object: Option<Avm1Object<'gc>>,
    ) -> Option<SoundInstanceHandle> {
        if self.sounds.len() < Self::MAX_SOUNDS {
            let handle = audio
                .start_sound(sound, settings)
                .map_err(|e| tracing::warn!("Cannot start sound: {e}"))
                .ok()?;
            let mut instance = SoundInstance {
                sound: Some(sound),
                sound_info: Some(settings.clone()),
                instance: handle,
                display_object,
                transform: display_object::SoundTransform::default(),
                avm1_object,
                avm2_object: None,
                avm2_sound_object: None,
                stream_start_frame: None,
                stream_start_tag_position: None,
            };

            if let Some(transform) = transform {
                instance.transform = transform;
            }

            audio.set_sound_transform(handle, self.transform_for_sound(&instance));
            self.sounds.push(instance);
            Some(handle)
        } else {
            None
        }
    }

    pub fn attach_avm2_sound_channel(
        &mut self,
        instance: SoundInstanceHandle,
        avm2_object: SoundChannelObject<'gc>,
    ) {
        if let Some(i) = self
            .sounds
            .iter()
            .position(|other| other.instance == instance)
        {
            let instance = &mut self.sounds[i];
            instance.avm2_object = Some(avm2_object);
        }
    }

    pub fn attach_avm2_sound_object(
        &mut self,
        instance: SoundInstanceHandle,
        avm2_object: SoundObject<'gc>,
    ) {
        if let Some(instance) = self
            .sounds
            .iter_mut()
            .find(|other| other.instance == instance)
        {
            instance.avm2_sound_object = Some(avm2_object);
        }
    }

    pub fn attach_avm1_sound_object(
        &mut self,
        instance: SoundInstanceHandle,
        avm1_object: Avm1Object<'gc>,
    ) {
        if let Some(sound) = self
            .sounds
            .iter_mut()
            .find(|sound| sound.instance == instance)
        {
            sound.avm1_object = Some(avm1_object);
        }
    }

    pub fn stop_sound(&mut self, audio: &mut dyn AudioBackend, instance: SoundInstanceHandle) {
        if let Some(i) = self
            .sounds
            .iter()
            .position(|other| other.instance == instance)
        {
            let instance = &self.sounds[i];
            if instance.stream_start_frame.is_some()
                && std::env::var_os("RUFFLE_TRACE_AUDIO").is_some()
            {
                let owner = instance.display_object.map_or(0, |object| object.id());
                let frame = instance
                    .display_object
                    .and_then(|object| object.as_movie_clip())
                    .map_or(0, |clip| clip.current_frame());
                eprintln!(
                    "[ruffle.audio.stream] action=stop owner={owner} frame={frame} startedAt={}",
                    instance.stream_start_frame.unwrap_or(0),
                );
            }
            audio.stop_sound(instance.instance);
            self.sounds.swap_remove(i);
        }
    }

    pub fn stop_sounds_with_handle(&mut self, audio: &mut dyn AudioBackend, sound: SoundHandle) {
        self.sounds.retain(move |other| {
            if other.sound == Some(sound) {
                audio.stop_sound(other.instance);
                false
            } else {
                true
            }
        });
    }

    /// Stops any sound associated with the given Display Object.
    /// Sounds associated with DOs are an AVM1/Timeline concept and should not be called from AVM2 scripts.
    pub fn stop_sounds_with_display_object(
        &mut self,
        audio: &mut dyn AudioBackend,
        display_object: DisplayObject<'gc>,
    ) {
        self.sounds.retain(move |sound| {
            if let Some(other) = sound.display_object {
                // [NA] This may or may not be correct, Flash is very inconsistent here
                // If you make 50 movies with the same path and attach sounds to one of them,
                // they all stop when you stop one of the movies.
                // However, it also stops (some of?) them when they've changed their name too...

                // Path can be expensive, so do the cheap checks first
                if DisplayObject::ptr_eq(other, display_object)
                    || (other.name() == display_object.name()
                        && other.path() == display_object.path())
                {
                    audio.stop_sound(sound.instance);
                    return false;
                }
            }
            true
        });
    }

    /// Stops any sound associated with the given Display Object and its children. The DO must represent the parent.
    /// Sounds associated with DOs are an AVM1/Timeline concept and should not be called from AVM2 scripts.
    pub fn stop_sounds_on_parent_and_children(
        &mut self,
        audio: &mut dyn AudioBackend,
        display_object: DisplayObject<'gc>,
    ) {
        self.sounds.retain(move |sound| {
            let mut other = sound.display_object;
            while let Some(other_do) = other {
                if DisplayObject::ptr_eq(other_do, display_object) {
                    audio.stop_sound(sound.instance);
                    return false;
                }
                other = other_do.parent();
            }
            true
        });
    }

    pub fn stop_all_sounds(&mut self, audio: &mut dyn AudioBackend) {
        self.sounds.clear();
        audio.stop_all_sounds();
    }

    pub fn is_sound_playing(&self, sound: SoundInstanceHandle) -> bool {
        self.sounds.iter().any(|other| other.instance == sound)
    }

    /// Whether this manager currently owns instances whose backend playback
    /// state must be included in a portable runtime checkpoint.
    pub fn has_active_sounds(&self) -> bool {
        !self.sounds.is_empty()
    }

    /// Return active AVM2 SoundChannel wrappers and the audio handles they own.
    pub fn active_avm2_sound_channels(
        &self,
    ) -> Vec<(SoundInstanceHandle, SoundChannelObject<'gc>)> {
        self.sounds
            .iter()
            .filter_map(|sound| sound.avm2_object.map(|channel| (sound.instance, channel)))
            .collect()
    }

    /// Return loaded AVM2 Sound source wrappers and the audio instances using them.
    pub fn active_avm2_sound_objects(&self) -> Vec<(SoundInstanceHandle, SoundObject<'gc>)> {
        self.sounds
            .iter()
            .filter_map(|sound| {
                sound
                    .avm2_sound_object
                    .map(|object| (sound.instance, object))
            })
            .collect()
    }

    /// Return active AVM1 Sound wrappers and their audio instances.
    pub fn active_avm1_sound_objects(&self) -> Vec<(SoundInstanceHandle, Avm1Object<'gc>)> {
        self.sounds
            .iter()
            .filter_map(|sound| sound.avm1_object.map(|object| (sound.instance, object)))
            .collect()
    }

    /// Number of active sound instances associated with AVM2 SoundChannel objects.
    pub fn avm2_sound_channel_count(&self) -> usize {
        self.sounds
            .iter()
            .filter(|sound| sound.avm2_object.is_some())
            .count()
    }

    /// Captures active non-stream event sounds without an AVM wrapper, using a
    /// single-pass, envelope-free SoundInfo. AVM2 SoundChannel wrappers require
    /// the graph-aware variant below; other sounds remain fail-closed.
    pub fn snapshot_active_event_sounds(
        &self,
        audio: &dyn AudioBackend,
    ) -> Option<Vec<ActiveSoundSnapshot>> {
        self.snapshot_active_event_sounds_with_channels(
            audio,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
        )
    }

    /// Captures active event sounds with graph identities for any attached
    /// AVM2 SoundChannel wrappers.
    pub fn snapshot_active_event_sounds_with_channels(
        &self,
        audio: &dyn AudioBackend,
        channel_nodes: &std::collections::HashMap<SoundInstanceHandle, NodeId>,
        sound_object_nodes: &std::collections::HashMap<SoundInstanceHandle, NodeId>,
        avm1_sound_nodes: &std::collections::HashMap<SoundInstanceHandle, NodeId>,
    ) -> Option<Vec<ActiveSoundSnapshot>> {
        self.sounds
            .iter()
            .filter(|sound| sound.stream_start_frame.is_none())
            .map(|sound| {
                let sound_handle = sound.sound?;
                let settings = sound.sound_info.as_ref()?;
                if sound.stream_start_frame.is_some() || settings.num_loops != 1 {
                    return None;
                }
                let sound_channel_node = if sound.avm2_object.is_some() {
                    Some(*channel_nodes.get(&sound.instance)?)
                } else {
                    None
                };
                let sound_object_node = if sound.avm2_sound_object.is_some() {
                    Some(*sound_object_nodes.get(&sound.instance)?)
                } else {
                    None
                };
                let avm1_sound_node = if sound.avm1_object.is_some() {
                    Some(*avm1_sound_nodes.get(&sound.instance)?)
                } else {
                    None
                };
                let position_ms = audio.get_sound_position(sound.instance)?;
                if !position_ms.is_finite() || position_ms < 0.0 {
                    return None;
                }
                let asset = audio.snapshot_sound_asset(sound_handle)?;
                let envelope = if let Some(envelope) = &settings.envelope {
                    let start_sample = f64::from(settings.in_sample.unwrap_or(0))
                        + f64::from(asset.skip_sample_frames) * 44_100.0
                            / f64::from(asset.format.sample_rate);
                    let cursor_sample = (position_ms * 44.1 - start_sample).round();
                    if !cursor_sample.is_finite()
                        || !(0.0..=u32::MAX as f64).contains(&cursor_sample)
                    {
                        return None;
                    }
                    Some(snapshot_sound_envelope(envelope, cursor_sample as u32)?)
                } else {
                    None
                };
                let display_path = sound
                    .display_object
                    .map(|object| crate::loader::snapshot_display_object_path(object));
                if display_path.as_ref().is_some_and(|path| {
                    path.anchor != crate::player_state::DisplayObjectPathAnchor::Stage
                }) {
                    return None;
                }
                Some(ActiveSoundSnapshot {
                    asset: StateSoundAssetSnapshot {
                        compression: asset.format.compression as u8,
                        sample_rate: asset.format.sample_rate,
                        is_stereo: asset.format.is_stereo,
                        is_16_bit: asset.format.is_16_bit,
                        data: asset.data,
                        num_sample_frames: asset.num_sample_frames,
                        skip_sample_frames: asset.skip_sample_frames,
                    },
                    settings: SoundInfoSnapshot {
                        event: settings.event as u8,
                        in_sample: settings.in_sample,
                        out_sample: settings.out_sample,
                        num_loops: settings.num_loops,
                        envelope,
                    },
                    position_ms,
                    local_transform: StateSoundTransformSnapshot {
                        volume: sound.transform.volume as i32,
                        left_to_left: sound.transform.left_to_left as i32,
                        left_to_right: sound.transform.left_to_right as i32,
                        right_to_left: sound.transform.right_to_left as i32,
                        right_to_right: sound.transform.right_to_right as i32,
                    },
                    display_path,
                    sound_channel_node,
                    sound_object_node,
                    avm1_sound_node,
                })
            })
            .collect()
    }

    /// Snapshot active timeline streams. Their source is recoverable from the
    /// owning MovieClip's SWF data and saved stream-start tag cursor.
    pub fn snapshot_timeline_streams(
        &self,
        audio: &dyn AudioBackend,
    ) -> Option<Vec<crate::player_state::TimelineSoundStreamSnapshot>> {
        self.sounds
            .iter()
            .filter(|sound| sound.stream_start_frame.is_some())
            .map(|sound| {
                let clip = sound.display_object?.as_movie_clip()?;
                let snapshot = crate::player_state::TimelineSoundStreamSnapshot {
                    display_path: crate::loader::snapshot_display_object_path(clip.into()),
                    start_frame: sound.stream_start_frame?,
                    start_tag_position: sound.stream_start_tag_position?,
                    position_ms: audio.get_sound_position(sound.instance)?,
                };
                snapshot.is_valid().then_some(snapshot)
            })
            .collect()
    }

    /// Rebuild a timeline stream from its owning MovieClip and decoder cursor.
    pub fn restore_timeline_stream(
        &mut self,
        audio: &mut dyn AudioBackend,
        movie_clip: MovieClip<'gc>,
        start_frame: u16,
        start_tag_position: u64,
        position_ms: f64,
    ) -> Option<SoundInstanceHandle> {
        if self.sounds.len() >= Self::MAX_SOUNDS {
            return None;
        }
        let (data, stream_info) = movie_clip.audio_stream_source_at(start_tag_position)?;
        let handle = audio
            .start_stream_at_position(data, &stream_info, position_ms)
            .ok()?;
        let instance = SoundInstance {
            sound: None,
            sound_info: None,
            instance: handle,
            display_object: Some(movie_clip.into()),
            transform: display_object::SoundTransform::default(),
            avm1_object: None,
            avm2_object: None,
            avm2_sound_object: None,
            stream_start_frame: Some(start_frame),
            stream_start_tag_position: Some(start_tag_position),
        };
        audio.set_sound_transform(handle, self.transform_for_sound(&instance));
        movie_clip.set_audio_stream_handle(handle);
        self.sounds.push(instance);
        Some(handle)
    }

    /// Rebuilds supported event-sound decoders and attaches their display
    /// object identities after the Stage graph has been restored.
    pub fn restore_active_event_sounds(
        &mut self,
        audio: &mut dyn AudioBackend,
        stage: DisplayObject<'gc>,
        snapshots: &[ActiveSoundSnapshot],
        sound_object_handles: &std::collections::HashMap<NodeId, SoundHandle>,
        avm1_source_handles: &std::collections::HashMap<NodeId, SoundHandle>,
    ) -> Option<Vec<(SoundInstanceHandle, SoundHandle)>> {
        let mut restored: Vec<SoundInstance<'gc>> = Vec::with_capacity(snapshots.len());
        let mut legacy_avm1_source_handles = std::collections::HashMap::new();
        for snapshot in snapshots {
            let Some(compression) = swf::AudioCompression::from_u8(snapshot.asset.compression)
            else {
                for sound in restored {
                    audio.stop_sound(sound.instance);
                }
                return None;
            };
            let asset = SoundAssetSnapshot {
                format: swf::SoundFormat {
                    compression,
                    sample_rate: snapshot.asset.sample_rate,
                    is_stereo: snapshot.asset.is_stereo,
                    is_16_bit: snapshot.asset.is_16_bit,
                },
                data: snapshot.asset.data.clone(),
                num_sample_frames: snapshot.asset.num_sample_frames,
                skip_sample_frames: snapshot.asset.skip_sample_frames,
            };
            let sound_handle = if let Some(node_id) = snapshot.sound_object_node {
                let Some(sound_handle) = sound_object_handles.get(&node_id).copied() else {
                    for sound in restored {
                        audio.stop_sound(sound.instance);
                    }
                    return None;
                };
                let Some(source_asset) = audio.snapshot_sound_asset(sound_handle) else {
                    for sound in restored {
                        audio.stop_sound(sound.instance);
                    }
                    return None;
                };
                if source_asset.format.compression as u8 != snapshot.asset.compression
                    || source_asset.format.sample_rate != snapshot.asset.sample_rate
                    || source_asset.format.is_stereo != snapshot.asset.is_stereo
                    || source_asset.format.is_16_bit != snapshot.asset.is_16_bit
                    || source_asset.data != snapshot.asset.data
                    || source_asset.num_sample_frames != snapshot.asset.num_sample_frames
                    || source_asset.skip_sample_frames != snapshot.asset.skip_sample_frames
                {
                    for sound in restored {
                        audio.stop_sound(sound.instance);
                    }
                    return None;
                }
                sound_handle
            } else if let Some(node_id) = snapshot.avm1_sound_node {
                if let Some(sound_handle) = avm1_source_handles.get(&node_id).copied() {
                    let Some(source_asset) = audio.snapshot_sound_asset(sound_handle) else {
                        for sound in restored {
                            audio.stop_sound(sound.instance);
                        }
                        return None;
                    };
                    if source_asset.format.compression as u8 != snapshot.asset.compression
                        || source_asset.format.sample_rate != snapshot.asset.sample_rate
                        || source_asset.format.is_stereo != snapshot.asset.is_stereo
                        || source_asset.format.is_16_bit != snapshot.asset.is_16_bit
                        || source_asset.data != snapshot.asset.data
                        || source_asset.num_sample_frames != snapshot.asset.num_sample_frames
                        || source_asset.skip_sample_frames != snapshot.asset.skip_sample_frames
                    {
                        for sound in restored {
                            audio.stop_sound(sound.instance);
                        }
                        return None;
                    }
                    sound_handle
                } else if let Some(sound_handle) = legacy_avm1_source_handles.get(&node_id).copied()
                {
                    sound_handle
                } else {
                    let Ok(Some(sound_handle)) = audio.restore_sound_asset(&asset) else {
                        for sound in restored {
                            audio.stop_sound(sound.instance);
                        }
                        return None;
                    };
                    legacy_avm1_source_handles.insert(node_id, sound_handle);
                    sound_handle
                }
            } else {
                let Ok(Some(sound_handle)) = audio.restore_sound_asset(&asset) else {
                    for sound in restored {
                        audio.stop_sound(sound.instance);
                    }
                    return None;
                };
                sound_handle
            };
            let Some(event) = swf::SoundEvent::from_u8(snapshot.settings.event) else {
                for sound in restored {
                    audio.stop_sound(sound.instance);
                }
                return None;
            };
            let in_sample = (snapshot.position_ms * 44.1).round();
            if !in_sample.is_finite() || !(0.0..=u32::MAX as f64).contains(&in_sample) {
                for sound in restored {
                    audio.stop_sound(sound.instance);
                }
                return None;
            }
            let settings = swf::SoundInfo {
                event,
                in_sample: Some(in_sample as u32),
                out_sample: snapshot.settings.out_sample,
                num_loops: 1,
                envelope: snapshot.settings.envelope.as_ref().map(|envelope| {
                    envelope
                        .iter()
                        .map(|point| swf::SoundEnvelopePoint {
                            sample: point.sample,
                            left_volume: point.left_volume,
                            right_volume: point.right_volume,
                        })
                        .collect()
                }),
            };
            let display_object = match &snapshot.display_path {
                Some(path) => {
                    let Some(object) =
                        crate::loader::resolve_display_object_path(path, stage, None)
                    else {
                        for sound in restored {
                            audio.stop_sound(sound.instance);
                        }
                        return None;
                    };
                    Some(object)
                }
                None => None,
            };
            let Ok(instance) = audio.start_sound(sound_handle, &settings) else {
                for sound in restored {
                    audio.stop_sound(sound.instance);
                }
                return None;
            };
            restored.push(SoundInstance {
                instance,
                sound: Some(sound_handle),
                sound_info: Some(settings),
                display_object,
                transform: display_object::SoundTransform {
                    volume: snapshot.local_transform.volume,
                    left_to_left: snapshot.local_transform.left_to_left,
                    left_to_right: snapshot.local_transform.left_to_right,
                    right_to_left: snapshot.local_transform.right_to_left,
                    right_to_right: snapshot.local_transform.right_to_right,
                },
                avm1_object: None,
                avm2_object: None,
                avm2_sound_object: None,
                stream_start_frame: None,
                stream_start_tag_position: None,
            });
        }
        for sound in &restored {
            audio.set_sound_transform(sound.instance, self.transform_for_sound(sound));
        }
        let handles = restored
            .iter()
            .map(|sound| {
                (
                    sound.instance,
                    sound.sound.expect("restored event sound has a source"),
                )
            })
            .collect();
        self.sounds.extend(restored);
        Some(handles)
    }

    pub fn is_sound_playing_with_handle(&self, sound: SoundHandle) -> bool {
        self.sounds.iter().any(|other| other.sound == Some(sound))
    }

    pub fn start_stream(
        &mut self,
        audio: &mut dyn AudioBackend,
        movie_clip: MovieClip<'gc>,
        clip_frame: u16,
        data: crate::tag_utils::SwfSlice,
        stream_info: &swf::SoundStreamHead,
    ) -> Option<SoundInstanceHandle> {
        if self.sounds.len() < Self::MAX_SOUNDS {
            let handle = audio.start_stream(data, stream_info).ok()?;
            if std::env::var_os("RUFFLE_TRACE_AUDIO").is_some() {
                eprintln!(
                    "[ruffle.audio.stream] action=start owner={} frame={clip_frame}",
                    movie_clip.id(),
                );
            }
            let instance = SoundInstance {
                sound: None,
                sound_info: None,
                instance: handle,
                display_object: Some(movie_clip.into()),
                transform: display_object::SoundTransform::default(),
                avm1_object: None,
                avm2_object: None,
                avm2_sound_object: None,
                stream_start_frame: Some(clip_frame),
                stream_start_tag_position: Some(movie_clip.tag_stream_position()),
            };
            audio.set_sound_transform(handle, self.transform_for_sound(&instance));
            self.sounds.push(instance);
            Some(handle)
        } else {
            None
        }
    }

    pub fn start_substream(
        &mut self,
        audio: &mut dyn AudioBackend,
        stream_data: Substream,
        movie_clip: MovieClip<'gc>,
        stream_info: &SoundStreamInfo,
    ) -> Result<SoundInstanceHandle, DecodeError> {
        if self.sounds.len() < Self::MAX_SOUNDS {
            let handle = audio.start_substream(stream_data, stream_info)?;
            let instance = SoundInstance {
                sound: None,
                sound_info: None,
                instance: handle,
                display_object: Some(movie_clip.into()),
                transform: display_object::SoundTransform::default(),
                avm1_object: None,
                avm2_object: None,
                avm2_sound_object: None,
                stream_start_frame: None,
                stream_start_tag_position: None,
            };
            audio.set_sound_transform(handle, self.transform_for_sound(&instance));
            self.sounds.push(instance);
            Ok(handle)
        } else {
            Err(DecodeError::TooManySounds)
        }
    }

    /// Returns the difference in seconds between the primary audio stream's time and the player's time.
    pub fn audio_skew_time(&mut self, audio: &mut dyn AudioBackend, offset_ms: f64) -> f64 {
        // Consider the first playing "stream" sound to be the primary audio track.
        // Needs research: It's not clear how Flash handles the case of multiple stream sounds.
        let (i, skew) = self
            .sounds
            .iter()
            .enumerate()
            .find_map(|(i, instance)| {
                let start_frame = instance.stream_start_frame?;
                let clip = instance
                    .display_object
                    .and_then(|clip| clip.as_movie_clip())?;
                let stream_pos = audio.get_sound_position(instance.instance)?;
                let frame_rate = clip.movie().frame_rate().to_f64();

                // Calculate the difference in time between the owning movie clip and its audio track.
                // If the difference is beyond some threshold, inform the player to adjust playback speed.
                let timeline_pos = f64::from(clip.current_frame().saturating_sub(start_frame))
                    / frame_rate
                    + offset_ms / 1000.0;

                Some((i, stream_pos / 1000.0 - timeline_pos))
            })
            .unwrap_or_default();

        // Calculate the syncing threshold based on the audio backend's frequency in updating sound position.
        let sync_threshold = audio
            .position_resolution()
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(Self::STREAM_DEFAULT_SYNC_THRESHOLD);

        if skew.abs() >= Self::STREAM_RESTART_THRESHOLD {
            // Way out of sync, let's stop the entire stream.
            // The movie clip will probably restart it naturally on the next frame.
            let instance = &self.sounds[i];
            audio.stop_sound(instance.instance);
            self.sounds.swap_remove(i);
            0.0
        } else if skew.abs() >= sync_threshold {
            // Slightly out of sync, adjust player speed to compensate.
            skew
        } else {
            // More or less in sync, no adjustment.
            0.0
        }
    }

    pub fn global_sound_transform(&self) -> &display_object::SoundTransform {
        &self.global_sound_transform
    }

    pub fn set_global_sound_transform(&mut self, sound_transform: display_object::SoundTransform) {
        self.global_sound_transform = sound_transform;
        self.transforms_dirty = true;
    }

    /// Get the local sound transform of a single sound instance.
    pub fn local_sound_transform(
        &self,
        instance: SoundInstanceHandle,
    ) -> Option<&display_object::SoundTransform> {
        if let Some(i) = self
            .sounds
            .iter()
            .position(|other| other.instance == instance)
        {
            let instance = &self.sounds[i];
            Some(&instance.transform)
        } else {
            None
        }
    }

    /// Set the local sound transform of a single sound instance.
    pub fn set_local_sound_transform(
        &mut self,
        instance: SoundInstanceHandle,
        sound_transform: display_object::SoundTransform,
    ) {
        if let Some(i) = self
            .sounds
            .iter()
            .position(|other| other.instance == instance)
        {
            let instance = &mut self.sounds[i];

            instance.transform = sound_transform;
            self.transforms_dirty = true;
        }
    }

    pub fn set_sound_transform_with_handle(
        &mut self,
        sound: SoundHandle,
        sound_transform: display_object::SoundTransform,
    ) {
        let mut changed = false;

        for other in &mut self.sounds {
            if other.sound == Some(sound) {
                other.transform = sound_transform;
                changed = true;
            }
        }

        if changed {
            self.transforms_dirty = true;
        }
    }

    /// Returns the number of seconds that a timeline audio stream should buffer before playing.
    ///
    /// Currently unused by Ruffle.
    pub fn stream_buffer_time(&self) -> i32 {
        self.stream_buffer_time
    }

    /// Sets the number of seconds that a timeline audio stream should buffer before playing.
    ///
    /// Currently unused by Ruffle.
    pub fn set_stream_buffer_time(&mut self, stream_buffer_time: i32) {
        self.stream_buffer_time = stream_buffer_time;
    }

    pub fn set_sound_transforms_dirty(&mut self) {
        self.transforms_dirty = true;
    }

    fn transform_for_sound(&self, sound: &SoundInstance<'gc>) -> SoundTransform {
        let mut transform = sound.transform;
        let mut parent = sound.display_object;
        while let Some(display_object) = parent {
            transform = transform.concat(display_object.base().sound_transform());
            parent = display_object.parent();
        }
        transform.concat(self.global_sound_transform).into()
    }

    /// Update the sound transforms for all sounds.
    /// This should be called whenever a sound transform changes on a display object.
    fn update_sound_transforms(&mut self, audio: &mut dyn AudioBackend) {
        // This updates the sound transform for all sounds, even though the transform has
        // only changed on a single display object. There are only a small amount
        // of sounds playing at any time, so this shouldn't be a big deal.
        if self.transforms_dirty {
            for sound in &self.sounds {
                let transform = self.transform_for_sound(sound);
                audio.set_sound_transform(sound.instance, transform);
            }
            self.transforms_dirty = false;
        }
    }

    pub fn perform_sound_event(
        display_object: DisplayObject<'gc>,
        context: &mut UpdateContext<'gc>,
        character_id: CharacterId,
        sound_info: &SoundInfo,
    ) {
        if let Some(handle) = context
            .library
            .library_for_movie_mut(display_object.movie())
            .get_sound(character_id)
        {
            use swf::SoundEvent;
            // Trace the authored cue before the backend decides whether it can play.
            // The headless worker has no output device or playback position.
            if std::env::var_os("RUFFLE_TRACE_AUDIO").is_some() {
                let action = match sound_info.event {
                    SoundEvent::Stop => "stop",
                    SoundEvent::Event | SoundEvent::Start => "start",
                };
                let frame = display_object
                    .as_movie_clip()
                    .map_or(0, |clip| clip.current_frame());
                eprintln!(
                    "[ruffle.audio] action={action} asset={character_id} owner={} frame={frame} syncNoMultiple={}",
                    display_object.id(),
                    u8::from(sound_info.event == SoundEvent::Start),
                );
            }
            // The sound event type is controlled by the "Sync" setting in the Flash IDE.
            match sound_info.event {
                // "Event" sounds always play, independent of the timeline.
                SoundEvent::Event => {
                    let _ =
                        context.start_sound(handle, sound_info, None, Some(display_object), None);
                }

                // "Start" sounds only play if an instance of the same sound is not already playing.
                SoundEvent::Start => {
                    if !context.is_sound_playing_with_handle(handle) {
                        let _ = context.start_sound(
                            handle,
                            sound_info,
                            None,
                            Some(display_object),
                            None,
                        );
                    }
                }

                // "Stop" stops any active instances of a given sound.
                SoundEvent::Stop => context.stop_sounds_with_handle(handle),
            }
        }
    }
}

fn snapshot_sound_envelope(
    envelope: &[swf::SoundEnvelopePoint],
    cursor_sample: u32,
) -> Option<Vec<crate::player_state::SoundEnvelopePointSnapshot>> {
    if envelope
        .windows(2)
        .any(|points| points[0].sample >= points[1].sample)
        || envelope
            .iter()
            .any(|point| !point.left_volume.is_finite() || !point.right_volume.is_finite())
    {
        return None;
    }
    let Some(first) = envelope.first() else {
        return Some(Vec::new());
    };
    let cursor = cursor_sample;
    let next_index = envelope.partition_point(|point| point.sample <= cursor);
    let (left_volume, right_volume) = if next_index == 0 {
        (first.left_volume, first.right_volume)
    } else if next_index == envelope.len() {
        let point = &envelope[next_index - 1];
        (point.left_volume, point.right_volume)
    } else {
        let previous = &envelope[next_index - 1];
        let next = &envelope[next_index];
        let amount = (cursor - previous.sample) as f64 / f64::from(next.sample - previous.sample);
        (
            previous.left_volume + (next.left_volume - previous.left_volume) * amount as f32,
            previous.right_volume + (next.right_volume - previous.right_volume) * amount as f32,
        )
    };
    Some(
        std::iter::once(crate::player_state::SoundEnvelopePointSnapshot {
            sample: 0,
            left_volume,
            right_volume,
        })
        .chain(envelope[next_index..].iter().map(|point| {
            crate::player_state::SoundEnvelopePointSnapshot {
                sample: point.sample - cursor,
                left_volume: point.left_volume,
                right_volume: point.right_volume,
            }
        }))
        .collect(),
    )
}

impl Default for AudioManager<'_> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_sound_query_tracks_owned_instances() {
        let mut manager = AudioManager::new();
        assert!(!manager.has_active_sounds());
        manager.sounds.push(SoundInstance {
            instance: SoundInstanceHandle::default(),
            sound: None,
            sound_info: None,
            display_object: None,
            transform: display_object::SoundTransform::default(),
            avm1_object: None,
            avm2_object: None,
            avm2_sound_object: None,
            stream_start_frame: None,
            stream_start_tag_position: None,
        });
        assert!(manager.has_active_sounds());
    }

    #[cfg(feature = "audio")]
    #[test]
    fn timeline_stream_checkpoint_restarts_at_saved_decoder_position() {
        let mut tag_data = Vec::new();
        let sample_rate = 5512_u16;
        let mut block = vec![0_u8; usize::from(sample_rate) * 2];
        for (index, sample) in block.chunks_exact_mut(2).enumerate() {
            sample.copy_from_slice(&(index as i16).to_le_bytes());
        }
        let tag_code = 19_u16;
        let long_header = (tag_code << 6) | 63;
        tag_data.extend_from_slice(&long_header.to_le_bytes());
        tag_data.extend_from_slice(&(block.len() as u32).to_le_bytes());
        tag_data.extend_from_slice(&block);
        tag_data.extend_from_slice(&(1_u16 << 6).to_le_bytes());
        tag_data.extend_from_slice(&0_u16.to_le_bytes());

        let format = swf::SoundFormat {
            compression: swf::AudioCompression::Uncompressed,
            sample_rate,
            is_stereo: false,
            is_16_bit: true,
        };
        let stream_info = swf::SoundStreamHead {
            stream_format: format,
            playback_format: swf::SoundFormat {
                compression: swf::AudioCompression::UncompressedUnknownEndian,
                sample_rate,
                is_stereo: false,
                is_16_bit: true,
            },
            num_samples_per_block: sample_rate,
            latency_seek: 0,
        };
        let mut mixer = AudioMixer::new(2, u32::from(sample_rate));
        let handle = mixer
            .start_stream_at_position(
                crate::tag_utils::SwfSlice::from_bytes(tag_data.clone(), 10),
                &stream_info,
                100.0,
            )
            .unwrap();
        let position = mixer.get_sound_position(handle).unwrap();
        assert!((100.0..=101.0).contains(&position), "position={position}");
        assert!(
            mixer
                .start_stream_at_position(
                    crate::tag_utils::SwfSlice::from_bytes(tag_data, 10),
                    &stream_info,
                    2000.0,
                )
                .is_err()
        );
    }

    #[cfg(feature = "audio")]
    #[test]
    fn substream_checkpoint_restarts_at_saved_decoder_position() {
        let sample_rate = 5512_u16;
        let mut samples = Vec::with_capacity(usize::from(sample_rate) * 2);
        for index in 0..sample_rate {
            samples.extend_from_slice(&(index as i16).to_le_bytes());
        }
        let buffer = ruffle_common::buffer::Buffer::from(samples);
        let mut substream = Substream::new(buffer.clone());
        substream
            .append(buffer.get(0..buffer.len()).unwrap())
            .unwrap();
        let stream_info = SoundStreamInfo {
            wrapping: SoundStreamWrapping::Unwrapped,
            stream_format: swf::SoundFormat {
                compression: swf::AudioCompression::Uncompressed,
                sample_rate,
                is_stereo: false,
                is_16_bit: true,
            },
            num_samples_per_block: 0,
            latency_seek: 0,
            extra_data: None,
        };
        let mut mixer = AudioMixer::new(2, u32::from(sample_rate));
        let handle = mixer
            .start_substream_at_position(substream.clone(), &stream_info, 100.0)
            .unwrap();
        let position = mixer.get_sound_position(handle).unwrap();
        assert!((100.0..=101.0).contains(&position), "position={position}");
        assert!(
            mixer
                .start_substream_at_position(substream, &stream_info, 2000.0)
                .is_err()
        );
    }
}

#[derive(Clone, Collect)]
#[collect(no_drop)]
pub struct SoundInstance<'gc> {
    /// The handle to the sound instance in the audio backend.
    #[collect(require_static)]
    instance: SoundInstanceHandle,

    /// The handle to the sound definition in the audio backend.
    /// This will be `None` for stream sounds.
    #[collect(require_static)]
    sound: Option<SoundHandle>,

    /// Original event-sound settings, absent for timeline/substream sounds.
    #[collect(require_static)]
    sound_info: Option<swf::SoundInfo>,

    /// The display object that this sound is playing in, if any.
    /// Used for volume mixing and `Sound.stop()`.
    display_object: Option<DisplayObject<'gc>>,

    /// The local sound transform of this sound.
    ///
    /// AVM2 sounds only have a local sound transform. In AVM1, sound instances
    /// have a local transform if they have loaded a sound with `loadSound()`,
    /// otherwise they get the sound transform of the display object
    /// they're associated with.
    #[collect(require_static)]
    transform: display_object::SoundTransform,

    /// The AVM1 `Sound` object associated with this sound, if any.
    avm1_object: Option<Avm1Object<'gc>>,

    /// The AVM2 `SoundChannel` object associated with this sound, if any.
    avm2_object: Option<SoundChannelObject<'gc>>,

    /// The AVM2 `Sound` object that owns this event-sound definition, if any.
    avm2_sound_object: Option<SoundObject<'gc>>,

    stream_start_frame: Option<u16>,
    /// Tag cursor at the first SoundStreamBlock frame, relative to clip tags.
    stream_start_tag_position: Option<u64>,
}

/// A sound transform for a playing sound, for use by audio backends.
/// This differs from `display_object::SoundTransform` by being
/// already converted to `f32` and having `volume` baked in.
#[derive(Debug, PartialEq, Clone)]
pub struct SoundTransform {
    pub left_to_left: f32,
    pub left_to_right: f32,
    pub right_to_left: f32,
    pub right_to_right: f32,
}

impl From<display_object::SoundTransform> for SoundTransform {
    /// Converts from a `display_object::SoundTransform` to a `backend::audio::SoundTransform`.
    fn from(other: display_object::SoundTransform) -> Self {
        const SCALE: f32 = display_object::SoundTransform::MAX_VOLUME.pow(2) as f32;

        // The volume multiplication wraps around at `u32::MAX`.
        Self {
            left_to_left: other.left_to_left.wrapping_mul(other.volume) as f32 / SCALE,
            left_to_right: other.left_to_right.wrapping_mul(other.volume) as f32 / SCALE,
            right_to_left: other.right_to_left.wrapping_mul(other.volume) as f32 / SCALE,
            right_to_right: other.right_to_right.wrapping_mul(other.volume) as f32 / SCALE,
        }
    }
}

impl Default for SoundTransform {
    fn default() -> Self {
        Self {
            left_to_left: 1.0,
            left_to_right: 0.0,
            right_to_left: 0.0,
            right_to_right: 1.0,
        }
    }
}
