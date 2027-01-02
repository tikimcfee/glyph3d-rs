//! Generated from protocol XML by Makepad's `tools/wayland_codegen --server`, vendored with its
//! paths adapted to this crate and partitioned by protocol family under `proto/`.
//! Do not edit table definitions by hand: regenerate upstream and re-vendor.
#![expect(
    dead_code,
    reason = "generated tables cover whole protocols; the compositor uses a subset"
)]

mod gamescope_ext;
mod input_ext;
mod surface_gpu;
mod tablet_v2;
mod wayland_core;
mod wayland_seat;
mod xdg_shell;

pub use gamescope_ext::{
    wp_presentation, wp_presentation_feedback, wp_single_pixel_buffer_manager_v1,
    zwp_confined_pointer_v1, zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
    zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1,
};

pub use input_ext::{
    zwp_pointer_gesture_hold_v1, zwp_pointer_gesture_pinch_v1, zwp_pointer_gesture_swipe_v1,
    zwp_pointer_gestures_v1, zwp_primary_selection_device_manager_v1,
    zwp_primary_selection_device_v1, zwp_primary_selection_offer_v1,
    zwp_primary_selection_source_v1, zwp_text_input_manager_v3, zwp_text_input_v3,
};
pub use surface_gpu::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1, wp_fractional_scale_manager_v1,
    wp_fractional_scale_v1, wp_linux_drm_syncobj_manager_v1, wp_linux_drm_syncobj_surface_v1,
    wp_linux_drm_syncobj_timeline_v1, wp_viewport, wp_viewporter, zwp_linux_buffer_params_v1,
    zwp_linux_dmabuf_feedback_v1, zwp_linux_dmabuf_v1,
};
pub use tablet_v2::{
    zwp_tablet_manager_v2, zwp_tablet_pad_dial_v2, zwp_tablet_pad_group_v2, zwp_tablet_pad_ring_v2,
    zwp_tablet_pad_strip_v2, zwp_tablet_pad_v2, zwp_tablet_seat_v2, zwp_tablet_tool_v2,
    zwp_tablet_v2,
};
pub use wayland_core::{
    wl_buffer, wl_callback, wl_compositor, wl_display, wl_fixes, wl_output, wl_region, wl_registry,
    wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
};
pub use wayland_seat::{
    wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_keyboard, wl_pointer,
    wl_seat, wl_shell, wl_shell_surface, wl_touch,
};
pub use xdg_shell::{
    xdg_activation_token_v1, xdg_activation_v1, xdg_popup, xdg_positioner, xdg_surface,
    xdg_toplevel, xdg_wm_base, zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};

pub static ALL: &[&crate::linux::schema::Interface] = &[
    &wl_display::INTERFACE,
    &wl_registry::INTERFACE,
    &wl_callback::INTERFACE,
    &wl_compositor::INTERFACE,
    &wl_shm_pool::INTERFACE,
    &wl_shm::INTERFACE,
    &wl_buffer::INTERFACE,
    &wl_data_offer::INTERFACE,
    &wl_data_source::INTERFACE,
    &wl_data_device::INTERFACE,
    &wl_data_device_manager::INTERFACE,
    &wl_shell::INTERFACE,
    &wl_shell_surface::INTERFACE,
    &wl_surface::INTERFACE,
    &wl_seat::INTERFACE,
    &wl_pointer::INTERFACE,
    &wl_keyboard::INTERFACE,
    &wl_touch::INTERFACE,
    &wl_output::INTERFACE,
    &wl_region::INTERFACE,
    &wl_subcompositor::INTERFACE,
    &wl_subsurface::INTERFACE,
    &wl_fixes::INTERFACE,
    &xdg_wm_base::INTERFACE,
    &xdg_positioner::INTERFACE,
    &xdg_surface::INTERFACE,
    &xdg_toplevel::INTERFACE,
    &xdg_popup::INTERFACE,
    &wp_viewporter::INTERFACE,
    &wp_viewport::INTERFACE,
    &zwp_linux_dmabuf_v1::INTERFACE,
    &zwp_linux_buffer_params_v1::INTERFACE,
    &zwp_linux_dmabuf_feedback_v1::INTERFACE,
    &wp_linux_drm_syncobj_manager_v1::INTERFACE,
    &wp_linux_drm_syncobj_timeline_v1::INTERFACE,
    &wp_linux_drm_syncobj_surface_v1::INTERFACE,
    &zwp_tablet_manager_v2::INTERFACE,
    &zwp_tablet_seat_v2::INTERFACE,
    &zwp_tablet_tool_v2::INTERFACE,
    &zwp_tablet_v2::INTERFACE,
    &zwp_tablet_pad_ring_v2::INTERFACE,
    &zwp_tablet_pad_strip_v2::INTERFACE,
    &zwp_tablet_pad_group_v2::INTERFACE,
    &zwp_tablet_pad_v2::INTERFACE,
    &zwp_tablet_pad_dial_v2::INTERFACE,
    &wp_cursor_shape_manager_v1::INTERFACE,
    &wp_cursor_shape_device_v1::INTERFACE,
    &wp_fractional_scale_manager_v1::INTERFACE,
    &wp_fractional_scale_v1::INTERFACE,
    &xdg_activation_v1::INTERFACE,
    &xdg_activation_token_v1::INTERFACE,
    &zxdg_decoration_manager_v1::INTERFACE,
    &zxdg_toplevel_decoration_v1::INTERFACE,
    &zwp_text_input_v3::INTERFACE,
    &zwp_text_input_manager_v3::INTERFACE,
    &zwp_pointer_gestures_v1::INTERFACE,
    &zwp_pointer_gesture_swipe_v1::INTERFACE,
    &zwp_pointer_gesture_pinch_v1::INTERFACE,
    &zwp_pointer_gesture_hold_v1::INTERFACE,
    &zwp_primary_selection_device_manager_v1::INTERFACE,
    &zwp_primary_selection_device_v1::INTERFACE,
    &zwp_primary_selection_offer_v1::INTERFACE,
    &zwp_primary_selection_source_v1::INTERFACE,
    &zwp_relative_pointer_manager_v1::INTERFACE,
    &zwp_relative_pointer_v1::INTERFACE,
    &zwp_pointer_constraints_v1::INTERFACE,
    &zwp_locked_pointer_v1::INTERFACE,
    &zwp_confined_pointer_v1::INTERFACE,
    &wp_single_pixel_buffer_manager_v1::INTERFACE,
    &wp_presentation::INTERFACE,
    &wp_presentation_feedback::INTERFACE,
];
