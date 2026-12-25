//! Core Wayland display, registry, compositor, SHM buffer, surface, output, region,
//! subcompositor, and `wl_fixes` protocol tables (generated from `wayland.xml`).

pub mod wl_display {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_display",
        version: 1,
        requests: &[
            Msg {
                name: "sync",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wl_callback")],
            },
            Msg {
                name: "get_registry",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wl_registry")],
            },
        ],
        events: &[
            Msg {
                name: "error",
                since: 1,
                destructor: false,
                args: &[ArgType::Object(""), ArgType::Uint, ArgType::Str],
            },
            Msg {
                name: "delete_id",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
    };
    pub const REQ_SYNC: u16 = 0;
    pub const REQ_GET_REGISTRY: u16 = 1;
    pub const EVT_ERROR: u16 = 0;
    pub const EVT_DELETE_ID: u16 = 1;
    pub const ERROR_INVALID_OBJECT: u32 = 0;
    pub const ERROR_INVALID_METHOD: u32 = 1;
    pub const ERROR_NO_MEMORY: u32 = 2;
    pub const ERROR_IMPLEMENTATION: u32 = 3;
}
pub mod wl_registry {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_registry",
        version: 1,
        requests: &[Msg {
            name: "bind",
            since: 1,
            destructor: false,
            args: &[ArgType::Uint, ArgType::NewIdDyn],
        }],
        events: &[
            Msg {
                name: "global",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Str, ArgType::Uint],
            },
            Msg {
                name: "global_remove",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
    };
    pub const REQ_BIND: u16 = 0;
    pub const EVT_GLOBAL: u16 = 0;
    pub const EVT_GLOBAL_REMOVE: u16 = 1;
}
pub mod wl_callback {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_callback",
        version: 1,
        requests: &[],
        events: &[Msg {
            name: "done",
            since: 1,
            destructor: true,
            args: &[ArgType::Uint],
        }],
    };
    pub const EVT_DONE: u16 = 0;
}
pub mod wl_compositor {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_compositor",
        version: 6,
        requests: &[
            Msg {
                name: "create_surface",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wl_surface")],
            },
            Msg {
                name: "create_region",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wl_region")],
            },
        ],
        events: &[],
    };
    pub const REQ_CREATE_SURFACE: u16 = 0;
    pub const REQ_CREATE_REGION: u16 = 1;
}
pub mod wl_shm_pool {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_shm_pool",
        version: 2,
        requests: &[
            Msg {
                name: "create_buffer",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("wl_buffer"),
                    ArgType::Int,
                    ArgType::Int,
                    ArgType::Int,
                    ArgType::Int,
                    ArgType::Uint,
                ],
            },
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "resize",
                since: 1,
                destructor: false,
                args: &[ArgType::Int],
            },
        ],
        events: &[],
    };
    pub const REQ_CREATE_BUFFER: u16 = 0;
    pub const REQ_DESTROY: u16 = 1;
    pub const REQ_RESIZE: u16 = 2;
}
pub mod wl_shm {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_shm",
        version: 2,
        requests: &[
            Msg {
                name: "create_pool",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wl_shm_pool"), ArgType::Fd, ArgType::Int],
            },
            Msg {
                name: "release",
                since: 2,
                destructor: true,
                args: &[],
            },
        ],
        events: &[Msg {
            name: "format",
            since: 1,
            destructor: false,
            args: &[ArgType::Uint],
        }],
    };
    pub const REQ_CREATE_POOL: u16 = 0;
    pub const REQ_RELEASE: u16 = 1;
    pub const EVT_FORMAT: u16 = 0;
    pub const ERROR_INVALID_FORMAT: u32 = 0;
    pub const ERROR_INVALID_STRIDE: u32 = 1;
    pub const ERROR_INVALID_FD: u32 = 2;
    pub const FORMAT_ARGB8888: u32 = 0;
    pub const FORMAT_XRGB8888: u32 = 1;
    pub const FORMAT_C8: u32 = 538982467;
    pub const FORMAT_RGB332: u32 = 943867730;
    pub const FORMAT_BGR233: u32 = 944916290;
    pub const FORMAT_XRGB4444: u32 = 842093144;
    pub const FORMAT_XBGR4444: u32 = 842089048;
    pub const FORMAT_RGBX4444: u32 = 842094674;
    pub const FORMAT_BGRX4444: u32 = 842094658;
    pub const FORMAT_ARGB4444: u32 = 842093121;
    pub const FORMAT_ABGR4444: u32 = 842089025;
    pub const FORMAT_RGBA4444: u32 = 842088786;
    pub const FORMAT_BGRA4444: u32 = 842088770;
    pub const FORMAT_XRGB1555: u32 = 892424792;
    pub const FORMAT_XBGR1555: u32 = 892420696;
    pub const FORMAT_RGBX5551: u32 = 892426322;
    pub const FORMAT_BGRX5551: u32 = 892426306;
    pub const FORMAT_ARGB1555: u32 = 892424769;
    pub const FORMAT_ABGR1555: u32 = 892420673;
    pub const FORMAT_RGBA5551: u32 = 892420434;
    pub const FORMAT_BGRA5551: u32 = 892420418;
    pub const FORMAT_RGB565: u32 = 909199186;
    pub const FORMAT_BGR565: u32 = 909199170;
    pub const FORMAT_RGB888: u32 = 875710290;
    pub const FORMAT_BGR888: u32 = 875710274;
    pub const FORMAT_XBGR8888: u32 = 875709016;
    pub const FORMAT_RGBX8888: u32 = 875714642;
    pub const FORMAT_BGRX8888: u32 = 875714626;
    pub const FORMAT_ABGR8888: u32 = 875708993;
    pub const FORMAT_RGBA8888: u32 = 875708754;
    pub const FORMAT_BGRA8888: u32 = 875708738;
    pub const FORMAT_XRGB2101010: u32 = 808669784;
    pub const FORMAT_XBGR2101010: u32 = 808665688;
    pub const FORMAT_RGBX1010102: u32 = 808671314;
    pub const FORMAT_BGRX1010102: u32 = 808671298;
    pub const FORMAT_ARGB2101010: u32 = 808669761;
    pub const FORMAT_ABGR2101010: u32 = 808665665;
    pub const FORMAT_RGBA1010102: u32 = 808665426;
    pub const FORMAT_BGRA1010102: u32 = 808665410;
    pub const FORMAT_YUYV: u32 = 1448695129;
    pub const FORMAT_YVYU: u32 = 1431918169;
    pub const FORMAT_UYVY: u32 = 1498831189;
    pub const FORMAT_VYUY: u32 = 1498765654;
    pub const FORMAT_AYUV: u32 = 1448433985;
    pub const FORMAT_NV12: u32 = 842094158;
    pub const FORMAT_NV21: u32 = 825382478;
    pub const FORMAT_NV16: u32 = 909203022;
    pub const FORMAT_NV61: u32 = 825644622;
    pub const FORMAT_YUV410: u32 = 961959257;
    pub const FORMAT_YVU410: u32 = 961893977;
    pub const FORMAT_YUV411: u32 = 825316697;
    pub const FORMAT_YVU411: u32 = 825316953;
    pub const FORMAT_YUV420: u32 = 842093913;
    pub const FORMAT_YVU420: u32 = 842094169;
    pub const FORMAT_YUV422: u32 = 909202777;
    pub const FORMAT_YVU422: u32 = 909203033;
    pub const FORMAT_YUV444: u32 = 875713881;
    pub const FORMAT_YVU444: u32 = 875714137;
    pub const FORMAT_R8: u32 = 538982482;
    pub const FORMAT_R16: u32 = 540422482;
    pub const FORMAT_RG88: u32 = 943212370;
    pub const FORMAT_GR88: u32 = 943215175;
    pub const FORMAT_RG1616: u32 = 842221394;
    pub const FORMAT_GR1616: u32 = 842224199;
    pub const FORMAT_XRGB16161616F: u32 = 1211388504;
    pub const FORMAT_XBGR16161616F: u32 = 1211384408;
    pub const FORMAT_ARGB16161616F: u32 = 1211388481;
    pub const FORMAT_ABGR16161616F: u32 = 1211384385;
    pub const FORMAT_XYUV8888: u32 = 1448434008;
    pub const FORMAT_VUY888: u32 = 875713878;
    pub const FORMAT_VUY101010: u32 = 808670550;
    pub const FORMAT_Y210: u32 = 808530521;
    pub const FORMAT_Y212: u32 = 842084953;
    pub const FORMAT_Y216: u32 = 909193817;
    pub const FORMAT_Y410: u32 = 808531033;
    pub const FORMAT_Y412: u32 = 842085465;
    pub const FORMAT_Y416: u32 = 909194329;
    pub const FORMAT_XVYU2101010: u32 = 808670808;
    pub const FORMAT_XVYU12_16161616: u32 = 909334104;
    pub const FORMAT_XVYU16161616: u32 = 942954072;
    pub const FORMAT_Y0L0: u32 = 810299481;
    pub const FORMAT_X0L0: u32 = 810299480;
    pub const FORMAT_Y0L2: u32 = 843853913;
    pub const FORMAT_X0L2: u32 = 843853912;
    pub const FORMAT_YUV420_8BIT: u32 = 942691673;
    pub const FORMAT_YUV420_10BIT: u32 = 808539481;
    pub const FORMAT_XRGB8888_A8: u32 = 943805016;
    pub const FORMAT_XBGR8888_A8: u32 = 943800920;
    pub const FORMAT_RGBX8888_A8: u32 = 943806546;
    pub const FORMAT_BGRX8888_A8: u32 = 943806530;
    pub const FORMAT_RGB888_A8: u32 = 943798354;
    pub const FORMAT_BGR888_A8: u32 = 943798338;
    pub const FORMAT_RGB565_A8: u32 = 943797586;
    pub const FORMAT_BGR565_A8: u32 = 943797570;
    pub const FORMAT_NV24: u32 = 875714126;
    pub const FORMAT_NV42: u32 = 842290766;
    pub const FORMAT_P210: u32 = 808530512;
    pub const FORMAT_P010: u32 = 808530000;
    pub const FORMAT_P012: u32 = 842084432;
    pub const FORMAT_P016: u32 = 909193296;
    pub const FORMAT_AXBXGXRX106106106106: u32 = 808534593;
    pub const FORMAT_NV15: u32 = 892425806;
    pub const FORMAT_Q410: u32 = 808531025;
    pub const FORMAT_Q401: u32 = 825242705;
    pub const FORMAT_XRGB16161616: u32 = 942953048;
    pub const FORMAT_XBGR16161616: u32 = 942948952;
    pub const FORMAT_ARGB16161616: u32 = 942953025;
    pub const FORMAT_ABGR16161616: u32 = 942948929;
    pub const FORMAT_C1: u32 = 538980675;
    pub const FORMAT_C2: u32 = 538980931;
    pub const FORMAT_C4: u32 = 538981443;
    pub const FORMAT_D1: u32 = 538980676;
    pub const FORMAT_D2: u32 = 538980932;
    pub const FORMAT_D4: u32 = 538981444;
    pub const FORMAT_D8: u32 = 538982468;
    pub const FORMAT_R1: u32 = 538980690;
    pub const FORMAT_R2: u32 = 538980946;
    pub const FORMAT_R4: u32 = 538981458;
    pub const FORMAT_R10: u32 = 540029266;
    pub const FORMAT_R12: u32 = 540160338;
    pub const FORMAT_AVUY8888: u32 = 1498764865;
    pub const FORMAT_XVUY8888: u32 = 1498764888;
    pub const FORMAT_P030: u32 = 808661072;
}
pub mod wl_buffer {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_buffer",
        version: 1,
        requests: &[Msg {
            name: "destroy",
            since: 1,
            destructor: true,
            args: &[],
        }],
        events: &[Msg {
            name: "release",
            since: 1,
            destructor: false,
            args: &[],
        }],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const EVT_RELEASE: u16 = 0;
}
pub mod wl_surface {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_surface",
        version: 6,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "attach",
                since: 1,
                destructor: false,
                args: &[ArgType::ObjectOpt("wl_buffer"), ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "damage",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int, ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "frame",
                since: 1,
                destructor: false,
                args: &[ArgType::NewId("wl_callback")],
            },
            Msg {
                name: "set_opaque_region",
                since: 1,
                destructor: false,
                args: &[ArgType::ObjectOpt("wl_region")],
            },
            Msg {
                name: "set_input_region",
                since: 1,
                destructor: false,
                args: &[ArgType::ObjectOpt("wl_region")],
            },
            Msg {
                name: "commit",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "set_buffer_transform",
                since: 2,
                destructor: false,
                args: &[ArgType::Int],
            },
            Msg {
                name: "set_buffer_scale",
                since: 3,
                destructor: false,
                args: &[ArgType::Int],
            },
            Msg {
                name: "damage_buffer",
                since: 4,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int, ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "offset",
                since: 5,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int],
            },
        ],
        events: &[
            Msg {
                name: "enter",
                since: 1,
                destructor: false,
                args: &[ArgType::Object("wl_output")],
            },
            Msg {
                name: "leave",
                since: 1,
                destructor: false,
                args: &[ArgType::Object("wl_output")],
            },
            Msg {
                name: "preferred_buffer_scale",
                since: 6,
                destructor: false,
                args: &[ArgType::Int],
            },
            Msg {
                name: "preferred_buffer_transform",
                since: 6,
                destructor: false,
                args: &[ArgType::Uint],
            },
        ],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_ATTACH: u16 = 1;
    pub const REQ_DAMAGE: u16 = 2;
    pub const REQ_FRAME: u16 = 3;
    pub const REQ_SET_OPAQUE_REGION: u16 = 4;
    pub const REQ_SET_INPUT_REGION: u16 = 5;
    pub const REQ_COMMIT: u16 = 6;
    pub const REQ_SET_BUFFER_TRANSFORM: u16 = 7;
    pub const REQ_SET_BUFFER_SCALE: u16 = 8;
    pub const REQ_DAMAGE_BUFFER: u16 = 9;
    pub const REQ_OFFSET: u16 = 10;
    pub const EVT_ENTER: u16 = 0;
    pub const EVT_LEAVE: u16 = 1;
    pub const EVT_PREFERRED_BUFFER_SCALE: u16 = 2;
    pub const EVT_PREFERRED_BUFFER_TRANSFORM: u16 = 3;
    pub const ERROR_INVALID_SCALE: u32 = 0;
    pub const ERROR_INVALID_TRANSFORM: u32 = 1;
    pub const ERROR_INVALID_SIZE: u32 = 2;
    pub const ERROR_INVALID_OFFSET: u32 = 3;
    pub const ERROR_DEFUNCT_ROLE_OBJECT: u32 = 4;
}
pub mod wl_output {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_output",
        version: 4,
        requests: &[Msg {
            name: "release",
            since: 3,
            destructor: true,
            args: &[],
        }],
        events: &[
            Msg {
                name: "geometry",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::Int,
                    ArgType::Int,
                    ArgType::Int,
                    ArgType::Int,
                    ArgType::Int,
                    ArgType::Str,
                    ArgType::Str,
                    ArgType::Int,
                ],
            },
            Msg {
                name: "mode",
                since: 1,
                destructor: false,
                args: &[ArgType::Uint, ArgType::Int, ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "done",
                since: 2,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "scale",
                since: 2,
                destructor: false,
                args: &[ArgType::Int],
            },
            Msg {
                name: "name",
                since: 4,
                destructor: false,
                args: &[ArgType::Str],
            },
            Msg {
                name: "description",
                since: 4,
                destructor: false,
                args: &[ArgType::Str],
            },
        ],
    };
    pub const REQ_RELEASE: u16 = 0;
    pub const EVT_GEOMETRY: u16 = 0;
    pub const EVT_MODE: u16 = 1;
    pub const EVT_DONE: u16 = 2;
    pub const EVT_SCALE: u16 = 3;
    pub const EVT_NAME: u16 = 4;
    pub const EVT_DESCRIPTION: u16 = 5;
    pub const SUBPIXEL_UNKNOWN: u32 = 0;
    pub const SUBPIXEL_NONE: u32 = 1;
    pub const SUBPIXEL_HORIZONTAL_RGB: u32 = 2;
    pub const SUBPIXEL_HORIZONTAL_BGR: u32 = 3;
    pub const SUBPIXEL_VERTICAL_RGB: u32 = 4;
    pub const SUBPIXEL_VERTICAL_BGR: u32 = 5;
    pub const TRANSFORM_NORMAL: u32 = 0;
    pub const TRANSFORM_90: u32 = 1;
    pub const TRANSFORM_180: u32 = 2;
    pub const TRANSFORM_270: u32 = 3;
    pub const TRANSFORM_FLIPPED: u32 = 4;
    pub const TRANSFORM_FLIPPED_90: u32 = 5;
    pub const TRANSFORM_FLIPPED_180: u32 = 6;
    pub const TRANSFORM_FLIPPED_270: u32 = 7;
    pub const MODE_CURRENT: u32 = 1;
    pub const MODE_PREFERRED: u32 = 2;
}
pub mod wl_region {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_region",
        version: 1,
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
                args: &[ArgType::Int, ArgType::Int, ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "subtract",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int, ArgType::Int, ArgType::Int],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_ADD: u16 = 1;
    pub const REQ_SUBTRACT: u16 = 2;
}
pub mod wl_subcompositor {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_subcompositor",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "get_subsurface",
                since: 1,
                destructor: false,
                args: &[
                    ArgType::NewId("wl_subsurface"),
                    ArgType::Object("wl_surface"),
                    ArgType::Object("wl_surface"),
                ],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_GET_SUBSURFACE: u16 = 1;
    pub const ERROR_BAD_SURFACE: u32 = 0;
    pub const ERROR_BAD_PARENT: u32 = 1;
}
pub mod wl_subsurface {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_subsurface",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "set_position",
                since: 1,
                destructor: false,
                args: &[ArgType::Int, ArgType::Int],
            },
            Msg {
                name: "place_above",
                since: 1,
                destructor: false,
                args: &[ArgType::Object("wl_surface")],
            },
            Msg {
                name: "place_below",
                since: 1,
                destructor: false,
                args: &[ArgType::Object("wl_surface")],
            },
            Msg {
                name: "set_sync",
                since: 1,
                destructor: false,
                args: &[],
            },
            Msg {
                name: "set_desync",
                since: 1,
                destructor: false,
                args: &[],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_SET_POSITION: u16 = 1;
    pub const REQ_PLACE_ABOVE: u16 = 2;
    pub const REQ_PLACE_BELOW: u16 = 3;
    pub const REQ_SET_SYNC: u16 = 4;
    pub const REQ_SET_DESYNC: u16 = 5;
    pub const ERROR_BAD_SURFACE: u32 = 0;
}
pub mod wl_fixes {
    use crate::linux::schema::*;
    pub static INTERFACE: Interface = Interface {
        name: "wl_fixes",
        version: 1,
        requests: &[
            Msg {
                name: "destroy",
                since: 1,
                destructor: true,
                args: &[],
            },
            Msg {
                name: "destroy_registry",
                since: 1,
                destructor: false,
                args: &[ArgType::Object("wl_registry")],
            },
        ],
        events: &[],
    };
    pub const REQ_DESTROY: u16 = 0;
    pub const REQ_DESTROY_REGISTRY: u16 = 1;
}
