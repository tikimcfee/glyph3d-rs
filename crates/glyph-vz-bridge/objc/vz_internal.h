#ifndef GLYPH_VZ_INTERNAL_H
#define GLYPH_VZ_INTERNAL_H

#import <Foundation/Foundation.h>
#import <Virtualization/Virtualization.h>
#import <dispatch/dispatch.h>
#import <os/lock.h>
#include <stdatomic.h>

#include "vz_bridge.h"

NS_ASSUME_NONNULL_BEGIN

extern const void *const kGlyphVmQueueKey;

void glyph_write_err(char * _Nullable err_buf, size_t err_cap, NSString *msg);
int32_t glyph_status_from_nserror(NSError * _Nullable err, int32_t fallback_code);
void glyph_dispatch_sync_vm(dispatch_queue_t queue, dispatch_block_t block);

@class GlyphVmBox;
@class GlyphVmDelegate;
@class GlyphVsockListenerDelegate;

#if defined(__MAC_OS_X_VERSION_MAX_ALLOWED) && __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
API_AVAILABLE(macos(27.0))
@interface GlyphCustomVirtioDeviceDelegate : NSObject <VZCustomVirtioDeviceDelegate>
@property (nonatomic, weak) GlyphVmBox *owner;
@end

API_AVAILABLE(macos(27.0))
@interface GlyphCustomVirtioConfigDelegate : NSObject <VZCustomVirtioDeviceConfigurationDelegate>
@property (nonatomic, weak) GlyphVmBox *owner;
@property (nonatomic, strong) GlyphCustomVirtioDeviceDelegate *deviceDelegate;
@end
#endif

@interface GlyphVmBox : NSObject {
@public
    os_unfair_lock _vsockLock;
    os_unfair_lock _memLock;
    uint64_t _nextConnId;
    uint64_t _nextMappingId;
    VzVmEventCallback _eventCb;
    void *_eventUserdata;
    _Atomic bool _destroyed;
}

@property (nonatomic, strong) dispatch_queue_t vmQueue;
@property (nonatomic, strong) VZVirtualMachine *vm;
@property (nonatomic, strong) GlyphVmDelegate *vmDelegate;

/* Retained vsock objects so FDs never close early (VZVirtioSocketConnection.h:40). */
@property (nonatomic, strong) NSMutableDictionary<NSNumber *, VZVirtioSocketConnection *> *vsockConnections;
@property (nonatomic, strong) NSMutableDictionary<NSNumber *, VZVirtioSocketListener *> *vsockListeners;
@property (nonatomic, strong) NSMutableDictionary<NSNumber *, GlyphVsockListenerDelegate *> *vsockDelegates;

#if defined(__MAC_OS_X_VERSION_MAX_ALLOWED) && __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
/* Strong references to custom VirtIO device + delegates (provider/device hold weak refs). */
@property (nonatomic, strong, nullable) id customVirtioDevice;
@property (nonatomic, strong, nullable) id customConfigDelegate;
@property (nonatomic, strong, nullable) id customDeviceDelegate;
@property (nonatomic, strong) NSMutableDictionary<NSNumber *, id> *guestMappings;
#endif

@end

struct VzVmHandle {
    void *box_retained; /* CFBridgingRetain(GlyphVmBox *) */
};

GlyphVmBox * _Nullable glyph_box_from_handle(VzVmHandle * _Nullable vm);

/* Defined in guest_mem.m */
void glyph_attach_custom_virtio_config(
    VZVirtualMachineConfiguration *vzCfg,
    GlyphVmBox *box,
    uint16_t deviceId,
    BOOL supportsSaveRestore,
    NSMutableArray<id> *outConfigRetain
);
void glyph_guest_mem_invalidate_box(GlyphVmBox *box);

/* Defined in vsock.m */
void glyph_vsock_cleanup_box(GlyphVmBox *box);

NS_ASSUME_NONNULL_END

#endif /* GLYPH_VZ_INTERNAL_H */
