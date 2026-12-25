//! Wayland text-input v3, pointer gestures v1, and primary selection v1 protocol tables.

pub mod zwp_text_input_v3 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_text_input_v3",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "enable",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "disable",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "set_surrounding_text",
                since: 1,
                destructor: false,
                args: &[ArgType::Str, ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "set_text_change_cause",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
            Msg {
                name: "set_content_type",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint],
            },
            Msg {
                name: "set_cursor_rectangle",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int, ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "commit",
                since: 1,
                destructor: false,
                args: &[],
            },
        ],
        events: &[
            Msg {
                name: "enter",
                since: 1,
                destructor: false,
                args: &[ArgType::Object("wl_surface")],
            },
            Msg {
                name: "leave",
                since: 1,
                destructor: false,
                args: &[ArgType::Object("wl_surface")],
            },
            Msg {
                name: "preedit_string",
                since: 1,
                destructor: false,
                args: &[ArgType::StrOpt, ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "commit_string",
                since: 1,
                destructor: false,
                args: &[ArgType::StrOpt],
            },
            Msg {
                name: "delete_surrounding_text",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint],
            },
            Msg {
                name: "done",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_ENABLE: u16 = 1;
    pub const REQ_DISABLE: u16 = 2;
    pub const REQ_SET_SURROUNDING_TEXT: u16 = 3;
    pub const REQ_SET_TEXT_CHANGE_CAUSE: u16 = 4;
    pub const REQ_SET_CONTENT_TYPE: u16 = 5;
    pub const REQ_SET_CURSOR_RECTANGLE: u16 = 6;
    pub const REQ_COMMIT: u16 = 7;
    pub const EVT_ENTER: u16 = 0;
    pub const EVT_LEAVE: u16 = 1;
    pub const EVT_PREEDIT_STRING: u16 = 2;
    pub const EVT_COMMIT_STRING: u16 = 3;
    pub const EVT_DELETE_SURROUNDING_TEXT: u16 = 4;
    pub const EVT_DONE: u16 = 5;
    pub const CHANGE_CAUSE_INPUT_METHOD: u32 = 0;
    pub const CHANGE_CAUSE_OTHER: u32 = 1;
    pub const CONTENT_HINT_NONE: u32 = 0;
    pub const CONTENT_HINT_COMPLETION: u32 = 1;
    pub const CONTENT_HINT_SPELLCHECK: u32 = 2;
    pub const CONTENT_HINT_AUTO_CAPITALIZATION: u32 = 4;
    pub const CONTENT_HINT_LOWERCASE: u32 = 8;
    pub const CONTENT_HINT_UPPERCASE: u32 = 16;
    pub const CONTENT_HINT_TITLECASE: u32 = 32;
    pub const CONTENT_HINT_HIDDEN_TEXT: u32 = 64;
    pub const CONTENT_HINT_SENSITIVE_DATA: u32 = 128;
    pub const CONTENT_HINT_LATIN: u32 = 256;
    pub const CONTENT_HINT_MULTILINE: u32 = 512;
    pub const CONTENT_PURPOSE_NORMAL: u32 = 0;
    pub const CONTENT_PURPOSE_ALPHA: u32 = 1;
    pub const CONTENT_PURPOSE_DIGITS: u32 = 2;
    pub const CONTENT_PURPOSE_NUMBER: u32 = 3;
    pub const CONTENT_PURPOSE_PHONE: u32 = 4;
    pub const CONTENT_PURPOSE_URL: u32 = 5;
    pub const CONTENT_PURPOSE_EMAIL: u32 = 6;
    pub const CONTENT_PURPOSE_NAME: u32 = 7;
    pub const CONTENT_PURPOSE_PASSWORD: u32 = 8;
    pub const CONTENT_PURPOSE_PIN: u32 = 9;
    pub const CONTENT_PURPOSE_DATE: u32 = 10;
    pub const CONTENT_PURPOSE_TIME: u32 = 11;
    pub const CONTENT_PURPOSE_DATETIME: u32 = 12;
    pub const CONTENT_PURPOSE_TERMINAL: u32 = 13;
}
pub mod zwp_text_input_manager_v3 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_text_input_manager_v3",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "get_text_input",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("zwp_text_input_v3"),
                    ArgType::Object("wl_seat"),
                ],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_GET_TEXT_INPUT: u16 = 1;
}
pub mod zwp_pointer_gestures_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_pointer_gestures_v1",
        version: 3,
        requests: &[
            Msg {
                name: "get_swipe_gesture",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("zwp_pointer_gesture_swipe_v1"),
                    ArgType::Object("wl_pointer"),
                ],
            },
            Msg {
                name: "get_pinch_gesture",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("zwp_pointer_gesture_pinch_v1"),
                    ArgType::Object("wl_pointer"),
                ],
            },
            Msg {
                name: "release",
                since: 2,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "get_hold_gesture",
                since: 3,
                destructor: false,
                args: &[
                    ArgType::NewId("zwp_pointer_gesture_hold_v1"),
                    ArgType::Object("wl_pointer"),
                ],
            },
        ],
        events: &[],
    };
    pub const REQ_GET_SWIPE_GESTURE: u16 = 0;
    pub const REQ_GET_PINCH_GESTURE: u16 = 1;
    pub const REQ_RELEASE: u16 = 2;
    pub const REQ_GET_HOLD_GESTURE: u16 = 3;
}
pub mod zwp_pointer_gesture_swipe_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_pointer_gesture_swipe_v1",
        version: 2,
        requests: &[Msg {
            name: "destroy",
            since: 1,
            destructor: true,
            args: &[],
        }],
        events: &[
            Msg {
                name: "begin",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Object("wl_surface"),
                    ArgType::Uint,
                ],
            },
            Msg {
                name: "update",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Fixed, ArgType::Fixed],
            },
            Msg {
                name: "end",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint, ArgType::Int],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const EVT_BEGIN: u16 = 0;
    pub const EVT_UPDATE: u16 = 1;
    pub const EVT_END: u16 = 2;
}
pub mod zwp_pointer_gesture_pinch_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_pointer_gesture_pinch_v1",
        version: 2,
        requests: &[Msg {
            name: "destroy",
            since: 1,
            destructor: true,
            args: &[],
        }],
        events: &[
            Msg {
                name: "begin",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Object("wl_surface"),
                    ArgType::Uint,
                ],
            },
            Msg {
                name: "update",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Uint,
                    ArgType::Fixed,
                    ArgType::Fixed,
                    ArgType::Fixed,
                    ArgType::Fixed,
                ],
            },
            Msg {
                name: "end",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint, ArgType::Int],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const EVT_BEGIN: u16 = 0;
    pub const EVT_UPDATE: u16 = 1;
    pub const EVT_END: u16 = 2;
}
pub mod zwp_pointer_gesture_hold_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_pointer_gesture_hold_v1",
        version: 3,
        requests: &[Msg {
            name: "destroy",
            since: 3,
            destructor: true,
            args: &[],
        }],
        events: &[
            Msg {
                name: "begin",
                since: 3,
                destructor: false,
                args: &[
                    ArgType::Uint,
                    ArgType::Uint,
                    ArgType::Object("wl_surface"),
                    ArgType::Uint,
                ],
            },
            Msg {
                name: "end",
                since: 3,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Uint, ArgType::Int],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const EVT_BEGIN: u16 = 0;
    pub const EVT_END: u16 = 1;
}
pub mod zwp_primary_selection_device_manager_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_primary_selection_device_manager_v1",
        version: 1,
        requests: &[
            Msg {
                name: "create_source",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("zwp_primary_selection_source_v1")],
            },
            Msg {
                name: "get_device",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("zwp_primary_selection_device_v1"),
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
    pub const REQ_CREATE_SOURCE: u16 = 0;
    pub const REQ_GET_DEVICE: u16 = 1;
    pub const REQ_DESTROY: u16 = 2;
}
pub mod zwp_primary_selection_device_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_primary_selection_device_v1",
        version: 1,
        requests: &[
            Msg {
                name: "set_selection",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::ObjectOpt("zwp_primary_selection_source_v1"),
                    ArgType::Uint,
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
                name: "data_offer",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("zwp_primary_selection_offer_v1")],
            },
            Msg {
                name: "selection",
                since: 1,
                destructor: false,
                args: &[ArgType::ObjectOpt("zwp_primary_selection_offer_v1")],
            },
        ],
    };
    pub const REQ_SET_SELECTION: u16 = 0;
    pub const REQ_DESTROY: u16 = 1;
    pub const EVT_DATA_OFFER: u16 = 0;
    pub const EVT_SELECTION: u16 = 1;
}
pub mod zwp_primary_selection_offer_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_primary_selection_offer_v1",
        version: 1,
        requests: &[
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
        ],
        events: &[Msg {
            name: "offer",
            since: 1,
            destructor: false,
            args: &[ArgType::Str],
        }],
    };
    pub const REQ_RECEIVE: u16 = 0;
    pub const REQ_DESTROY: u16 = 1;
    pub const EVT_OFFER: u16 = 0;
}
pub mod zwp_primary_selection_source_v1 {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "zwp_primary_selection_source_v1",
        version: 1,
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
        ],
        events: &[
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
        ],
    };
    pub const REQ_OFFER: u16 = 0;
    pub const REQ_DESTROY: u16 = 1;
    pub const EVT_SEND: u16 = 0;
    pub const EVT_CANCELLED: u16 = 1;
}
