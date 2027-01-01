#import "vz_internal.h"
#import <IOKit/IOMessage.h>
#import <IOKit/pwr_mgt/IOPMLib.h>

@interface GlyphPowerBox : NSObject {
@public
    io_connect_t _rootPort;
    IONotificationPortRef _notifyPort;
    io_object_t _notifierObj;
    VzPowerEventCallback _cb;
    void *_userdata;
    os_unfair_lock _sleepLock;
    _Atomic bool _destroyed;
}
@property (nonatomic, strong) dispatch_queue_t powerQueue;
@property (nonatomic, strong, nullable) dispatch_source_t memPressureSource;
@property (nonatomic, strong) NSMutableSet<NSNumber *> *pendingSleepTokens;
@end

@implementation GlyphPowerBox

- (instancetype)init {
    self = [super init];
    if (self != nil) {
        _rootPort = IO_OBJECT_NULL;
        _notifyPort = NULL;
        _notifierObj = IO_OBJECT_NULL;
        _cb = NULL;
        _userdata = NULL;
        _sleepLock = OS_UNFAIR_LOCK_INIT;
        atomic_init(&_destroyed, false);
        _pendingSleepTokens = [[NSMutableSet alloc] init];
    }
    return self;
}

@end

struct VzPowerHandle {
    void *box_retained; /* CFBridgingRetain(GlyphPowerBox *) */
};

static void glyph_complete_sleep_token(GlyphPowerBox *box, uint64_t token) {
    BOOL shouldAllow = NO;
    os_unfair_lock_lock(&box->_sleepLock);
    NSNumber *key = @(token);
    if ([box.pendingSleepTokens containsObject:key]) {
        [box.pendingSleepTokens removeObject:key];
        shouldAllow = YES;
    }
    os_unfair_lock_unlock(&box->_sleepLock);

    if (shouldAllow && box->_rootPort != IO_OBJECT_NULL) {
        IOAllowPowerChange(box->_rootPort, (long)(uintptr_t)token);
    }
}

static void glyph_power_callback(
    void *refCon,
    io_service_t service,
    natural_t messageType,
    void *messageArgument
) {
    (void)service;
    GlyphPowerBox *box = (__bridge GlyphPowerBox *)refCon;
    if (box == nil || atomic_load(&box->_destroyed)) {
        return;
    }

    switch (messageType) {
        case kIOMessageCanSystemSleep:
            IOAllowPowerChange(box->_rootPort, (long)messageArgument);
            break;

        case kIOMessageSystemWillSleep: {
            uint64_t token = (uint64_t)(uintptr_t)messageArgument;
            os_unfair_lock_lock(&box->_sleepLock);
            [box.pendingSleepTokens addObject:@(token)];
            os_unfair_lock_unlock(&box->_sleepLock);

            /* Non-blocking safety deadline (5s): never stall macOS system sleep forever. */
            dispatch_after(
                dispatch_time(DISPATCH_TIME_NOW, 5LL * NSEC_PER_SEC),
                box.powerQueue,
                ^{
                    if (!atomic_load(&box->_destroyed)) {
                        glyph_complete_sleep_token(box, token);
                    }
                }
            );

            if (box->_cb != NULL) {
                box->_cb(box->_userdata, VZ_POWER_WILL_SLEEP, token);
            } else {
                glyph_complete_sleep_token(box, token);
            }
            break;
        }

        case kIOMessageSystemHasPoweredOn:
            if (box->_cb != NULL) {
                box->_cb(box->_userdata, VZ_POWER_DID_WAKE, 0);
            }
            break;

        default:
            break;
    }
}

