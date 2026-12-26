pub mod d3d11;
pub mod metrics;
pub mod pipeline;
pub mod source;
pub mod wgc;

pub use d3d11::{compute_letterbox_rect, GpuContext, GpuScaler};
pub use metrics::{GpuSample, MetricsTracker, ProcessMetricsSnapshot, SessionMetricsReport};
pub use pipeline::{
    CapturePipeline, CompletedSegment, PacketObserver, PipelineSummary, SwitchResult,
};
pub use source::{ActiveSource, CaptureSourceSpec};
pub use wgc::{ensure_winrt_initialized, WgcCaptureOptions, WgcCaptureSession, WgcSessionDiagnostics};
