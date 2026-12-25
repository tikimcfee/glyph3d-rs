//! Surface scaling, viewporter, cursor shape, Linux DMA-BUF, and DRM syncobj
//! explicit-synchronization protocol tables.

pub mod wp_viewporter {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wp_viewporter",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "get_viewport",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wp_viewport"), ArgType::Object("wl_surface")],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_GET_VIEWPORT: u16 = 1;
    pub const ERROR_VIEWPORT_EXISTS: u32 = 0;
}
pub mod wp_viewport {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wp_viewport",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "set_source",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Fixed,
                    ArgType::Fixed,
                    ArgType::Fixed,
                    ArgType::Fixed,
                ],
            },
            Msg {
                name: "set_destination",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_SET_SOURCE: u16 = 1;
    pub const REQ_SET_DESTINATION: u16 = 2;
    pub const ERROR_BAD_VALUE: u32 = 0;
    pub const ERROR_BAD_SIZE: u32 = 1;
    pub const ERROR_OUT_OF_BUFFER: u32 = 2;
    pub const ERROR_NO_SURFACE: u32 = 3;
}
pub mod zwp_linux_dmabuf_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_linux_dmabuf_v1",
        version: 4,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "create_params",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("zwp_linux_buffer_params_v1")],
            },
            Msg {
                name: "get_default_feedback",
                since: 4,
                destructor: false,
                args: &[ArgType::NewId("zwp_linux_dmabuf_feedback_v1")],
            },
            Msg {
                name: "get_surface_feedback",
                since: 4,
                destructor: false,
                args: &[
                    ArgType::NewId("zwp_linux_dmabuf_feedback_v1"),
                    ArgType::Object("wl_surface"),
                ],
            },
        ],
        events: &[
            Msg {
                name: "format",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "modifier",
                since: 3,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint, ArgType::Uint],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_CREATE_PARAMS: u16 = 1;
    pub const REQ_GET_DEFAULT_FEEDBACK: u16 = 2;
    pub const REQ_GET_SURFACE_FEEDBACK: u16 = 3;
    pub const EVT_FORMAT: u16 = 0;
    pub const EVT_MODIFIER: u16 = 1;
}
pub mod zwp_linux_buffer_params_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_linux_buffer_params_v1",
        version: 4,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "add",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Fd,
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Uint,
                ],
            },
            Msg {
                name: "create",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int, ArgType::Uint, ArgType::Uint],
            },
            Msg {
                name: "create_immed",
                since: 2,
                destructor: false,
                args: &[
                    ArgType::NewId("wl_buffer"),
                    ArgType::Int,
                    ArgType::Int,
                    ArgType::Uint,
                    ArgType::Uint,
                ],
            },
        ],
        events: &[
            Msg {
                name: "created",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wl_buffer")],
            },
            Msg {
                name: "failed",
                since: 1,
                destructor: false,
                args: &[],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_ADD: u16 = 1;
    pub const REQ_CREATE: u16 = 2;
    pub const REQ_CREATE_IMMED: u16 = 3;
    pub const EVT_CREATED: u16 = 0;
    pub const EVT_FAILED: u16 = 1;
    pub const ERROR_ALREADY_USED: u32 = 0;
    pub const ERROR_PLANE_IDX: u32 = 1;
    pub const ERROR_PLANE_SET: u32 = 2;
    pub const ERROR_INCOMPLETE: u32 = 3;
    pub const ERROR_INVALID_FORMAT: u32 = 4;
    pub const ERROR_INVALID_DIMENSIONS: u32 = 5;
    pub const ERROR_OUT_OF_BOUNDS: u32 = 6;
    pub const ERROR_INVALID_WL_BUFFER: u32 = 7;
    pub const FLAGS_Y_INVERT: u32 = 1;
    pub const FLAGS_INTERLACED: u32 = 2;
    pub const FLAGS_BOTTOM_FIRST: u32 = 4;
}
pub mod zwp_linux_dmabuf_feedback_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_linux_dmabuf_feedback_v1",
        version: 4,
        requests: &[Msg {
            name: "destroy",
            since: 1,
            destructor: true,
            args: &[],
        }],
        events: &[
            Msg {
                name: "done",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "format_table",
                since: 1,
                destructor: false,
                args: &[ArgType::Fd, ArgType::Uint],
            },
            Msg {
                name: "main_device",
                since: 1,
                destructor: false,
                args: &[ArgType::Array],
            },
            Msg {
                name: "tranche_done",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "tranche_target_device",
                since: 1,
                destructor: false,
                args: &[ArgType::Array],
            },
            Msg {
                name: "tranche_formats",
                since: 1,
                destructor: false,
                args: &[ArgType::Array],
            },
            Msg {
                name: "tranche_flags",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const EVT_DONE: u16 = 0;
    pub const EVT_FORMAT_TABLE: u16 = 1;
    pub const EVT_MAIN_DEVICE: u16 = 2;
    pub const EVT_TRANCHE_DONE: u16 = 3;
    pub const EVT_TRANCHE_TARGET_DEVICE: u16 = 4;
    pub const EVT_TRANCHE_FORMATS: u16 = 5;
    pub const EVT_TRANCHE_FLAGS: u16 = 6;
    pub const TRANCHE_FLAGS_SCANOUT: u32 = 1;
}
pub mod wp_linux_drm_syncobj_manager_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wp_linux_drm_syncobj_manager_v1",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "get_surface",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("wp_linux_drm_syncobj_surface_v1"),
                    ArgType::Object("wl_surface"),
                ],
            },
            Msg {
                name: "import_timeline",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("wp_linux_drm_syncobj_timeline_v1"),
                    ArgType::Fd,
                ],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_GET_SURFACE: u16 = 1;
    pub const REQ_IMPORT_TIMELINE: u16 = 2;
    pub const ERROR_SURFACE_EXISTS: u32 = 0;
    pub const ERROR_INVALID_TIMELINE: u32 = 1;
}
pub mod wp_linux_drm_syncobj_timeline_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wp_linux_drm_syncobj_timeline_v1",
        version: 1,
        requests: &[Msg {
            name: "destroy",
            since: 1,
            destructor: true,
            args: &[],
        }],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
}
pub mod wp_linux_drm_syncobj_surface_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wp_linux_drm_syncobj_surface_v1",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "set_acquire_point",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Object("wp_linux_drm_syncobj_timeline_v1"),
                    ArgType::Uint,
                    ArgType::Uint,
                ],
            },
            Msg {
                name: "set_release_point",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Object("wp_linux_drm_syncobj_timeline_v1"),
                    ArgType::Uint,
                    ArgType::Uint,
                ],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_SET_ACQUIRE_POINT: u16 = 1;
    pub const REQ_SET_RELEASE_POINT: u16 = 2;
    pub const ERROR_NO_SURFACE: u32 = 1;
    pub const ERROR_UNSUPPORTED_BUFFER: u32 = 2;
    pub const ERROR_NO_BUFFER: u32 = 3;
    pub const ERROR_NO_ACQUIRE_POINT: u32 = 4;
    pub const ERROR_NO_RELEASE_POINT: u32 = 5;
    pub const ERROR_CONFLICTING_POINTS: u32 = 6;
}
pub mod wp_cursor_shape_manager_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wp_cursor_shape_manager_v1",
        version: 2,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "get_pointer",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("wp_cursor_shape_device_v1"),
                    ArgType::Object("wl_pointer"),
                ],
            },
            Msg {
                name: "get_tablet_tool_v2",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("wp_cursor_shape_device_v1"),
                    ArgType::Object("zwp_tablet_tool_v2"),
                ],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_GET_POINTER: u16 = 1;
    pub const REQ_GET_TABLET_TOOL_V2: u16 = 2;
}
pub mod wp_cursor_shape_device_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wp_cursor_shape_device_v1",
        version: 2,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "set_shape",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_SET_SHAPE: u16 = 1;
    pub const SHAPE_DEFAULT: u32 = 1;
    pub const SHAPE_CONTEXT_MENU: u32 = 2;
    pub const SHAPE_HELP: u32 = 3;
    pub const SHAPE_POINTER: u32 = 4;
    pub const SHAPE_PROGRESS: u32 = 5;
    pub const SHAPE_WAIT: u32 = 6;
    pub const SHAPE_CELL: u32 = 7;
    pub const SHAPE_CROSSHAIR: u32 = 8;
    pub const SHAPE_TEXT: u32 = 9;
    pub const SHAPE_VERTICAL_TEXT: u32 = 10;
    pub const SHAPE_ALIAS: u32 = 11;
    pub const SHAPE_COPY: u32 = 12;
    pub const SHAPE_MOVE: u32 = 13;
    pub const SHAPE_NO_DROP: u32 = 14;
    pub const SHAPE_NOT_ALLOWED: u32 = 15;
    pub const SHAPE_GRAB: u32 = 16;
    pub const SHAPE_GRABBING: u32 = 17;
    pub const SHAPE_E_RESIZE: u32 = 18;
    pub const SHAPE_N_RESIZE: u32 = 19;
    pub const SHAPE_NE_RESIZE: u32 = 20;
    pub const SHAPE_NW_RESIZE: u32 = 21;
    pub const SHAPE_S_RESIZE: u32 = 22;
    pub const SHAPE_SE_RESIZE: u32 = 23;
    pub const SHAPE_SW_RESIZE: u32 = 24;
    pub const SHAPE_W_RESIZE: u32 = 25;
    pub const SHAPE_EW_RESIZE: u32 = 26;
    pub const SHAPE_NS_RESIZE: u32 = 27;
    pub const SHAPE_NESW_RESIZE: u32 = 28;
    pub const SHAPE_NWSE_RESIZE: u32 = 29;
    pub const SHAPE_COL_RESIZE: u32 = 30;
    pub const SHAPE_ROW_RESIZE: u32 = 31;
    pub const SHAPE_ALL_SCROLL: u32 = 32;
    pub const SHAPE_ZOOM_IN: u32 = 33;
    pub const SHAPE_ZOOM_OUT: u32 = 34;
    pub const SHAPE_DND_ASK: u32 = 35;
    pub const SHAPE_ALL_RESIZE: u32 = 36;
    pub const ERROR_INVALID_SHAPE: u32 = 1;
}
pub mod wp_fractional_scale_manager_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wp_fractional_scale_manager_v1",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "get_fractional_scale",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("wp_fractional_scale_v1"),
                    ArgType::Object("wl_surface"),
                ],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_GET_FRACTIONAL_SCALE: u16 = 1;
    pub const ERROR_FRACTIONAL_SCALE_EXISTS: u32 = 0;
}
pub mod wp_fractional_scale_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wp_fractional_scale_v1",
        version: 1,
        requests: &[Msg {
            name: "destroy",
            since: 1,
            destructor: true,
            args: &[],
        }],
        events: &[Msg {
            name: "preferred_scale",
            since: 1,
            destructor: false,
            args: &[ArgType::Uint],
        }],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const EVT_PREFERRED_SCALE: u16 = 0;
}
