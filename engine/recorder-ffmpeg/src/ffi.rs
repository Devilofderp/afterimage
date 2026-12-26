use std::ffi::{c_char, c_void};

#[repr(C)]
pub struct FfHwDevice {
    _private: [u8; 0],
}

#[repr(C)]
pub struct FfEncoder {
    _private: [u8; 0],
}

#[repr(C)]
pub struct FfHwFrame {
    _private: [u8; 0],
}

#[repr(C)]
pub struct FfPacket {
    _private: [u8; 0],
}

#[repr(C)]
pub struct FfMuxer {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub enum FfRateControlMode {
    Cqp = 0,
    CqVbr = 1,
    Vbr = 2,
    Cbr = 3,
}

#[repr(C)]
pub struct FfEncoderConfig {
    pub encoder_name: *const c_char,
    pub preset_name: *const c_char,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub gop_size: u32,
    pub rc_mode: FfRateControlMode,
    pub qp_or_cq: u32,
    pub target_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FfPacketMeta {
    pub pts: i64,
    pub dts: i64,
    pub duration: i64,
    pub is_keyframe: i32,
    pub size_bytes: i32,
}

pub type FfPacketCallback = unsafe extern "C" fn(
    owned_pkt: *mut FfPacket,
    meta: *const FfPacketMeta,
    user_data: *mut c_void,
);

extern "C" {
    pub fn ff_bridge_init_logging();

    pub fn ff_hw_device_create_from_d3d11(
        d3d11_device: *mut c_void,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut FfHwDevice;
    pub fn ff_hw_device_destroy(dev: *mut FfHwDevice);

    pub fn ff_hw_device_lock(dev: *mut FfHwDevice);
    pub fn ff_hw_device_unlock(dev: *mut FfHwDevice);

    pub fn ff_probe_encoder(
        dev: *mut FfHwDevice,
        encoder_name: *const c_char,
        width: u32,
        height: u32,
        fps: u32,
        out_zero_copy_d3d11: *mut i32,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> i32;

    pub fn ff_encoder_open(
        dev: *mut FfHwDevice,
        cfg: *const FfEncoderConfig,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut FfEncoder;
    pub fn ff_encoder_destroy(enc: *mut FfEncoder);

    pub fn ff_encoder_acquire_frame(
        enc: *mut FfEncoder,
        out_d3d11_texture2d: *mut *mut c_void,
        out_array_index: *mut u32,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut FfHwFrame;
    pub fn ff_hw_frame_discard(frame: *mut FfHwFrame);

    pub fn ff_encoder_encode_frame(
        enc: *mut FfEncoder,
        frame: *mut FfHwFrame,
        pts: i64,
        force_keyframe: i32,
        callback: FfPacketCallback,
        user_data: *mut c_void,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> i32;

    pub fn ff_encoder_flush(
        enc: *mut FfEncoder,
        callback: FfPacketCallback,
        user_data: *mut c_void,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> i32;

    pub fn ff_packet_free(pkt: *mut FfPacket);

    pub fn ff_muxer_open(
        output_path_utf8: *const c_char,
        format_name: *const c_char,
        enc: *const FfEncoder,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut FfMuxer;

    pub fn ff_muxer_write_video_packet(
        muxer: *mut FfMuxer,
        pkt: *const FfPacket,
        pts_offset: i64,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> i32;

    pub fn ff_muxer_close(
        muxer: *mut FfMuxer,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> i32;
}
