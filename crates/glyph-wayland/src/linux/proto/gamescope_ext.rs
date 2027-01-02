//! Wayland protocol tables for `relative-pointer-unstable-v1`, `pointer-constraints-unstable-v1`,
//! `single-pixel-buffer-v1`, and `presentation-time` (from `wayland-protocols` 1.38 XML).

pub mod zwp_relative_pointer_manager_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_relative_pointer_manager_v1",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "get_relative_pointer",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("zwp_relative_pointer_v1"),
                    ArgType::Object("wl_pointer"),
                ],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_GET_RELATIVE_POINTER: u16 = 1;
}

pub mod zwp_relative_pointer_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_relative_pointer_v1",
        version: 1,
        requests: &[Msg {
            name: "destroy",
            since: 1,
            destructor: true,
            args: &[],
        }],
        events: &[Msg {
            name: "relative_motion",
            since: 1,
            destructor: false,
            args: &[
                ArgType::Uint,
                ArgType::Uint,
                ArgType::Fixed,
                ArgType::Fixed,
                ArgType::Fixed,
                ArgType::Fixed,
            ],
        }],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const EVT_RELATIVE_MOTION: u16 = 0;
}

pub mod zwp_pointer_constraints_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_pointer_constraints_v1",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "lock_pointer",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("zwp_locked_pointer_v1"),
                    ArgType::Object("wl_surface"),
                    ArgType::Object("wl_pointer"),
                    ArgType::ObjectOpt("wl_region"),
                    ArgType::Uint,
                ],
            },
            Msg {
                name: "confine_pointer",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("zwp_confined_pointer_v1"),
                    ArgType::Object("wl_surface"),
                    ArgType::Object("wl_pointer"),
                    ArgType::ObjectOpt("wl_region"),
                    ArgType::Uint,
                ],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_LOCK_POINTER: u16 = 1;
    pub const REQ_CONFINE_POINTER: u16 = 2;
    pub const ERROR_ALREADY_CONSTRAINED: u32 = 1;
    pub const LIFETIME_ONESHOT: u32 = 1;
    pub const LIFETIME_PERSISTENT: u32 = 2;
}

pub mod zwp_locked_pointer_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_locked_pointer_v1",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "set_cursor_position_hint",
                since: 1,
                destructor: false,
                args: &[ArgType::Fixed, ArgType::Fixed],
            },
            Msg {
                name: "set_region",
                since: 1,
                destructor: false,
                args: &[ArgType::ObjectOpt("wl_region")],
            },
        ],
        events: &[
            Msg {
                name: "locked",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "unlocked",
                since: 1,
                destructor: false,
                args: &[],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_SET_CURSOR_POSITION_HINT: u16 = 1;
    pub const REQ_SET_REGION: u16 = 2;
    pub const EVT_LOCKED: u16 = 0;
    pub const EVT_UNLOCKED: u16 = 1;
}

pub mod zwp_confined_pointer_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_confined_pointer_v1",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "set_region",
                since: 1,
                destructor: false,
                args: &[ArgType::ObjectOpt("wl_region")],
            },
        ],
        events: &[
            Msg {
                name: "confined",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "unconfined",
                since: 1,
                destructor: false,
                args: &[],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_SET_REGION: u16 = 1;
    pub const EVT_CONFINED: u16 = 0;
    pub const EVT_UNCONFINED: u16 = 1;
}

pub mod wp_single_pixel_buffer_manager_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wp_single_pixel_buffer_manager_v1",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "create_u32_rgba_buffer",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("wl_buffer"),
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Uint,
                ],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_CREATE_U32_RGBA_BUFFER: u16 = 1;
}

pub mod wp_presentation {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wp_presentation",
        version: 2,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "feedback",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Object("wl_surface"),
                    ArgType::NewId("wp_presentation_feedback"),
                ],
            },
        ],
        events: &[Msg {
            name: "clock_id",
            since: 1,
            destructor: false,
            args: &[ArgType::Uint],
        }],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_FEEDBACK: u16 = 1;
    pub const EVT_CLOCK_ID: u16 = 0;
}

pub mod wp_presentation_feedback {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wp_presentation_feedback",
        version: 2,
        requests: &[],
        events: &[
            Msg {
                name: "sync_output",
                since: 1,
                destructor: false,
                args: &[ArgType::Object("wl_output")],
            },
            Msg {
                name: "presented",
                since: 1,
                destructor: true,
                args: &[
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Uint,
                ],
            },
            Msg {
                name: "discarded",
                since: 1,
                destructor: true,
                args: &[],
            },
        ],
    };
    pub const EVT_SYNC_OUTPUT: u16 = 0;
    pub const EVT_PRESENTED: u16 = 1;
    pub const EVT_DISCARDED: u16 = 2;
}
