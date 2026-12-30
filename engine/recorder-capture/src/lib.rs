pub mod async_encoder;
pub mod async_muxer;
pub mod d3d11;
pub mod dxgi_dupl;
pub mod keyboard_overlay;
pub mod metrics;
pub mod overlay_render;
pub mod pipeline;
pub mod shared_ring;
pub mod source;
pub mod wgc;

pub use d3d11::{compute_letterbox_rect, enumerate_gpu_adapters, GpuContext, GpuScaler};
pub use dxgi_dupl::{DxgiDuplSession, DxgiGpuFrame};
pub use keyboard_overlay::{
    current_pressed_key_mask, set_synthetic_key_mask_for_test, should_burn_in_overlay,
    should_show_on_screen_overlay, GpuOverlayCompositor, OnScreenKeyboardWindow,
    RawInputKeyTracker, KEY_BIT_A, KEY_BIT_CTRL, KEY_BIT_D, KEY_BIT_E, KEY_BIT_F, KEY_BIT_LMB,
    KEY_BIT_M4, KEY_BIT_M5, KEY_BIT_MMB, KEY_BIT_Q, KEY_BIT_R, KEY_BIT_RMB, KEY_BIT_S,
    KEY_BIT_SCROLL_DOWN, KEY_BIT_SCROLL_UP, KEY_BIT_SHIFT, KEY_BIT_SPACE, KEY_BIT_TAB, KEY_BIT_W,
};
pub use overlay_render::{overlay_canvas_dimensions, OverlayFrameKey, OverlayRenderer};
pub use async_encoder::{AsyncVideoEncoder, ASYNC_ENCODER_QUEUE_CAPACITY};
pub use async_muxer::{
    AsyncMuxerWriter, CompletedSegment, SegmentFinishMeta, SegmentSink, SegmentSinkFactory,
    DEFAULT_MUXER_QUEUE_CAPACITY,
};
pub use shared_ring::{CrossDeviceFrameRing, SampledGpuFrame, CAPTURE_RING_SLOTS};
pub use metrics::{
    GpuSample, MetricsTracker, ProcessMetricsSnapshot, SessionMetricsReport, TickStageBreakdown,
};
pub use pipeline::{
    CapturePipeline, PacketObserver, PipelineSummary, QpcFrameClock, SwitchResult, TickDecision,
};
pub use source::{ActiveSource, CaptureSourceSpec};
pub use wgc::{ensure_winrt_initialized, WgcCaptureOptions, WgcCaptureSession, WgcSessionDiagnostics};
