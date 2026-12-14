// SPDX-License-Identifier: GPL-2.0

//! libevdi, the userspace half of the evdi virtual display driver.

#![allow(non_camel_case_types, dead_code)]

use std::ffi::{c_char, c_int, c_uint, c_void};

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct evdi_rect {
    pub x1: c_int,
    pub y1: c_int,
    pub x2: c_int,
    pub y2: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct evdi_mode {
    pub width: c_int,
    pub height: c_int,
    pub refresh_rate: c_int,
    pub bits_per_pixel: c_int,
    pub pixel_format: c_uint,
}

#[repr(C)]
pub struct evdi_buffer {
    pub id: c_int,
    pub buffer: *mut c_void,
    pub width: c_int,
    pub height: c_int,
    pub stride: c_int,
    pub rects: *mut evdi_rect,
    pub rect_count: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct evdi_cursor_set {
    pub hot_x: i32,
    pub hot_y: i32,
    pub width: u32,
    pub height: u32,
    pub enabled: u8,
    pub buffer_length: u32,
    pub buffer: *mut u32,
    pub pixel_format: u32,
    pub stride: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct evdi_cursor_move {
    pub x: i32,
    pub y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct evdi_ddcci_data {
    pub address: u16,
    pub flags: u16,
    pub buffer_length: u32,
    pub buffer: *mut u8,
}

#[repr(C)]
pub struct evdi_event_context {
    pub dpms_handler: Option<extern "C" fn(c_int, *mut c_void)>,
    pub mode_changed_handler: Option<extern "C" fn(evdi_mode, *mut c_void)>,
    pub update_ready_handler: Option<extern "C" fn(c_int, *mut c_void)>,
    pub crtc_state_handler: Option<extern "C" fn(c_int, *mut c_void)>,
    pub cursor_set_handler: Option<extern "C" fn(evdi_cursor_set, *mut c_void)>,
    pub cursor_move_handler: Option<extern "C" fn(evdi_cursor_move, *mut c_void)>,
    pub ddcci_data_handler: Option<extern "C" fn(evdi_ddcci_data, *mut c_void)>,
    pub user_data: *mut c_void,
}

#[repr(C)]
pub struct evdi_logging {
    pub function: Option<unsafe extern "C" fn(*mut c_void, *const c_char, ...)>,
    pub user_data: *mut c_void,
}

pub type evdi_handle = *mut c_void;

#[link(name = "evdi")]
extern "C" {
    pub fn evdi_open_attached_to_fixed(sysfs_parent_device: *const c_char, length: usize) -> evdi_handle;
    pub fn evdi_close(handle: evdi_handle);
    pub fn evdi_connect2(
        handle: evdi_handle,
        edid: *const u8,
        edid_length: c_uint,
        pixel_area_limit: u32,
        pixel_per_second_limit: u32,
    );
    pub fn evdi_disconnect(handle: evdi_handle);
    pub fn evdi_enable_cursor_events(handle: evdi_handle, enable: bool);
    pub fn evdi_grab_pixels(handle: evdi_handle, rects: *mut evdi_rect, num_rects: *mut c_int);
    pub fn evdi_register_buffer(handle: evdi_handle, buffer: evdi_buffer);
    pub fn evdi_unregister_buffer(handle: evdi_handle, buffer_id: c_int);
    pub fn evdi_request_update(handle: evdi_handle, buffer_id: c_int) -> bool;
    pub fn evdi_handle_events(handle: evdi_handle, ctx: *mut evdi_event_context);
    pub fn evdi_get_event_ready(handle: evdi_handle) -> c_int;
    pub fn evdi_set_logging(logging: evdi_logging);
}

/// Most damage rectangles one grab reports.
pub const MAX_DIRTS: usize = 16;

/// `DRM_MODE_DPMS_ON`.
pub const DPMS_ON: c_int = 0;
