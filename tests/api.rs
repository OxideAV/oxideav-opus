//! Compile-time guard on the promises the public API makes.
//!
//! Every auto trait and derive asserted here is a semver commitment:
//! losing one breaks downstream code, so losing one must fail this
//! build. Add a line when a new public type lands.

use oxideav_opus::{
    Application, Bandwidth, ChannelMapping, ChannelMappingTable, DecodedAudio, Error,
    FecDecodeStatus, FecRecovered, FrameCountCode, FrameDecodeStatus, FrameOutcome, Mode,
    MultistreamAudio, MultistreamDecoder, OperatingMode, OpusDecoder, OpusEncoder,
    OpusEncoderOptions, OpusFrameRouting, OpusHead, OpusHeadError, OpusPacket, OpusStreamDecoder,
    OpusStreamEncoder, OpusTocByte, PreSkip, SelfDelimitedParse, SilkBandwidth, StreamPacket,
};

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
        Error,
        FecDecodeStatus,
        FecRecovered,
        FrameCountCode,
        FrameDecodeStatus,
        FrameOutcome,
        Mode,
        MultistreamAudio,
        MultistreamDecoder,
        OpusDecoder,
        OpusEncoder,
        OpusEncoderOptions,
        OpusFrameRouting,
        OpusHead,
        OpusHeadError,
        OpusPacket<'static>,
        OpusStreamDecoder,
        OpusStreamEncoder,
        OpusTocByte,
        OperatingMode,
        PreSkip,
        SelfDelimitedParse<'static>,
        SilkBandwidth,
        StreamPacket<'static>,
    );

    // Errors are real `std::error::Error`s that cross threads.
    error::<Error>();
    error::<OpusHeadError>();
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
    eq::<OpusTocByte>();
    eq::<OpusFrameRouting>();
    eq::<OpusHead>();
    eq::<ChannelMappingTable>();
    eq::<OpusPacket<'static>>();

    // Owning types that are `Clone`.
    clone::<OpusDecoder>();
    clone::<OpusEncoder>();
    clone::<DecodedAudio>();
    clone::<FecRecovered>();
    clone::<MultistreamAudio>();
    clone::<OpusHead>();
    clone::<OpusEncoderOptions>();

    // `Default` constructors.
    default::<OpusDecoder>();
    default::<Application>();
    default::<OpusEncoderOptions>();
};