int32_t vz_power_create(
    VzPowerEventCallback cb,
    void *userdata,
    VzPowerHandle **out_power,
    char *err_buf,
    size_t err_cap
) {
    @autoreleasepool {
        if (cb == NULL || out_power == NULL) {
            glyph_write_err(err_buf, err_cap, @"null argument to vz_power_create");
            return VZ_ERR_INVALID_ARG;
        }
        *out_power = NULL;

        GlyphPowerBox *box = [[GlyphPowerBox alloc] init];
        box->_cb = cb;
        box->_userdata = userdata;
        box.powerQueue = dispatch_queue_create("com.glyph3d.appbox.power", DISPATCH_QUEUE_SERIAL);

        box->_rootPort = IORegisterForSystemPower(
            (__bridge void *)box,
            &box->_notifyPort,
            glyph_power_callback,
            &box->_notifierObj
        );
        if (box->_rootPort == IO_OBJECT_NULL || box->_notifyPort == NULL) {
            glyph_write_err(err_buf, err_cap, @"IORegisterForSystemPower failed");
            return VZ_ERR_INTERNAL;
        }
        IONotificationPortSetDispatchQueue(box->_notifyPort, box.powerQueue);

        dispatch_source_t memSrc = dispatch_source_create(
            DISPATCH_SOURCE_TYPE_MEMORYPRESSURE,
            0,
            DISPATCH_MEMORYPRESSURE_WARN | DISPATCH_MEMORYPRESSURE_CRITICAL,
            box.powerQueue
        );
        if (memSrc != nil) {
            __weak GlyphPowerBox *weakBox = box;
            dispatch_source_set_event_handler(memSrc, ^{
                GlyphPowerBox *strong = weakBox;
                if (strong == nil || atomic_load(&strong->_destroyed) || strong->_cb == NULL) {
                    return;
                }
                unsigned long flags = dispatch_source_get_data(memSrc);
                if ((flags & DISPATCH_MEMORYPRESSURE_CRITICAL) != 0) {
                    strong->_cb(strong->_userdata, VZ_POWER_MEM_CRITICAL, 0);
                } else if ((flags & DISPATCH_MEMORYPRESSURE_WARN) != 0) {
                    strong->_cb(strong->_userdata, VZ_POWER_MEM_WARN, 0);
                }
            });
            dispatch_resume(memSrc);
            box.memPressureSource = memSrc;
        }

        VzPowerHandle *handle = (VzPowerHandle *)calloc(1, sizeof(VzPowerHandle));
        if (handle == NULL) {
            if (box.memPressureSource != nil) {
                dispatch_source_cancel(box.memPressureSource);
            }
            IODeregisterForSystemPower(&box->_notifierObj);
            IOServiceClose(box->_rootPort);
            IONotificationPortDestroy(box->_notifyPort);
            glyph_write_err(err_buf, err_cap, @"out of memory allocating VzPowerHandle");
            return VZ_ERR_INTERNAL;
        }
        handle->box_retained = (void *)CFBridgingRetain(box);
        *out_power = handle;
        return VZ_OK;
    }
}

void vz_power_allow_sleep(VzPowerHandle *power, uint64_t token) {
    @autoreleasepool {
        if (power == NULL || power->box_retained == NULL) {
            return;
        }
        GlyphPowerBox *box = (__bridge GlyphPowerBox *)power->box_retained;
        if (box != nil && !atomic_load(&box->_destroyed)) {
            glyph_complete_sleep_token(box, token);
        }
    }
}

void vz_power_destroy(VzPowerHandle *power) {
    @autoreleasepool {
        if (power == NULL) {
            return;
        }
        GlyphPowerBox *box = (GlyphPowerBox *)CFBridgingRelease(power->box_retained);
        power->box_retained = NULL;
        free(power);

        if (box == nil) {
            return;
        }
        atomic_store(&box->_destroyed, true);

        if (box.memPressureSource != nil) {
            dispatch_source_cancel(box.memPressureSource);
            box.memPressureSource = nil;
        }

        /* Allow any outstanding sleep notification before tearing down IOKit handles. */
        NSArray<NSNumber *> *pending = nil;
        os_unfair_lock_lock(&box->_sleepLock);
        pending = box.pendingSleepTokens.allObjects;
        [box.pendingSleepTokens removeAllObjects];
        os_unfair_lock_unlock(&box->_sleepLock);
        for (NSNumber *tok in pending) {
            if (box->_rootPort != IO_OBJECT_NULL) {
                IOAllowPowerChange(box->_rootPort, (long)(uintptr_t)tok.unsignedLongLongValue);
            }
        }

        dispatch_sync(box.powerQueue, ^{
            if (box->_notifierObj != IO_OBJECT_NULL) {
                IODeregisterForSystemPower(&box->_notifierObj);
                box->_notifierObj = IO_OBJECT_NULL;
            }
            if (box->_rootPort != IO_OBJECT_NULL) {
                IOServiceClose(box->_rootPort);
                box->_rootPort = IO_OBJECT_NULL;
            }
            if (box->_notifyPort != NULL) {
                IONotificationPortDestroy(box->_notifyPort);
                box->_notifyPort = NULL;
            }
        });
    }
}
