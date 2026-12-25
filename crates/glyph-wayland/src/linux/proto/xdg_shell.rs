//! XDG shell, activation, and server-side decoration protocol tables
//! (`xdg-shell`, `xdg-activation-v1`, `xdg-decoration-unstable-v1`).

pub mod xdg_wm_base {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "xdg_wm_base",
        version: 7,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "create_positioner",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("xdg_positioner")],
            },
            Msg {
                name: "get_xdg_surface",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("xdg_surface"), ArgType::Object("wl_surface")],
            },
            Msg {
                name: "pong",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
        events: &[Msg {
            name: "ping",
            since: 1,
            destructor: false,
            args: &[ArgType::Uint],
        }],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_CREATE_POSITIONER: u16 = 1;
    pub const REQ_GET_XDG_SURFACE: u16 = 2;
    pub const REQ_PONG: u16 = 3;
    pub const EVT_PING: u16 = 0;
    pub const ERROR_ROLE: u32 = 0;
    pub const ERROR_DEFUNCT_SURFACES: u32 = 1;
    pub const ERROR_NOT_THE_TOPMOST_POPUP: u32 = 2;
    pub const ERROR_INVALID_POPUP_PARENT: u32 = 3;
    pub const ERROR_INVALID_SURFACE_STATE: u32 = 4;
    pub const ERROR_INVALID_POSITIONER: u32 = 5;
    pub const ERROR_UNRESPONSIVE: u32 = 6;
}
pub mod xdg_positioner {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "xdg_positioner",
        version: 7,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "set_size",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "set_anchor_rect",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int, ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "set_anchor",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "set_gravity",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "set_constraint_adjustment",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "set_offset",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "set_reactive",
                since: 3,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "set_parent_size",
                since: 3,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "set_parent_configure",
                since: 3,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_SET_SIZE: u16 = 1;
    pub const REQ_SET_ANCHOR_RECT: u16 = 2;
    pub const REQ_SET_ANCHOR: u16 = 3;
    pub const REQ_SET_GRAVITY: u16 = 4;
    pub const REQ_SET_CONSTRAINT_ADJUSTMENT: u16 = 5;
    pub const REQ_SET_OFFSET: u16 = 6;
    pub const REQ_SET_REACTIVE: u16 = 7;
    pub const REQ_SET_PARENT_SIZE: u16 = 8;
    pub const REQ_SET_PARENT_CONFIGURE: u16 = 9;
    pub const ERROR_INVALID_INPUT: u32 = 0;
    pub const ANCHOR_NONE: u32 = 0;
    pub const ANCHOR_TOP: u32 = 1;
    pub const ANCHOR_BOTTOM: u32 = 2;
    pub const ANCHOR_LEFT: u32 = 3;
    pub const ANCHOR_RIGHT: u32 = 4;
    pub const ANCHOR_TOP_LEFT: u32 = 5;
    pub const ANCHOR_BOTTOM_LEFT: u32 = 6;
    pub const ANCHOR_TOP_RIGHT: u32 = 7;
    pub const ANCHOR_BOTTOM_RIGHT: u32 = 8;
    pub const GRAVITY_NONE: u32 = 0;
    pub const GRAVITY_TOP: u32 = 1;
    pub const GRAVITY_BOTTOM: u32 = 2;
    pub const GRAVITY_LEFT: u32 = 3;
    pub const GRAVITY_RIGHT: u32 = 4;
    pub const GRAVITY_TOP_LEFT: u32 = 5;
    pub const GRAVITY_BOTTOM_LEFT: u32 = 6;
    pub const GRAVITY_TOP_RIGHT: u32 = 7;
    pub const GRAVITY_BOTTOM_RIGHT: u32 = 8;
    pub const CONSTRAINT_ADJUSTMENT_NONE: u32 = 0;
    pub const CONSTRAINT_ADJUSTMENT_SLIDE_X: u32 = 1;
    pub const CONSTRAINT_ADJUSTMENT_SLIDE_Y: u32 = 2;
    pub const CONSTRAINT_ADJUSTMENT_FLIP_X: u32 = 4;
    pub const CONSTRAINT_ADJUSTMENT_FLIP_Y: u32 = 8;
    pub const CONSTRAINT_ADJUSTMENT_RESIZE_X: u32 = 16;
    pub const CONSTRAINT_ADJUSTMENT_RESIZE_Y: u32 = 32;
}
pub mod xdg_surface {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "xdg_surface",
        version: 7,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "get_toplevel",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("xdg_toplevel")],
            },
            Msg {
                name: "get_popup",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("xdg_popup"),
                    ArgType::ObjectOpt("xdg_surface"),
                    ArgType::Object("xdg_positioner"),
                ],
            },
            Msg {
                name: "set_window_geometry",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int, ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "ack_configure",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
        events: &[Msg {
            name: "configure",
            since: 1,
            destructor: false,
            args: &[ArgType::Uint],
        }],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_GET_TOPLEVEL: u16 = 1;
    pub const REQ_GET_POPUP: u16 = 2;
    pub const REQ_SET_WINDOW_GEOMETRY: u16 = 3;
    pub const REQ_ACK_CONFIGURE: u16 = 4;
    pub const EVT_CONFIGURE: u16 = 0;
    pub const ERROR_NOT_CONSTRUCTED: u32 = 1;
    pub const ERROR_ALREADY_CONSTRUCTED: u32 = 2;
    pub const ERROR_UNCONFIGURED_BUFFER: u32 = 3;
    pub const ERROR_INVALID_SERIAL: u32 = 4;
    pub const ERROR_INVALID_SIZE: u32 = 5;
    pub const ERROR_DEFUNCT_ROLE_OBJECT: u32 = 6;
}
pub mod xdg_toplevel {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "xdg_toplevel",
        version: 7,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "set_parent",
                since: 1,
                destructor: false,
                args: &[ArgType::ObjectOpt("xdg_toplevel")],
            },
            Msg {
                name: "set_title",
                since: 1,
                destructor: false,
                args: &[ArgType::Str],
            },
            Msg {
                name: "set_app_id",
                since: 1,
                destructor: false,
                args: &[ArgType::Str],
            },
            Msg {
                name: "show_window_menu",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Object("wl_seat"),
                    ArgType::Uint,
                    ArgType::Int,
                    ArgType::Int,
                ],
            },
            Msg {
                name: "move",
                since: 1,
                destructor: false,
                args: &[ArgType::Object("wl_seat"), ArgType::Uint],
            },
            Msg {
                name: "resize",
                since: 1,
                destructor: false,
                args: &[ArgType::Object("wl_seat"), ArgType::Uint, ArgType::Uint],
            },
            Msg {
                name: "set_max_size",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "set_min_size",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "set_maximized",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "unset_maximized",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "set_fullscreen",
                since: 1,
                destructor: false,
                args: &[ArgType::ObjectOpt("wl_output")],
            },
            Msg {
                name: "unset_fullscreen",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "set_minimized",
                since: 1,
                destructor: false,
                args: &[],
            },
        ],
        events: &[
            Msg {
                name: "configure",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int, ArgType::Array],
            },
            Msg {
                name: "close",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "configure_bounds",
                since: 4,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "wm_capabilities",
                since: 5,
                destructor: false,
                args: &[ArgType::Array],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_SET_PARENT: u16 = 1;
    pub const REQ_SET_TITLE: u16 = 2;
    pub const REQ_SET_APP_ID: u16 = 3;
    pub const REQ_SHOW_WINDOW_MENU: u16 = 4;
    pub const REQ_MOVE: u16 = 5;
    pub const REQ_RESIZE: u16 = 6;
    pub const REQ_SET_MAX_SIZE: u16 = 7;
    pub const REQ_SET_MIN_SIZE: u16 = 8;
    pub const REQ_SET_MAXIMIZED: u16 = 9;
    pub const REQ_UNSET_MAXIMIZED: u16 = 10;
    pub const REQ_SET_FULLSCREEN: u16 = 11;
    pub const REQ_UNSET_FULLSCREEN: u16 = 12;
    pub const REQ_SET_MINIMIZED: u16 = 13;
    pub const EVT_CONFIGURE: u16 = 0;
    pub const EVT_CLOSE: u16 = 1;
    pub const EVT_CONFIGURE_BOUNDS: u16 = 2;
    pub const EVT_WM_CAPABILITIES: u16 = 3;
    pub const ERROR_INVALID_RESIZE_EDGE: u32 = 0;
    pub const ERROR_INVALID_PARENT: u32 = 1;
    pub const ERROR_INVALID_SIZE: u32 = 2;
    pub const RESIZE_EDGE_NONE: u32 = 0;
    pub const RESIZE_EDGE_TOP: u32 = 1;
    pub const RESIZE_EDGE_BOTTOM: u32 = 2;
    pub const RESIZE_EDGE_LEFT: u32 = 4;
    pub const RESIZE_EDGE_TOP_LEFT: u32 = 5;
    pub const RESIZE_EDGE_BOTTOM_LEFT: u32 = 6;
    pub const RESIZE_EDGE_RIGHT: u32 = 8;
    pub const RESIZE_EDGE_TOP_RIGHT: u32 = 9;
    pub const RESIZE_EDGE_BOTTOM_RIGHT: u32 = 10;
    pub const STATE_MAXIMIZED: u32 = 1;
    pub const STATE_FULLSCREEN: u32 = 2;
    pub const STATE_RESIZING: u32 = 3;
    pub const STATE_ACTIVATED: u32 = 4;
    pub const STATE_TILED_LEFT: u32 = 5;
    pub const STATE_TILED_RIGHT: u32 = 6;
    pub const STATE_TILED_TOP: u32 = 7;
    pub const STATE_TILED_BOTTOM: u32 = 8;
    pub const STATE_SUSPENDED: u32 = 9;
    pub const STATE_CONSTRAINED_LEFT: u32 = 10;
    pub const STATE_CONSTRAINED_RIGHT: u32 = 11;
    pub const STATE_CONSTRAINED_TOP: u32 = 12;
    pub const STATE_CONSTRAINED_BOTTOM: u32 = 13;
    pub const WM_CAPABILITIES_WINDOW_MENU: u32 = 1;
    pub const WM_CAPABILITIES_MAXIMIZE: u32 = 2;
    pub const WM_CAPABILITIES_FULLSCREEN: u32 = 3;
    pub const WM_CAPABILITIES_MINIMIZE: u32 = 4;
}
pub mod xdg_popup {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "xdg_popup",
        version: 7,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "grab",
                since: 1,
                destructor: false,
                args: &[ArgType::Object("wl_seat"), ArgType::Uint],
            },
            Msg {
                name: "reposition",
                since: 3,
                destructor: false,
                args: &[ArgType::Object("xdg_positioner"), ArgType::Uint],
            },
        ],
        events: &[
            Msg {
                name: "configure",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int, ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "popup_done",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "repositioned",
                since: 3,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_GRAB: u16 = 1;
    pub const REQ_REPOSITION: u16 = 2;
    pub const EVT_CONFIGURE: u16 = 0;
    pub const EVT_POPUP_DONE: u16 = 1;
    pub const EVT_REPOSITIONED: u16 = 2;
    pub const ERROR_INVALID_GRAB: u32 = 0;
}
pub mod xdg_activation_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "xdg_activation_v1",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "get_activation_token",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("xdg_activation_token_v1")],
            },
            Msg {
                name: "activate",
                since: 1,
                destructor: false,
                args: &[ArgType::Str, ArgType::Object("wl_surface")],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_GET_ACTIVATION_TOKEN: u16 = 1;
    pub const REQ_ACTIVATE: u16 = 2;
}
pub mod xdg_activation_token_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "xdg_activation_token_v1",
        version: 1,
        requests: &[
            Msg {
                name: "set_serial",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Object("wl_seat")],
            },
            Msg {
                name: "set_app_id",
                since: 1,
                destructor: false,
                args: &[ArgType::Str],
            },
            Msg {
                name: "set_surface",
                since: 1,
                destructor: false,
                args: &[ArgType::Object("wl_surface")],
            },
            Msg {
                name: "commit",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
        ],
        events: &[Msg {
            name: "done",
            since: 1,
            destructor: false,
            args: &[ArgType::Str],
        }],
    };
    pub const REQ_SET_SERIAL: u16 = 0;
    pub const REQ_SET_APP_ID: u16 = 1;
    pub const REQ_SET_SURFACE: u16 = 2;
    pub const REQ_COMMIT: u16 = 3;
    pub const REQ_DESTROY: u16 = 4;
    pub const EVT_DONE: u16 = 0;
    pub const ERROR_ALREADY_USED: u32 = 0;
}
pub mod zxdg_decoration_manager_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zxdg_decoration_manager_v1",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "get_toplevel_decoration",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("zxdg_toplevel_decoration_v1"),
                    ArgType::Object("xdg_toplevel"),
                ],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_GET_TOPLEVEL_DECORATION: u16 = 1;
}
pub mod zxdg_toplevel_decoration_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zxdg_toplevel_decoration_v1",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "set_mode",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "unset_mode",
                since: 1,
                destructor: false,
                args: &[],
            },
        ],
        events: &[Msg {
            name: "configure",
            since: 1,
            destructor: false,
            args: &[ArgType::Uint],
        }],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_SET_MODE: u16 = 1;
    pub const REQ_UNSET_MODE: u16 = 2;
    pub const EVT_CONFIGURE: u16 = 0;
    pub const ERROR_UNCONFIGURED_BUFFER: u32 = 0;
    pub const ERROR_ALREADY_CONSTRUCTED: u32 = 1;
    pub const ERROR_ORPHANED: u32 = 2;
    pub const ERROR_INVALID_MODE: u32 = 3;
    pub const MODE_CLIENT_SIDE: u32 = 1;
    pub const MODE_SERVER_SIDE: u32 = 2;
}
