//! Compile-time guard on the promises the public API makes.
//!
//! Every auto trait and derive asserted here is a semver commitment:
//! losing one breaks downstream code, so losing one must fail this
//! build. Add a line when a new public type lands.

use oxideav_opus::{
    Application, Bandwidth, ChannelMapping, ChannelMappingTable, DecodedAudio, DecodedAudioF32,
    DemixingMatrix, Error, FecDecodeStatus, FecRecovered, FrameCountCode, FrameDecodeStatus,
    FrameOutcome, Mode, MultistreamAudio, MultistreamAudioF32, MultistreamDecoder, OperatingMode,
    OpusDecoder, OpusEncoder, OpusFrameRouting, OpusHead, OpusHeadError, OpusPacket, OpusTocByte,
    PreSkip, SelfDelimitedParse, SilkBandwidth, StreamPacket,
};
// Reachable through the public `opus_head` module (not re-exported at
// the crate root).
use oxideav_opus::opus_head::{OpusTags, OpusTagsError, SpeakerPosition};
#[cfg(feature = "registry")]
use oxideav_opus::{OpusDecoderOptions, OpusEncoderOptions, OpusStreamDecoder, OpusStreamEncoder};

const fn send_sync<T: Send + Sync>() {}
const fn unpin<T: Unpin>() {}
const fn unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
const fn copy<T: Copy>() {}
const fn clone<T: Clone>() {}
const fn eq<T: Eq>() {}
const fn default<T: Default>() {}
const fn error<T: std::error::Error + Send + Sync + 'static>() {}

macro_rules! all_auto {
    ($($t:ty),* $(,)?) => { $( send_sync::<$t>(); unpin::<$t>(); unwind_safe::<$t>(); )* };
}

const _: () = {
    // Every public type is Send + Sync + Unpin + UnwindSafe.
    all_auto!(
        Application,
        Bandwidth,
        ChannelMapping,
        ChannelMappingTable,
        DecodedAudio,
        DecodedAudioF32,
        DemixingMatrix,
        Error,
        FecDecodeStatus,
        FecRecovered,
        FrameCountCode,
        FrameDecodeStatus,
        FrameOutcome,
        Mode,
        MultistreamAudio,
        MultistreamAudioF32,
        MultistreamDecoder,
        OpusDecoder,
        OpusEncoder,
        OpusFrameRouting,
        OpusHead,
        OpusHeadError,
        OpusTags,
        OpusTagsError,
        OpusPacket<'static>,
        OpusTocByte,
        OperatingMode,
        PreSkip,
        SelfDelimitedParse<'static>,
        SilkBandwidth,
        SpeakerPosition,
        StreamPacket<'static>,
    );

    // Errors are real `std::error::Error`s that cross threads.
    error::<Error>();
    error::<OpusHeadError>();
    error::<OpusTagsError>();
    eq::<OpusTagsError>();
    eq::<OpusTags>();
    clone::<OpusTags>();
    eq::<Error>();
    eq::<OpusHeadError>();

    // Small value types that stay `Copy + Eq`.
    copy::<Application>();
    copy::<Bandwidth>();
    copy::<ChannelMapping>();
    copy::<FrameCountCode>();
    copy::<Mode>();
    copy::<OperatingMode>();
    copy::<SilkBandwidth>();
    copy::<OpusTocByte>();
    copy::<OpusFrameRouting>();
    copy::<FecDecodeStatus>();
    copy::<FrameDecodeStatus>();
    copy::<FrameOutcome>();
    copy::<PreSkip>();
    copy::<StreamPacket<'static>>();
    copy::<SpeakerPosition>();
    eq::<SpeakerPosition>();
    eq::<OpusTocByte>();
    eq::<OpusFrameRouting>();
    eq::<OpusHead>();
    eq::<ChannelMappingTable>();
    eq::<DemixingMatrix>();
    clone::<DemixingMatrix>();
    eq::<OpusPacket<'static>>();

    // Owning types that are `Clone`.
    clone::<OpusDecoder>();
    clone::<OpusEncoder>();
    clone::<DecodedAudio>();
    clone::<DecodedAudioF32>();
    clone::<FecRecovered>();
    clone::<MultistreamAudio>();
    clone::<MultistreamAudioF32>();
    clone::<OpusHead>();

    // `Default` constructors.
    default::<OpusDecoder>();
    default::<Application>();
};

// The framework integration, behind the default-on `registry` feature.
#[cfg(feature = "registry")]
const _: () = {
    all_auto!(
        OpusDecoderOptions,
        OpusEncoderOptions,
        OpusStreamDecoder,
        OpusStreamEncoder
    );
    clone::<OpusDecoderOptions>();
    default::<OpusDecoderOptions>();
    clone::<OpusEncoderOptions>();
    default::<OpusEncoderOptions>();
};
