//! Wayland `tablet-v2` stylus and pad protocol tables.

pub mod zwp_tablet_manager_v2 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_tablet_manager_v2",
        version: 2,
        requests: &[
            Msg {
                name: "get_tablet_seat",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("zwp_tablet_seat_v2"),
                    ArgType::Object("wl_seat"),
                ],
            },
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
        ],
        events: &[],
    };
    pub const REQ_GET_TABLET_SEAT: u16 = 0;
    pub const REQ_DESTROY: u16 = 1;
}
pub mod zwp_tablet_seat_v2 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_tablet_seat_v2",
        version: 2,
        requests: &[Msg {
            name: "destroy",
            since: 1,
            destructor: true,
            args: &[],
        }],
        events: &[
            Msg {
                name: "tablet_added",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("zwp_tablet_v2")],
            },
            Msg {
                name: "tool_added",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("zwp_tablet_tool_v2")],
            },
            Msg {
                name: "pad_added",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("zwp_tablet_pad_v2")],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const EVT_TABLET_ADDED: u16 = 0;
    pub const EVT_TOOL_ADDED: u16 = 1;
    pub const EVT_PAD_ADDED: u16 = 2;
}
pub mod zwp_tablet_tool_v2 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_tablet_tool_v2",
        version: 2,
        requests: &[
            Msg {
                name: "set_cursor",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Uint,
                    ArgType::ObjectOpt("wl_surface"),
                    ArgType::Int,
                    ArgType::Int,
                ],
            },
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
        ],
        events: &[
            Msg {
                name: "type",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "hardware_serial",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint],
            },
            Msg {
                name: "hardware_id_wacom",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint],
            },
            Msg {
                name: "capability",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "done",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "removed",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "proximity_in",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Uint,
                    ArgType::Object("zwp_tablet_v2"),
                    ArgType::Object("wl_surface"),
                ],
            },
            Msg {
                name: "proximity_out",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "down",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "up",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "motion",
                since: 1,
                destructor: false,
                args: &[ArgType::Fixed, ArgType::Fixed],
            },
            Msg {
                name: "pressure",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "distance",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "tilt",
                since: 1,
                destructor: false,
                args: &[ArgType::Fixed, ArgType::Fixed],
            },
            Msg {
                name: "rotation",
                since: 1,
                destructor: false,
                args: &[ArgType::Fixed],
            },
            Msg {
                name: "slider",
                since: 1,
                destructor: false,
                args: &[ArgType::Int],
            },
            Msg {
                name: "wheel",
                since: 1,
                destructor: false,
                args: &[ArgType::Fixed, ArgType::Int],
            },
            Msg {
                name: "button",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint, ArgType::Uint],
            },
            Msg {
                name: "frame",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
    };
    pub const REQ_SET_CURSOR: u16 = 0;
    pub const REQ_DESTROY: u16 = 1;
    pub const EVT_TYPE: u16 = 0;
    pub const EVT_HARDWARE_SERIAL: u16 = 1;
    pub const EVT_HARDWARE_ID_WACOM: u16 = 2;
    pub const EVT_CAPABILITY: u16 = 3;
    pub const EVT_DONE: u16 = 4;
    pub const EVT_REMOVED: u16 = 5;
    pub const EVT_PROXIMITY_IN: u16 = 6;
    pub const EVT_PROXIMITY_OUT: u16 = 7;
    pub const EVT_DOWN: u16 = 8;
    pub const EVT_UP: u16 = 9;
    pub const EVT_MOTION: u16 = 10;
    pub const EVT_PRESSURE: u16 = 11;
    pub const EVT_DISTANCE: u16 = 12;
    pub const EVT_TILT: u16 = 13;
    pub const EVT_ROTATION: u16 = 14;
    pub const EVT_SLIDER: u16 = 15;
    pub const EVT_WHEEL: u16 = 16;
    pub const EVT_BUTTON: u16 = 17;
    pub const EVT_FRAME: u16 = 18;
    pub const TYPE_PEN: u32 = 320;
    pub const TYPE_ERASER: u32 = 321;
    pub const TYPE_BRUSH: u32 = 322;
    pub const TYPE_PENCIL: u32 = 323;
    pub const TYPE_AIRBRUSH: u32 = 324;
    pub const TYPE_FINGER: u32 = 325;
    pub const TYPE_MOUSE: u32 = 326;
    pub const TYPE_LENS: u32 = 327;
    pub const CAPABILITY_TILT: u32 = 1;
    pub const CAPABILITY_PRESSURE: u32 = 2;
    pub const CAPABILITY_DISTANCE: u32 = 3;
    pub const CAPABILITY_ROTATION: u32 = 4;
    pub const CAPABILITY_SLIDER: u32 = 5;
    pub const CAPABILITY_WHEEL: u32 = 6;
    pub const BUTTON_STATE_RELEASED: u32 = 0;
    pub const BUTTON_STATE_PRESSED: u32 = 1;
    pub const ERROR_ROLE: u32 = 0;
}
pub mod zwp_tablet_v2 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_tablet_v2",
        version: 2,
        requests: &[Msg {
            name: "destroy",
            since: 1,
            destructor: true,
            args: &[],
        }],
        events: &[
            Msg {
                name: "name",
                since: 1,
                destructor: false,
                args: &[ArgType::Str],
            },
            Msg {
                name: "id",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint],
            },
            Msg {
                name: "path",
                since: 1,
                destructor: false,
                args: &[ArgType::Str],
            },
            Msg {
                name: "done",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "removed",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "bustype",
                since: 2,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const EVT_NAME: u16 = 0;
    pub const EVT_ID: u16 = 1;
    pub const EVT_PATH: u16 = 2;
    pub const EVT_DONE: u16 = 3;
    pub const EVT_REMOVED: u16 = 4;
    pub const EVT_BUSTYPE: u16 = 5;
    pub const BUSTYPE_USB: u32 = 3;
    pub const BUSTYPE_BLUETOOTH: u32 = 5;
    pub const BUSTYPE_VIRTUAL: u32 = 6;
    pub const BUSTYPE_SERIAL: u32 = 17;
    pub const BUSTYPE_I2C: u32 = 24;
}
pub mod zwp_tablet_pad_ring_v2 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_tablet_pad_ring_v2",
        version: 2,
        requests: &[
            Msg {
                name: "set_feedback",
                since: 1,
                destructor: false,
                args: &[ArgType::Str, ArgType::Uint],
            },
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
        ],
        events: &[
            Msg {
                name: "source",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "angle",
                since: 1,
                destructor: false,
                args: &[ArgType::Fixed],
            },
            Msg {
                name: "stop",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "frame",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
    };
    pub const REQ_SET_FEEDBACK: u16 = 0;
    pub const REQ_DESTROY: u16 = 1;
    pub const EVT_SOURCE: u16 = 0;
    pub const EVT_ANGLE: u16 = 1;
    pub const EVT_STOP: u16 = 2;
    pub const EVT_FRAME: u16 = 3;
    pub const SOURCE_FINGER: u32 = 1;
}
pub mod zwp_tablet_pad_strip_v2 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_tablet_pad_strip_v2",
        version: 2,
        requests: &[
            Msg {
                name: "set_feedback",
                since: 1,
                destructor: false,
                args: &[ArgType::Str, ArgType::Uint],
            },
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
        ],
        events: &[
            Msg {
                name: "source",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "position",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "stop",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "frame",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
    };
    pub const REQ_SET_FEEDBACK: u16 = 0;
    pub const REQ_DESTROY: u16 = 1;
    pub const EVT_SOURCE: u16 = 0;
    pub const EVT_POSITION: u16 = 1;
    pub const EVT_STOP: u16 = 2;
    pub const EVT_FRAME: u16 = 3;
    pub const SOURCE_FINGER: u32 = 1;
}
pub mod zwp_tablet_pad_group_v2 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_tablet_pad_group_v2",
        version: 2,
        requests: &[Msg {
            name: "destroy",
            since: 1,
            destructor: true,
            args: &[],
        }],
        events: &[
            Msg {
                name: "buttons",
                since: 1,
                destructor: false,
                args: &[ArgType::Array],
            },
            Msg {
                name: "ring",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("zwp_tablet_pad_ring_v2")],
            },
            Msg {
                name: "strip",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("zwp_tablet_pad_strip_v2")],
            },
            Msg {
                name: "modes",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "done",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "mode_switch",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint, ArgType::Uint],
            },
            Msg {
                name: "dial",
                since: 2,
                destructor: false,
                args: &[ArgType::NewId("zwp_tablet_pad_dial_v2")],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const EVT_BUTTONS: u16 = 0;
    pub const EVT_RING: u16 = 1;
    pub const EVT_STRIP: u16 = 2;
    pub const EVT_MODES: u16 = 3;
    pub const EVT_DONE: u16 = 4;
    pub const EVT_MODE_SWITCH: u16 = 5;
    pub const EVT_DIAL: u16 = 6;
}
pub mod zwp_tablet_pad_v2 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_tablet_pad_v2",
        version: 2,
        requests: &[
            Msg {
                name: "set_feedback",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Str, ArgType::Uint],
            },
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
        ],
        events: &[
            Msg {
                name: "group",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("zwp_tablet_pad_group_v2")],
            },
            Msg {
                name: "path",
                since: 1,
                destructor: false,
                args: &[ArgType::Str],
            },
            Msg {
                name: "buttons",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "done",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "button",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint, ArgType::Uint],
            },
            Msg {
                name: "enter",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Uint,
                    ArgType::Object("zwp_tablet_v2"),
                    ArgType::Object("wl_surface"),
                ],
            },
            Msg {
                name: "leave",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Object("wl_surface")],
            },
            Msg {
                name: "removed",
                since: 1,
                destructor: false,
                args: &[],
            },
        ],
    };
    pub const REQ_SET_FEEDBACK: u16 = 0;
    pub const REQ_DESTROY: u16 = 1;
    pub const EVT_GROUP: u16 = 0;
    pub const EVT_PATH: u16 = 1;
    pub const EVT_BUTTONS: u16 = 2;
    pub const EVT_DONE: u16 = 3;
    pub const EVT_BUTTON: u16 = 4;
    pub const EVT_ENTER: u16 = 5;
    pub const EVT_LEAVE: u16 = 6;
    pub const EVT_REMOVED: u16 = 7;
    pub const BUTTON_STATE_RELEASED: u32 = 0;
    pub const BUTTON_STATE_PRESSED: u32 = 1;
}
pub mod zwp_tablet_pad_dial_v2 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_tablet_pad_dial_v2",
        version: 2,
        requests: &[
            Msg {
                name: "set_feedback",
                since: 1,
                destructor: false,
                args: &[ArgType::Str, ArgType::Uint],
            },
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
        ],
        events: &[
            Msg {
                name: "delta",
                since: 1,
                destructor: false,
                args: &[ArgType::Int],
            },
            Msg {
                name: "frame",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
    };
    pub const REQ_SET_FEEDBACK: u16 = 0;
    pub const REQ_DESTROY: u16 = 1;
    pub const EVT_DELTA: u16 = 0;
    pub const EVT_FRAME: u16 = 1;
}
