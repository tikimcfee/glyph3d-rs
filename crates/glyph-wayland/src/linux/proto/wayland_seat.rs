//! Core Wayland seat input (`wl_seat`, pointer, keyboard, touch), clipboard/DnD
//! (`wl_data_*`), and legacy `wl_shell` protocol tables (generated from `wayland.xml`).

pub mod wl_data_offer {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_data_offer",
        version: 3,
        requests: &[
            Msg {
                name: "accept",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::StrOpt],
            },
            Msg {
                name: "receive",
                since: 1,
                destructor: false,
                args: &[ArgType::Str, ArgType::Fd],
            },
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "finish",
                since: 3,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "set_actions",
                since: 3,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint],
            },
        ],
        events: &[
            Msg {
                name: "offer",
                since: 1,
                destructor: false,
                args: &[ArgType::Str],
            },
            Msg {
                name: "source_actions",
                since: 3,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "action",
                since: 3,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
    };
    pub const REQ_ACCEPT: u16 = 0;
    pub const REQ_RECEIVE: u16 = 1;
    pub const REQ_DESTROY: u16 = 2;
    pub const REQ_FINISH: u16 = 3;
    pub const REQ_SET_ACTIONS: u16 = 4;
    pub const EVT_OFFER: u16 = 0;
    pub const EVT_SOURCE_ACTIONS: u16 = 1;
    pub const EVT_ACTION: u16 = 2;
    pub const ERROR_INVALID_FINISH: u32 = 0;
    pub const ERROR_INVALID_ACTION_MASK: u32 = 1;
    pub const ERROR_INVALID_ACTION: u32 = 2;
    pub const ERROR_INVALID_OFFER: u32 = 3;
}
pub mod wl_data_source {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_data_source",
        version: 3,
        requests: &[
            Msg {
                name: "offer",
                since: 1,
                destructor: false,
                args: &[ArgType::Str],
            },
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "set_actions",
                since: 3,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
        events: &[
            Msg {
                name: "target",
                since: 1,
                destructor: false,
                args: &[ArgType::StrOpt],
            },
            Msg {
                name: "send",
                since: 1,
                destructor: false,
                args: &[ArgType::Str, ArgType::Fd],
            },
            Msg {
                name: "cancelled",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "dnd_drop_performed",
                since: 3,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "dnd_finished",
                since: 3,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "action",
                since: 3,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
    };
    pub const REQ_OFFER: u16 = 0;
    pub const REQ_DESTROY: u16 = 1;
    pub const REQ_SET_ACTIONS: u16 = 2;
    pub const EVT_TARGET: u16 = 0;
    pub const EVT_SEND: u16 = 1;
    pub const EVT_CANCELLED: u16 = 2;
    pub const EVT_DND_DROP_PERFORMED: u16 = 3;
    pub const EVT_DND_FINISHED: u16 = 4;
    pub const EVT_ACTION: u16 = 5;
    pub const ERROR_INVALID_ACTION_MASK: u32 = 0;
    pub const ERROR_INVALID_SOURCE: u32 = 1;
}
pub mod wl_data_device {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_data_device",
        version: 3,
        requests: &[
            Msg {
                name: "start_drag",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::ObjectOpt("wl_data_source"),
                    ArgType::Object("wl_surface"),
                    ArgType::ObjectOpt("wl_surface"),
                    ArgType::Uint,
                ],
            },
            Msg {
                name: "set_selection",
                since: 1,
                destructor: false,
                args: &[ArgType::ObjectOpt("wl_data_source"), ArgType::Uint],
            },
            Msg {
                name: "release",
                since: 2,
                destructor: true,
                args: &[],
            },
        ],
        events: &[
            Msg {
                name: "data_offer",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wl_data_offer")],
            },
            Msg {
                name: "enter",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Uint,
                    ArgType::Object("wl_surface"),
                    ArgType::Fixed,
                    ArgType::Fixed,
                    ArgType::ObjectOpt("wl_data_offer"),
                ],
            },
            Msg {
                name: "leave",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "motion",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Fixed, ArgType::Fixed],
            },
            Msg {
                name: "drop",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "selection",
                since: 1,
                destructor: false,
                args: &[ArgType::ObjectOpt("wl_data_offer")],
            },
        ],
    };
    pub const REQ_START_DRAG: u16 = 0;
    pub const REQ_SET_SELECTION: u16 = 1;
    pub const REQ_RELEASE: u16 = 2;
    pub const EVT_DATA_OFFER: u16 = 0;
    pub const EVT_ENTER: u16 = 1;
    pub const EVT_LEAVE: u16 = 2;
    pub const EVT_MOTION: u16 = 3;
    pub const EVT_DROP: u16 = 4;
    pub const EVT_SELECTION: u16 = 5;
    pub const ERROR_ROLE: u32 = 0;
    pub const ERROR_USED_SOURCE: u32 = 1;
}
pub mod wl_data_device_manager {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_data_device_manager",
        version: 3,
        requests: &[
            Msg {
                name: "create_data_source",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wl_data_source")],
            },
            Msg {
                name: "get_data_device",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wl_data_device"), ArgType::Object("wl_seat")],
            },
        ],
        events: &[],
    };
    pub const REQ_CREATE_DATA_SOURCE: u16 = 0;
    pub const REQ_GET_DATA_DEVICE: u16 = 1;
    pub const DND_ACTION_NONE: u32 = 0;
    pub const DND_ACTION_COPY: u32 = 1;
    pub const DND_ACTION_MOVE: u32 = 2;
    pub const DND_ACTION_ASK: u32 = 4;
}
pub mod wl_shell {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_shell",
        version: 1,
        requests: &[Msg {
            name: "get_shell_surface",
            since: 1,
            destructor: false,
            args: &[
                ArgType::NewId("wl_shell_surface"),
                ArgType::Object("wl_surface"),
            ],
        }],
        events: &[],
    };
    pub const REQ_GET_SHELL_SURFACE: u16 = 0;
    pub const ERROR_ROLE: u32 = 0;
}
pub mod wl_shell_surface {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_shell_surface",
        version: 1,
        requests: &[
            Msg {
                name: "pong",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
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
                name: "set_toplevel",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "set_transient",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Object("wl_surface"),
                    ArgType::Int,
                    ArgType::Int,
                    ArgType::Uint,
                ],
            },
            Msg {
                name: "set_fullscreen",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::ObjectOpt("wl_output"),
                ],
            },
            Msg {
                name: "set_popup",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Object("wl_seat"),
                    ArgType::Uint,
                    ArgType::Object("wl_surface"),
                    ArgType::Int,
                    ArgType::Int,
                    ArgType::Uint,
                ],
            },
            Msg {
                name: "set_maximized",
                since: 1,
                destructor: false,
                args: &[ArgType::ObjectOpt("wl_output")],
            },
            Msg {
                name: "set_title",
                since: 1,
                destructor: false,
                args: &[ArgType::Str],
            },
            Msg {
                name: "set_class",
                since: 1,
                destructor: false,
                args: &[ArgType::Str],
            },
        ],
        events: &[
            Msg {
                name: "ping",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "configure",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "popup_done",
                since: 1,
                destructor: false,
                args: &[],
            },
        ],
    };
    pub const REQ_PONG: u16 = 0;
    pub const REQ_MOVE: u16 = 1;
    pub const REQ_RESIZE: u16 = 2;
    pub const REQ_SET_TOPLEVEL: u16 = 3;
    pub const REQ_SET_TRANSIENT: u16 = 4;
    pub const REQ_SET_FULLSCREEN: u16 = 5;
    pub const REQ_SET_POPUP: u16 = 6;
    pub const REQ_SET_MAXIMIZED: u16 = 7;
    pub const REQ_SET_TITLE: u16 = 8;
    pub const REQ_SET_CLASS: u16 = 9;
    pub const EVT_PING: u16 = 0;
    pub const EVT_CONFIGURE: u16 = 1;
    pub const EVT_POPUP_DONE: u16 = 2;
    pub const RESIZE_NONE: u32 = 0;
    pub const RESIZE_TOP: u32 = 1;
    pub const RESIZE_BOTTOM: u32 = 2;
    pub const RESIZE_LEFT: u32 = 4;
    pub const RESIZE_TOP_LEFT: u32 = 5;
    pub const RESIZE_BOTTOM_LEFT: u32 = 6;
    pub const RESIZE_RIGHT: u32 = 8;
    pub const RESIZE_TOP_RIGHT: u32 = 9;
    pub const RESIZE_BOTTOM_RIGHT: u32 = 10;
    pub const TRANSIENT_INACTIVE: u32 = 1;
    pub const FULLSCREEN_METHOD_DEFAULT: u32 = 0;
    pub const FULLSCREEN_METHOD_SCALE: u32 = 1;
    pub const FULLSCREEN_METHOD_DRIVER: u32 = 2;
    pub const FULLSCREEN_METHOD_FILL: u32 = 3;
}
pub mod wl_seat {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_seat",
        version: 10,
        requests: &[
            Msg {
                name: "get_pointer",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wl_pointer")],
            },
            Msg {
                name: "get_keyboard",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wl_keyboard")],
            },
            Msg {
                name: "get_touch",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wl_touch")],
            },
            Msg {
                name: "release",
                since: 5,
                destructor: true,
                args: &[],
            },
        ],
        events: &[
            Msg {
                name: "capabilities",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "name",
                since: 2,
                destructor: false,
                args: &[ArgType::Str],
            },
        ],
    };
    pub const REQ_GET_POINTER: u16 = 0;
    pub const REQ_GET_KEYBOARD: u16 = 1;
    pub const REQ_GET_TOUCH: u16 = 2;
    pub const REQ_RELEASE: u16 = 3;
    pub const EVT_CAPABILITIES: u16 = 0;
    pub const EVT_NAME: u16 = 1;
    pub const CAPABILITY_POINTER: u32 = 1;
    pub const CAPABILITY_KEYBOARD: u32 = 2;
    pub const CAPABILITY_TOUCH: u32 = 4;
    pub const ERROR_MISSING_CAPABILITY: u32 = 0;
}
pub mod wl_pointer {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_pointer",
        version: 10,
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
                name: "release",
                since: 3,
                destructor: true,
                args: &[],
            },
        ],
        events: &[
            Msg {
                name: "enter",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Uint,
                    ArgType::Object("wl_surface"),
                    ArgType::Fixed,
                    ArgType::Fixed,
                ],
            },
            Msg {
                name: "leave",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Object("wl_surface")],
            },
            Msg {
                name: "motion",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Fixed, ArgType::Fixed],
            },
            Msg {
                name: "button",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint, ArgType::Uint, ArgType::Uint],
            },
            Msg {
                name: "axis",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint, ArgType::Fixed],
            },
            Msg {
                name: "frame",
                since: 5,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "axis_source",
                since: 5,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "axis_stop",
                since: 5,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint],
            },
            Msg {
                name: "axis_discrete",
                since: 5,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Int],
            },
            Msg {
                name: "axis_value120",
                since: 8,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Int],
            },
            Msg {
                name: "axis_relative_direction",
                since: 9,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint],
            },
        ],
    };
    pub const REQ_SET_CURSOR: u16 = 0;
    pub const REQ_RELEASE: u16 = 1;
    pub const EVT_ENTER: u16 = 0;
    pub const EVT_LEAVE: u16 = 1;
    pub const EVT_MOTION: u16 = 2;
    pub const EVT_BUTTON: u16 = 3;
    pub const EVT_AXIS: u16 = 4;
    pub const EVT_FRAME: u16 = 5;
    pub const EVT_AXIS_SOURCE: u16 = 6;
    pub const EVT_AXIS_STOP: u16 = 7;
    pub const EVT_AXIS_DISCRETE: u16 = 8;
    pub const EVT_AXIS_VALUE120: u16 = 9;
    pub const EVT_AXIS_RELATIVE_DIRECTION: u16 = 10;
    pub const ERROR_ROLE: u32 = 0;
    pub const BUTTON_STATE_RELEASED: u32 = 0;
    pub const BUTTON_STATE_PRESSED: u32 = 1;
    pub const AXIS_VERTICAL_SCROLL: u32 = 0;
    pub const AXIS_HORIZONTAL_SCROLL: u32 = 1;
    pub const AXIS_SOURCE_WHEEL: u32 = 0;
    pub const AXIS_SOURCE_FINGER: u32 = 1;
    pub const AXIS_SOURCE_CONTINUOUS: u32 = 2;
    pub const AXIS_SOURCE_WHEEL_TILT: u32 = 3;
    pub const AXIS_RELATIVE_DIRECTION_IDENTICAL: u32 = 0;
    pub const AXIS_RELATIVE_DIRECTION_INVERTED: u32 = 1;
}
pub mod wl_keyboard {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_keyboard",
        version: 10,
        requests: &[Msg {
            name: "release",
            since: 3,
            destructor: true,
            args: &[],
        }],
        events: &[
            Msg {
                name: "keymap",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Fd, ArgType::Uint],
            },
            Msg {
                name: "enter",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Object("wl_surface"), ArgType::Array],
            },
            Msg {
                name: "leave",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Object("wl_surface")],
            },
            Msg {
                name: "key",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint, ArgType::Uint, ArgType::Uint],
            },
            Msg {
                name: "modifiers",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Uint,
                ],
            },
            Msg {
                name: "repeat_info",
                since: 4,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int],
            },
        ],
    };
    pub const REQ_RELEASE: u16 = 0;
    pub const EVT_KEYMAP: u16 = 0;
    pub const EVT_ENTER: u16 = 1;
    pub const EVT_LEAVE: u16 = 2;
    pub const EVT_KEY: u16 = 3;
    pub const EVT_MODIFIERS: u16 = 4;
    pub const EVT_REPEAT_INFO: u16 = 5;
    pub const KEYMAP_FORMAT_NO_KEYMAP: u32 = 0;
    pub const KEYMAP_FORMAT_XKB_V1: u32 = 1;
    pub const KEY_STATE_RELEASED: u32 = 0;
    pub const KEY_STATE_PRESSED: u32 = 1;
    pub const KEY_STATE_REPEATED: u32 = 2;
}
pub mod wl_touch {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_touch",
        version: 10,
        requests: &[Msg {
            name: "release",
            since: 3,
            destructor: true,
            args: &[],
        }],
        events: &[
            Msg {
                name: "down",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Object("wl_surface"),
                    ArgType::Int,
                    ArgType::Fixed,
                    ArgType::Fixed,
                ],
            },
            Msg {
                name: "up",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint, ArgType::Int],
            },
            Msg {
                name: "motion",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Int, ArgType::Fixed, ArgType::Fixed],
            },
            Msg {
                name: "frame",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "cancel",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "shape",
                since: 6,
                destructor: false,
                args: &[ArgType::Int, ArgType::Fixed, ArgType::Fixed],
            },
            Msg {
                name: "orientation",
                since: 6,
                destructor: false,
                args: &[ArgType::Int, ArgType::Fixed],
            },
        ],
    };
    pub const REQ_RELEASE: u16 = 0;
    pub const EVT_DOWN: u16 = 0;
    pub const EVT_UP: u16 = 1;
    pub const EVT_MOTION: u16 = 2;
    pub const EVT_FRAME: u16 = 3;
    pub const EVT_CANCEL: u16 = 4;
    pub const EVT_SHAPE: u16 = 5;
    pub const EVT_ORIENTATION: u16 = 6;
}
